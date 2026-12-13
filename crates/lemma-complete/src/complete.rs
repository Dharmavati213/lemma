//! [`Completer`]: the sources for each context and their ranking (ARCHITECTURE §5 "Completion").

use crate::db::{DbCmd, DbEnv};
use crate::request::{self, ModeCtx, Target};
use crate::tables::{self, GenCmd, GenEnv};
use crate::text::{detex, short_authors, truncate};
use crate::{CompletionDb, CompletionRequest, Insert, Item, ItemKind, Mode, WordList};
use frizbee::{CaseMatching, Config, Matcher, Matching, SortStrategy};
use lemma_snippets::{Chunk, SnippetSet, parse_body};
use lemma_syntax::{AuxInfo, BibEntry, FileIndex, Label, MacroDef, ProjectIndex};
use std::cmp::{Ordering, Reverse};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

/// At most this many items are proposed.
pub const MAX_ITEMS: usize = 50;

/// At most this many dictionary or project words are proposed (blink-cmp-dictionary's limit).
const MAX_WORDS: usize = 12;
/// Words are proposed for prefixes of at least this many characters.
const MIN_WORD_PREFIX: usize = 2;

// Ranking bonuses, added to the frizbee score (ARCHITECTURE §5).
const SNIPPET_BONUS: i32 = 20;
const USER_BONUS: i32 = 12;
const PROJECT_BONUS: i32 = 8;
const L1_BONUS: i32 = 4;
const WORD_PENALTY: i32 = -8;
/// Commands the word lists mark unusual (`#*`) come after the usual ones; they are not offered
/// before a letter is typed.
const UNUSUAL_PENALTY: i32 = -10;
/// `\eqref` prefers labels of equations decisively over non-equation labels (above `PROJECT_BONUS`).
const EQREF_BONUS: i32 = 20;
/// Direct key/name matches for labels and citations outrank metadata-only haystack matches.
const KEY_MATCH_BONUS: i32 = 32;
/// In math, commands and environments of no particular mode that belong in text (`\frame`,
/// `\footref`, `itemize`) come after the ones that belong in formulas (a two-letter prefix
/// match scores about 44, so `\fr` lists them after `\mathfrak`; a name typed in full still
/// comes first).
const TEXT_IN_MATH_PENALTY: i32 = -40;

/// How many accepted labels the recency table remembers.
const RECENCY_CAP: usize = 512;

/// Environments whose labels number equations.
const EQUATION_ENVS: &[&str] = &[
    "equation",
    "align",
    "gather",
    "multline",
    "flalign",
    "alignat",
    "xalignat",
    "xxalignat",
    "eqnarray",
    "subequations",
    "dmath",
    "dgroup",
    "IEEEeqnarray",
    "empheq",
    "numcases",
];

/// Image extensions offered after `\includegraphics`.
const IMAGE_EXTENSIONS: &[&str] = &["pdf", "png", "jpg", "jpeg", "eps", "svg"];

/// How often and how recently a label was accepted.
#[derive(Clone, Copy, Debug)]
struct Recent {
    count: u32,
    last: u64,
}

/// Ranks proposals (frizbee matcher config and recency counts).
///
/// Holds what is remembered between requests: the labels accepted recently
/// ([`Self::record_accepted`]) and the project's files ([`Self::set_files`]).
#[derive(Clone, Debug)]
pub struct Completer {
    /// Recency of accepted commands, keyed by name without the backslash.
    commands: HashMap<Box<str>, Recent>,
    /// Recency of every other accepted label.
    others: HashMap<Box<str>, Recent>,
    tick: u64,
    /// Project files relative to the root directory, `/`-separated.
    files: Vec<String>,
    /// Derived project sets cached by `Arc`/`Weak` pointer identity on [`ProjectIndex`].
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

#[derive(Debug)]
struct FilesCache {
    stamp: Vec<(PathBuf, Weak<FileIndex>)>,
    /// User macros (excluding `@`), first definition of each name.
    user_macro_names: Vec<Box<str>>,
    /// `(file_idx, macro_idx)` into `idx.files.values()` for each entry in `user_macro_names`.
    user_macro_locs: Vec<(usize, usize)>,
    user_macro_set: HashSet<Box<str>>,
    /// User environments and theorems, first definition of each name.
    user_env_names: Vec<Box<str>>,
    user_env_locs: Vec<(usize, usize)>,
    user_env_set: HashSet<Box<str>>,
    /// All environment names used in the project.
    used_envs: HashSet<Box<str>>,
    /// Sorted unique environment names used in the project that are not in `user_env_set`.
    used_non_user_envs: Vec<Box<str>>,
    /// All label names referenced in `\ref` etc.
    referenced_labels: HashSet<Box<str>>,
    /// All citation keys cited in `\cite` etc.
    cited_keys: HashSet<Box<str>>,
    /// Deduplicated labels from `idx.files` (path order, then line order).
    file_label_names: Vec<Box<str>>,
    file_label_locs: Vec<(usize, usize)>,
    file_label_set: HashSet<Box<str>>,
    /// Display titles declared by `\newtheorem{env}{Title}` / `\declaretheorem`, keyed by env name.
    theorem_titles: HashMap<Box<str>, Box<str>>,
}

#[derive(Debug)]
struct LabelsCache {
    files_gen: u64,
    aux_stamp: Weak<AuxInfo>,
    names: Vec<Box<str>>,
    /// Normalized search haystacks: `name + aux_number + detex(title)`.
    haystacks: Vec<Box<str>>,
    /// `Some((file_idx, label_idx))` for file-defined labels, `None` for `.aux`-only labels.
    defs: Vec<Option<(usize, usize)>>,
}

#[derive(Debug)]
struct BibsCache {
    stamp: Vec<(PathBuf, Weak<Vec<BibEntry>>)>,
    keys: Vec<Box<str>>,
    /// Normalized search haystacks: `key + detex(author) + year + detex(title)`.
    haystacks: Vec<Box<str>>,
    /// `(bib_idx, entry_idx)` into `idx.bibs.values()`.
    locs: Vec<(usize, usize)>,
}

fn files_match(stamp: &[(PathBuf, Weak<FileIndex>)], idx: &ProjectIndex) -> bool {
    stamp.len() == idx.files.len()
        && stamp
            .iter()
            .zip(idx.files.iter())
            .all(|((p, w), (ip, arc))| p == ip && std::ptr::eq(w.as_ptr(), Arc::as_ptr(arc)))
}

impl ProjectCache {
    fn ensure_files(&mut self, idx: &ProjectIndex) {
        if self
            .files
            .as_ref()
            .is_some_and(|c| files_match(&c.stamp, idx))
        {
            return;
        }
        self.files_gen = self.files_gen.wrapping_add(1);
        let stamp = idx
            .files
            .iter()
            .map(|(p, arc)| (p.clone(), Arc::downgrade(arc)))
            .collect();
        let mut user_macro_names = Vec::new();
        let mut user_macro_locs = Vec::new();
        let mut user_macro_set: HashSet<Box<str>> = HashSet::new();
        let mut user_env_names = Vec::new();
        let mut user_env_locs = Vec::new();
        let mut user_env_set: HashSet<Box<str>> = HashSet::new();
        let mut used_envs: HashSet<Box<str>> = HashSet::new();
        let mut referenced_labels: HashSet<Box<str>> = HashSet::new();
        let mut cited_keys: HashSet<Box<str>> = HashSet::new();
        let mut file_label_names = Vec::new();
        let mut file_label_locs = Vec::new();
        let mut file_label_set: HashSet<Box<str>> = HashSet::new();
        let mut theorem_titles: HashMap<Box<str>, Box<str>> = HashMap::new();

        for (fi, file) in idx.files.values().enumerate() {
            for (mi, m) in file.macros.iter().enumerate() {
                if m.name.is_empty() {
                    continue;
                }
                if m.is_env || m.is_theorem {
                    if m.is_theorem
                        && !theorem_titles.contains_key(m.name.as_str())
                        && let Some(body) = m.body.as_deref()
                    {
                        let title = detex(body);
                        if !title.is_empty() {
                            theorem_titles
                                .insert(Box::from(m.name.as_str()), title.into_boxed_str());
                        }
                    }
                    if !user_env_set.contains(m.name.as_str()) {
                        let name: Box<str> = Box::from(m.name.as_str());
                        user_env_set.insert(name.clone());
                        user_env_names.push(name);
                        user_env_locs.push((fi, mi));
                    }
                } else if !m.name.contains('@') && !user_macro_set.contains(m.name.as_str()) {
                    let name: Box<str> = Box::from(m.name.as_str());
                    user_macro_set.insert(name.clone());
                    user_macro_names.push(name);
                    user_macro_locs.push((fi, mi));
                }
            }
            for e in &file.envs {
                if !used_envs.contains(e.name.as_str()) {
                    used_envs.insert(Box::from(e.name.as_str()));
                }
            }
            for r in &file.refs {
                for name in &r.names {
                    if !referenced_labels.contains(name.as_str()) {
                        referenced_labels.insert(Box::from(name.as_str()));
                    }
                }
            }
            for c in &file.cites {
                for key in &c.keys {
                    if !cited_keys.contains(key.as_str()) {
                        cited_keys.insert(Box::from(key.as_str()));
                    }
                }
            }
            for (li, label) in file.labels.iter().enumerate() {
                if !file_label_set.contains(label.name.as_str()) {
                    let name: Box<str> = Box::from(label.name.as_str());
                    file_label_set.insert(name.clone());
                    file_label_names.push(name);
                    file_label_locs.push((fi, li));
                }
            }
        }

        let mut used_non_user_envs: Vec<Box<str>> = used_envs
            .iter()
            .filter(|n| !user_env_set.contains(n.as_ref()))
            .cloned()
            .collect();
        used_non_user_envs.sort_unstable();

        self.files = Some(FilesCache {
            stamp,
            user_macro_names,
            user_macro_locs,
            user_macro_set,
            user_env_names,
            user_env_locs,
            user_env_set,
            used_envs,
            used_non_user_envs,
            referenced_labels,
            cited_keys,
            file_label_names,
            file_label_locs,
            file_label_set,
            theorem_titles,
        });
    }

    fn ensure_labels(&mut self, idx: &ProjectIndex) {
        self.ensure_files(idx);
        let fresh = self.labels.as_ref().is_some_and(|c| {
            c.files_gen == self.files_gen
                && std::ptr::eq(c.aux_stamp.as_ptr(), Arc::as_ptr(&idx.aux))
        });
        if fresh {
            return;
        }
        let files_cache = self.files.as_ref().expect("ensure_files populated cache");
        let files: Vec<&FileIndex> = idx.files.values().map(Arc::as_ref).collect();
        let cap = files_cache.file_label_names.len() + idx.aux.labels.len();
        let mut names = Vec::with_capacity(cap);
        let mut haystacks = Vec::with_capacity(cap);
        let mut defs = Vec::with_capacity(cap);
        for (name, &(fi, li)) in files_cache
            .file_label_names
            .iter()
            .zip(&files_cache.file_label_locs)
        {
            let label = &files[fi].labels[li];
            let mut hay = String::from(name.as_ref());
            if let Some((number, _)) = idx.aux.labels.get(name.as_ref())
                && !number.is_empty()
            {
                hay.push(' ');
                hay.push_str(number);
            }
            if let Some(title) = label.title.as_deref() {
                let t = detex(title);
                if !t.is_empty() {
                    hay.push(' ');
                    hay.push_str(&t);
                }
            }
            names.push(name.clone());
            haystacks.push(hay.into_boxed_str());
            defs.push(Some((fi, li)));
        }
        for (name, (number, _)) in &idx.aux.labels {
            if !files_cache.file_label_set.contains(name.as_str()) {
                let mut hay = name.clone();
                if !number.is_empty() {
                    hay.push(' ');
                    hay.push_str(number);
                }
                names.push(Box::from(name.as_str()));
                haystacks.push(hay.into_boxed_str());
                defs.push(None);
            }
        }
        self.labels = Some(LabelsCache {
            files_gen: self.files_gen,
            aux_stamp: Arc::downgrade(&idx.aux),
            names,
            haystacks,
            defs,
        });
    }

    fn ensure_bibs(&mut self, idx: &ProjectIndex) {
        let fresh = self.bibs.as_ref().is_some_and(|c| {
            c.stamp.len() == idx.bibs.len()
                && c.stamp
                    .iter()
                    .zip(idx.bibs.iter())
                    .all(|((p, w), (ip, arc))| {
                        p == ip && std::ptr::eq(w.as_ptr(), Arc::as_ptr(arc))
                    })
        });
        if fresh {
            return;
        }
        let stamp = idx
            .bibs
            .iter()
            .map(|(p, arc)| (p.clone(), Arc::downgrade(arc)))
            .collect();
        let mut seen: HashSet<&str> = HashSet::new();
        let mut keys = Vec::new();
        let mut haystacks = Vec::new();
        let mut locs = Vec::new();
        for (bi, bib) in idx.bibs.values().enumerate() {
            for (ei, entry) in bib.iter().enumerate() {
                if seen.insert(entry.key.as_str()) {
                    let mut hay = String::from(entry.key.as_str());
                    if let Some(author) = entry.author.as_deref() {
                        let a = detex(author);
                        if !a.is_empty() {
                            hay.push(' ');
                            hay.push_str(&a);
                        }
                    }
                    if let Some(year) = entry.year.as_deref()
                        && !year.is_empty()
                    {
                        hay.push(' ');
                        hay.push_str(year);
                    }
                    if let Some(title) = entry.title.as_deref() {
                        let t = detex(title);
                        if !t.is_empty() {
                            hay.push(' ');
                            hay.push_str(&t);
                        }
                    }
                    keys.push(Box::from(entry.key.as_str()));
                    haystacks.push(hay.into_boxed_str());
                    locs.push((bi, ei));
                }
            }
        }
        self.bibs = Some(BibsCache {
            stamp,
            keys,
            haystacks,
            locs,
        });
    }
}

impl Default for Completer {
    fn default() -> Self {
        Self::new()
    }
}

/// A candidate before it becomes an [`Item`].
struct Cand<'a> {
    score: i32,
    /// First tie-breaker: the `common.txt` rank (`u32::MAX` when not listed).
    rank: u32,
    /// Next tie-breaker: shorter first, then bytewise. Empty for the sources listed in document
    /// order (labels, citations, files).
    key: &'a str,
    /// Push order: the final tie-breaker, which keeps document order.
    order: u32,
    src: Src<'a>,
}

enum Src<'a> {
    Cmd(&'static GenCmd),
    UserMacro(&'a MacroDef),
    Env(&'static GenEnv),
    /// A `\newenvironment` or `\newtheorem` of the project.
    UserEnv(&'a MacroDef),
    /// An environment the project uses that no table or definition knows.
    ProjectEnv(&'a str),
    Snippet {
        trigger: &'a str,
        chunks: &'a [Chunk],
        description: Option<&'a str>,
    },
    Label {
        name: &'a str,
        def: Option<&'a Label>,
    },
    Cite(&'a BibEntry),
    File(String),
    Name {
        name: &'static str,
        detail: &'static str,
    },
    Word(&'a str),
}

/// Whether a command of `mode` may be offered where the mode is `ctx`.
fn mode_allows(mode: Mode, ctx: ModeCtx) -> bool {
    !matches!(
        (mode, ctx),
        (Mode::MathOnly, ModeCtx::Text) | (Mode::TextOnly, ModeCtx::Math)
    )
}

/// blink.cmp's fuzzy matching: smart case, one typo per four typed characters.
fn fuzzy_config(needle: &str) -> Config {
    Config {
        max_typos: Some((needle.chars().count() / 4) as u16),
        sort: SortStrategy::IndexAsc,
        ..Config::default()
    }
}

/// Case-insensitive prefix matching (blink-cmp-dictionary's `rg --ignore-case ^prefix`).
fn prefix_config() -> Config {
    Config {
        max_typos: Some(0),
        casing: CaseMatching::Ignore,
        matching: Matching::Prefix,
        sort: SortStrategy::IndexAsc,
        ..Config::default()
    }
}

/// `(index, score)` of the haystacks matching `needle`; all of them, scored 0, for an empty
/// needle.
fn matches<S: AsRef<str>>(needle: &str, haystacks: &[S], config: &Config) -> Vec<(usize, i32)> {
    if needle.is_empty() {
        return (0..haystacks.len()).map(|i| (i, 0)).collect();
    }
    if haystacks.is_empty() {
        return Vec::new();
    }
    Matcher::new(needle, config)
        .match_list(haystacks)
        .into_iter()
        .map(|m| (m.index as usize, i32::from(m.score)))
        .collect()
}

/// Matches `needle` against primary `keys` (receiving [`KEY_MATCH_BONUS`]) and falls back to
/// secondary metadata `haystacks` for entries whose key did not match directly.
fn match_key_or_haystack<S: AsRef<str>>(
    needle: &str,
    keys: &[S],
    haystacks: &[S],
    config: &Config,
) -> Vec<(usize, i32)> {
    if needle.is_empty() {
        return (0..keys.len()).map(|i| (i, 0)).collect();
    }
    let key_hits = matches(needle, keys, config);
    let hay_hits = matches(needle, haystacks, config);
    let mut out = Vec::with_capacity(hay_hits.len().max(key_hits.len()));
    let (mut ki, mut hi) = (0, 0);
    while ki < key_hits.len() || hi < hay_hits.len() {
        match (key_hits.get(ki), hay_hits.get(hi)) {
            (Some(&(k_idx, k_score)), Some(&(h_idx, _))) if k_idx == h_idx => {
                out.push((k_idx, k_score + KEY_MATCH_BONUS));
                ki += 1;
                hi += 1;
            }
            (Some(&(k_idx, k_score)), Some(&(h_idx, _))) if k_idx < h_idx => {
                out.push((k_idx, k_score + KEY_MATCH_BONUS));
                ki += 1;
            }
            (Some(&(k_idx, k_score)), None) => {
                out.push((k_idx, k_score + KEY_MATCH_BONUS));
                ki += 1;
            }
            (_, Some(&(h_idx, h_score))) => {
                out.push((h_idx, h_score));
                hi += 1;
            }
            (None, None) => break,
        }
    }
    out
}

impl Completer {
    /// A completer with no recency history.
    pub fn new() -> Self {
        Self {
            commands: HashMap::new(),
            others: HashMap::new(),
            tick: 0,
            files: Vec::new(),
            cache: ProjectCache::default(),
        }
    }

    /// The project's files, relative to the root directory and `/`-separated
    /// (`chapters/intro.tex`, `figures/plot.pdf`, `refs.bib`), offered in file arguments.
    ///
    /// Until it is set, the `.tex` and `.bib` files of the [`ProjectIndex`] are offered.
    pub fn set_files(&mut self, files: Vec<String>) {
        self.files = files;
    }

    /// The files [`Self::set_files`] gave (empty until it is called).
    pub fn files(&self) -> &[String] {
        &self.files
    }

    /// Clears `out` and fills it with at most [`MAX_ITEMS`] items, best first.
    ///
    /// Score = frizbee score + snippet 20 + user macro 12 + used-in-project 8 + L1 4
    /// − dictionary 8 + recency. An exact line-begin snippet trigger hides everything else.
    /// Dictionary words only in Text context, prefix >= 2 chars, max 12.
    ///
    /// The sources by context ([`CompletionRequest`] says which context to pass):
    ///
    /// - **command names** (after `\`): the loaded tables, filtered by math or text mode (with
    ///   glyphs; in math, commands of no particular mode that belong in text, such as `\frame`,
    ///   come −40 after the others), and the project's macros (with the glyph of their
    ///   definition, `\Z` → ℤ).
    ///   Commands the project uses get the used-in-project bonus (see [`WordList`]), the most
    ///   common ones (`data/completion/common.txt`) +1 to +4, and commands the word lists mark
    ///   unusual −10;
    /// - **`\begin{` and `\end{`**: environments of the tables, the project's
    ///   `\newenvironment`/`\newtheorem`s (+12) and the environments it uses (+8), filtered by
    ///   mode when it is known;
    /// - **references** (`\ref{`, `\eqref{`, `\cref{a,` …): labels in document order with their
    ///   `.aux` number, environment and title; referenced labels +8, equations +4 after `\eqref`;
    /// - **citations**: `.bib` keys with author, year and title; cited keys +8;
    /// - **files and packages**: [`Self::set_files`] by extension (`.tex` without the extension
    ///   for `\input`), and package, class or TikZ library names;
    /// - **anything else** (a word): the manual snippets whose trigger starts with the prefix
    ///   (+20) and, in text, dictionary and project words (−8).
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
        match &target {
            Target::Command(_) | Target::Environment(_) | Target::Word(_) => {
                self.cache.ensure_files(idx);
            }
            Target::Ref(_) => {
                self.cache.ensure_labels(idx);
            }
            Target::Cite => {
                self.cache.ensure_files(idx);
                self.cache.ensure_bibs(idx);
            }
            Target::None | Target::File(_) | Target::Package(_) => {}
        }
        let mut cands = Vec::new();
        let needle = req.prefix;
        match target {
            Target::None => {}
            Target::Command(mode) => self.commands(db, idx, words, needle, mode, &mut cands),
            Target::Environment(mode) => self.environments(db, idx, needle, mode, &mut cands),
            Target::Ref(cmd) => self.labels(idx, cmd, needle, &mut cands),
            Target::Cite => self.citations(idx, needle, &mut cands),
            Target::File(cmd) => self.file_names(idx, cmd, needle, &mut cands),
            Target::Package(cmd) => self.package_names(cmd, needle, &mut cands),
            Target::Word(mode) => self.words(snippets, idx, words, req, mode, &mut cands),
        }
        select_best(&mut cands, MAX_ITEMS);
        let theorem_titles = self.cache.files.as_ref().map(|f| &f.theorem_titles);
        out.extend(cands.into_iter().map(|c| c.into_item(idx, theorem_titles)));
    }

    /// Boosts `label` in later rankings.
    ///
    /// `label` is the accepted [`Item::label`]. Each acceptance adds 2 (up to 10), and the last
    /// 8 acceptances get 4 more (the last 32: 2 more).
    pub fn record_accepted(&mut self, label: &str) {
        self.tick += 1;
        let tick = self.tick;
        let (map, key) = match label.strip_prefix('\\') {
            Some(name) => (&mut self.commands, name),
            None => (&mut self.others, label),
        };
        match map.get_mut(key) {
            Some(r) => {
                r.count = r.count.saturating_add(1);
                r.last = tick;
            }
            None => {
                map.insert(
                    Box::from(key),
                    Recent {
                        count: 1,
                        last: tick,
                    },
                );
            }
        }
        if map.len() > RECENCY_CAP
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, r)| r.last)
                .map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
    }

    fn recency(&self, recent: Option<&Recent>) -> i32 {
        let Some(r) = recent else {
            return 0;
        };
        let frequency = r.count.min(5) as i32 * 2;
        let age = self.tick.saturating_sub(r.last);
        let fresh = match age {
            0..8 => 4,
            8..32 => 2,
            _ => 0,
        };
        frequency + fresh
    }

    fn command_recency(&self, name: &str) -> i32 {
        self.recency(self.commands.get(name))
    }

    fn other_recency(&self, label: &str) -> i32 {
        self.recency(self.others.get(label))
    }

    fn commands<'a>(
        &'a self,
        db: &'a CompletionDb,
        idx: &'a ProjectIndex,
        words: &WordList,
        needle: &str,
        mode: ModeCtx,
        out: &mut Vec<Cand<'a>>,
    ) {
        let config = fuzzy_config(needle);
        let cache = self.cache.files.as_ref().expect("files cache populated");
        let files: Vec<&'a FileIndex> = idx.files.values().map(Arc::as_ref).collect();
        for (i, score) in matches(needle, &cache.user_macro_names, &config) {
            let (fi, mi) = cache.user_macro_locs[i];
            let m = &files[fi].macros[mi];
            let macro_mode = if m.is_math_operator {
                Mode::MathOnly
            } else {
                Mode::Any
            };
            if !mode_allows(macro_mode, mode) {
                continue;
            }
            let common = tables::common_command(&m.name);
            let mut score = score + USER_BONUS + common.bonus + self.command_recency(&m.name);
            if words.uses_command(&m.name) {
                score += PROJECT_BONUS;
            }
            push_ranked(out, score, common.rank, &m.name, Src::UserMacro(m));
        }
        for (i, score) in matches(needle, &db.command_names, &config) {
            let DbCmd { cmd, builtin } = db.commands[i];
            let name = cmd.entry.name;
            if cache.user_macro_set.contains(name)
                || !mode_allows(cmd.entry.mode, mode)
                || (cmd.unusual && needle.is_empty())
            {
                continue;
            }
            let common = tables::common_command(name);
            let mut score = score + self.command_recency(name) + common.bonus;
            if builtin {
                score += L1_BONUS;
            }
            if cmd.unusual {
                score += UNUSUAL_PENALTY;
            }
            if cmd.text_leaning && mode == ModeCtx::Math {
                score += TEXT_IN_MATH_PENALTY;
            }
            if words.uses_command(name) {
                score += PROJECT_BONUS;
            }
            push_ranked(out, score, common.rank, name, Src::Cmd(cmd));
        }
    }

    fn environments<'a>(
        &'a self,
        db: &'a CompletionDb,
        idx: &'a ProjectIndex,
        needle: &str,
        mode: ModeCtx,
        out: &mut Vec<Cand<'a>>,
    ) {
        let config = fuzzy_config(needle);
        let cache = self.cache.files.as_ref().expect("files cache populated");
        let files: Vec<&'a FileIndex> = idx.files.values().map(Arc::as_ref).collect();
        // The bonuses every source shares, and the common.txt rank.
        let shared = |name: &str| {
            let common = tables::common_environment(name);
            let used = if cache.used_envs.contains(name) {
                PROJECT_BONUS
            } else {
                0
            };
            (common.bonus + self.other_recency(name) + used, common.rank)
        };
        for (i, score) in matches(needle, &cache.user_env_names, &config) {
            let (fi, mi) = cache.user_env_locs[i];
            let m = &files[fi].macros[mi];
            // A theorem is a paragraph of text.
            let env_mode = if m.is_theorem {
                Mode::TextOnly
            } else {
                Mode::Any
            };
            if mode_allows(env_mode, mode) {
                let (bonus, rank) = shared(&m.name);
                let score = score + USER_BONUS + bonus;
                push_ranked(out, score, rank, &m.name, Src::UserEnv(m));
            }
        }
        for (i, score) in matches(needle, &db.environment_names, &config) {
            let DbEnv { env, builtin } = db.environments[i];
            let name = env.entry.name;
            if cache.user_env_set.contains(name)
                || !mode_allows(env.mode, mode)
                || (env.unusual && needle.is_empty())
            {
                continue;
            }
            let (bonus, rank) = shared(name);
            let mut score = score + bonus;
            if builtin {
                score += L1_BONUS;
            }
            if env.unusual {
                score += UNUSUAL_PENALTY;
            }
            if env.text_leaning && mode == ModeCtx::Math {
                score += TEXT_IN_MATH_PENALTY;
            }
            push_ranked(out, score, rank, name, Src::Env(env));
        }
        let unknown: Vec<&'a str> = cache
            .used_non_user_envs
            .iter()
            .map(Box::as_ref)
            .filter(|n| db.environment(n).is_none())
            .collect();
        for (i, score) in matches(needle, &unknown, &config) {
            let name = unknown[i];
            let (bonus, rank) = shared(name);
            push_ranked(out, score + bonus, rank, name, Src::ProjectEnv(name));
        }
    }

    fn labels<'a>(
        &'a self,
        idx: &'a ProjectIndex,
        cmd: &str,
        needle: &str,
        out: &mut Vec<Cand<'a>>,
    ) {
        let files_cache = self.cache.files.as_ref().expect("files cache populated");
        let labels_cache = self.cache.labels.as_ref().expect("labels cache populated");
        let files: Vec<&'a FileIndex> = idx.files.values().map(Arc::as_ref).collect();
        let eqref = cmd.trim_end_matches('*').eq_ignore_ascii_case("eqref");
        let config = fuzzy_config(needle);
        for (i, score) in match_key_or_haystack(
            needle,
            &labels_cache.names,
            &labels_cache.haystacks,
            &config,
        ) {
            let name: &'a str = &labels_cache.names[i];
            let def = labels_cache.defs[i].map(|(fi, li)| &files[fi].labels[li]);
            let mut score = score + self.other_recency(name);
            if files_cache.referenced_labels.contains(name) {
                score += PROJECT_BONUS;
            }
            if eqref && is_equation_label(name, def.and_then(|d| d.env.as_deref())) {
                score += EQREF_BONUS;
            }
            push(out, score, "", Src::Label { name, def });
        }
    }

    fn citations<'a>(&'a self, idx: &'a ProjectIndex, needle: &str, out: &mut Vec<Cand<'a>>) {
        let files_cache = self.cache.files.as_ref().expect("files cache populated");
        let bibs_cache = self.cache.bibs.as_ref().expect("bibs cache populated");
        let bibs: Vec<&'a [BibEntry]> = idx.bibs.values().map(|v| v.as_slice()).collect();
        let config = fuzzy_config(needle);
        for (i, score) in
            match_key_or_haystack(needle, &bibs_cache.keys, &bibs_cache.haystacks, &config)
        {
            let key = &bibs_cache.keys[i];
            let (bi, ei) = bibs_cache.locs[i];
            let mut score = score + self.other_recency(key);
            if files_cache.cited_keys.contains(key.as_ref()) {
                score += PROJECT_BONUS;
            }
            push(out, score, "", Src::Cite(&bibs[bi][ei]));
        }
    }

    fn file_names<'a>(&self, idx: &ProjectIndex, cmd: &str, needle: &str, out: &mut Vec<Cand<'a>>) {
        let derived;
        let files: &[String] = if self.files.is_empty() {
            derived = index_files(idx);
            &derived
        } else {
            &self.files
        };
        let mut seen = HashSet::new();
        let inserts: Vec<String> = files
            .iter()
            .filter_map(|f| file_insert(cmd, f))
            .filter(|f| seen.insert(f.clone()))
            .collect();
        for (i, score) in matches(needle, &inserts, &fuzzy_config(needle)) {
            let score = score + self.other_recency(&inserts[i]);
            push(out, score, "", Src::File(inserts[i].clone()));
        }
    }

    fn package_names<'a>(&self, cmd: &str, needle: &str, out: &mut Vec<Cand<'a>>) {
        let (list, detail): (&'static [&'static str], &'static str) = match cmd {
            "documentclass" | "LoadClass" => (tables::class_names(), "class"),
            "usetikzlibrary" => (tables::tikz_libraries(), "TikZ library"),
            "usepgfplotslibrary" | "tcbuselibrary" => (&[], ""),
            _ => (tables::package_names(), "package"),
        };
        for (i, score) in matches(needle, list, &fuzzy_config(needle)) {
            let name = list[i];
            let score = score + self.other_recency(name);
            push(out, score, name, Src::Name { name, detail });
        }
    }

    fn words<'a>(
        &self,
        snippets: &'a SnippetSet,
        idx: &ProjectIndex,
        words: &'a WordList,
        req: &CompletionRequest,
        mode: ModeCtx,
        out: &mut Vec<Cand<'a>>,
    ) {
        let prefix = req.prefix;
        let manual = snippets.manual(prefix, req.line_before, req.ctx);
        let files_cache = self.cache.files.as_ref().expect("files cache populated");
        let chunks_of = |m: &lemma_snippets::SnippetMatch<'a>| -> &'a [Chunk] {
            match (m.def.required_macro(), m.alt_chunks) {
                (Some(name), Some(alt))
                    if !(if name.contains('@') {
                        macro_defined(idx, name)
                    } else {
                        files_cache.user_macro_set.contains(name)
                    }) =>
                {
                    alt
                }
                _ => m.chunks,
            }
        };
        let snippet = |m: &lemma_snippets::SnippetMatch<'a>| Src::Snippet {
            trigger: &m.def.trigger,
            chunks: chunks_of(m),
            description: m.def.description.as_deref(),
        };
        // The user's blink rule: an exact line-begin trigger hides everything else.
        if snippets.is_exact_line_begin_trigger(prefix, req.line_before) {
            let exact: Vec<_> = manual
                .iter()
                .filter(|m| m.def.line_begin && m.def.trigger == prefix)
                .collect();
            if !exact.is_empty() {
                for m in exact {
                    let score = SNIPPET_BONUS + self.other_recency(&m.def.trigger);
                    push(out, score, &m.def.trigger, snippet(m));
                }
                return;
            }
        }
        let triggers: Vec<&str> = manual.iter().map(|m| m.def.trigger.as_str()).collect();
        let scores = matches(prefix, &triggers, &prefix_config());
        for (i, score) in scores {
            let m = &manual[i];
            let score = score + SNIPPET_BONUS + self.other_recency(&m.def.trigger);
            push(out, score, &m.def.trigger, snippet(m));
        }
        if mode != ModeCtx::Text || prefix.chars().count() < MIN_WORD_PREFIX {
            return;
        }
        let config = prefix_config();
        let mut found: Vec<Cand<'a>> = Vec::new();
        words.for_each_word_slice(|list| {
            for (i, score) in matches(prefix, list, &config) {
                let word: &'a str = &list[i];
                if word == prefix {
                    continue;
                }
                let score = score + WORD_PENALTY + self.other_recency(word);
                push(&mut found, score, word, Src::Word(word));
            }
        });
        select_best(&mut found, MAX_WORDS);
        let base = out.len() as u32;
        out.extend(found.into_iter().enumerate().map(|(i, mut c)| {
            c.order = base + i as u32;
            c
        }));
    }
}

fn push<'a>(out: &mut Vec<Cand<'a>>, score: i32, key: &'a str, src: Src<'a>) {
    push_ranked(out, score, u32::MAX, key, src);
}

fn push_ranked<'a>(out: &mut Vec<Cand<'a>>, score: i32, rank: u32, key: &'a str, src: Src<'a>) {
    let order = out.len() as u32;
    out.push(Cand {
        score,
        rank,
        key,
        order,
        src,
    });
}

/// Best first: higher score, then more common, then shorter key, then key bytewise, then push
/// order.
fn rank(a: &Cand, b: &Cand) -> Ordering {
    (Reverse(a.score), a.rank, a.key.len(), a.key, a.order).cmp(&(
        Reverse(b.score),
        b.rank,
        b.key.len(),
        b.key,
        b.order,
    ))
}

/// Keeps the best `n` candidates, sorted.
fn select_best(cands: &mut Vec<Cand>, n: usize) {
    if cands.len() > n {
        cands.select_nth_unstable_by(n - 1, rank);
        cands.truncate(n);
    }
    cands.sort_unstable_by(rank);
}

/// Whether the project defines macro `name` (for a snippet's `if_undefined` body).
fn macro_defined(idx: &ProjectIndex, name: &str) -> bool {
    idx.files.values().any(|f| {
        f.macros
            .iter()
            .any(|m| !m.is_env && !m.is_theorem && m.name == name)
    })
}

fn is_equation_env(env: Option<&str>) -> bool {
    env.is_some_and(|e| EQUATION_ENVS.contains(&e.trim_end_matches('*')))
}

fn is_equation_label(name: &str, env: Option<&str>) -> bool {
    is_equation_env(env)
        || name.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("eq:"))
        || name
            .get(..4)
            .is_some_and(|p| p.eq_ignore_ascii_case("eqn:"))
}

/// The `.tex` and `.bib` files of the index, relative to their common directory.
fn index_files(idx: &ProjectIndex) -> Vec<String> {
    let paths: Vec<&Path> = idx
        .files
        .keys()
        .chain(idx.bibs.keys())
        .map(PathBuf::as_path)
        .collect();
    let Some(first) = paths.first() else {
        return Vec::new();
    };
    let mut base = first.parent().unwrap_or(Path::new("")).to_path_buf();
    for p in &paths[1..] {
        while !p.starts_with(&base) {
            if !base.pop() {
                break;
            }
        }
    }
    let mut out: Vec<String> = paths
        .iter()
        .filter_map(|p| p.strip_prefix(&base).ok())
        .filter_map(Path::to_str)
        .map(|s| s.replace('\\', "/"))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// What a file argument of `cmd` inserts for `file` (a `/`-separated path relative to the
/// root), or `None` when the file does not fit the command.
fn file_insert(cmd: &str, file: &str) -> Option<String> {
    let (stem, ext) = match file.rsplit_once('.') {
        Some((stem, ext)) if !ext.contains('/') && !stem.is_empty() => {
            (stem, ext.to_ascii_lowercase())
        }
        _ => (file, String::new()),
    };
    let cmd = cmd.trim_end_matches('*');
    match cmd {
        "input" | "include" | "includeonly" | "subfile" | "subfileinclude" | "includefrom"
        | "inputfrom" | "subincludefrom" | "subinputfrom" | "externaldocument"
        | "includestandalone" => (ext == "tex").then(|| stem.to_owned()),
        "includegraphics" => IMAGE_EXTENSIONS
            .contains(&ext.as_str())
            .then(|| file.to_owned()),
        "includepdf" => (ext == "pdf").then(|| file.to_owned()),
        "includesvg" => (ext == "svg").then(|| stem.to_owned()),
        "bibliography" => (ext == "bib").then(|| stem.to_owned()),
        "addbibresource" | "addglobalbib" => (ext == "bib").then(|| file.to_owned()),
        _ => Some(file.to_owned()),
    }
}

impl Cand<'_> {
    fn into_item(
        self,
        idx: &ProjectIndex,
        theorem_titles: Option<&HashMap<Box<str>, Box<str>>>,
    ) -> Item {
        let score = self.score;
        let item = |label: String, insert: Insert, kind, detail, glyph| Item {
            label,
            insert,
            kind,
            detail,
            glyph,
            score,
        };
        match self.src {
            Src::Cmd(cmd) => {
                let e = &cmd.entry;
                let package = tables::package_label(e.package);
                let detail = if cmd.sig.is_empty() {
                    package.to_owned()
                } else {
                    format!("{} · {package}", cmd.sig)
                };
                item(
                    format!("\\{}", e.name),
                    insert_of(e.snippet),
                    ItemKind::Command,
                    Some(detail),
                    e.glyph,
                )
            }
            Src::UserMacro(m) => {
                // Only the mandatory arguments, in braces: an optional one left out takes its
                // default (`\norm{x}` for `\newcommand{\norm}[2][]{…}`), and a braced group in
                // its place would be taken for the next argument.
                let mut body = format!("\\{}", m.name);
                for n in 1..=m.nargs.saturating_sub(m.optional_args).min(9) {
                    body.push_str(&format!("{{${n}}}"));
                }
                let glyph = (m.nargs == 0)
                    .then(|| m.body.as_deref().and_then(crate::glyph_for))
                    .flatten();
                let detail = match &m.body {
                    Some(b) if !b.is_empty() => truncate(b, 40),
                    _ => "user macro".to_owned(),
                };
                item(
                    format!("\\{}", m.name),
                    insert_of(&body),
                    ItemKind::UserMacro,
                    Some(detail),
                    glyph,
                )
            }
            Src::Env(env) => item(
                env.entry.name.to_owned(),
                Insert::Text(env.entry.name.to_owned()),
                ItemKind::Environment,
                Some(tables::package_label(env.entry.package).to_owned()),
                None,
            ),
            Src::UserEnv(m) => {
                let detail = if m.is_theorem {
                    match m.body.as_deref().map(detex) {
                        Some(title) if !title.is_empty() => format!("theorem: {title}"),
                        _ => "theorem".to_owned(),
                    }
                } else {
                    "user environment".to_owned()
                };
                item(
                    m.name.clone(),
                    Insert::Text(m.name.clone()),
                    ItemKind::Environment,
                    Some(detail),
                    None,
                )
            }
            Src::ProjectEnv(name) => item(
                name.to_owned(),
                Insert::Text(name.to_owned()),
                ItemKind::Environment,
                Some("used in the project".to_owned()),
                None,
            ),
            Src::Snippet {
                trigger,
                chunks,
                description,
            } => item(
                trigger.to_owned(),
                Insert::Snippet(chunks.to_vec()),
                ItemKind::Snippet,
                description.map(str::to_owned),
                None,
            ),
            Src::Label { name, def } => item(
                name.to_owned(),
                Insert::Text(name.to_owned()),
                ItemKind::Label,
                label_detail(idx, name, def, theorem_titles),
                None,
            ),
            Src::Cite(entry) => item(
                entry.key.clone(),
                Insert::Text(entry.key.clone()),
                ItemKind::Citation,
                cite_detail(entry),
                None,
            ),
            Src::File(path) => item(path.clone(), Insert::Text(path), ItemKind::File, None, None),
            Src::Name { name, detail } => item(
                name.to_owned(),
                Insert::Text(name.to_owned()),
                ItemKind::Package,
                (!detail.is_empty()).then(|| detail.to_owned()),
                None,
            ),
            Src::Word(word) => item(
                word.to_owned(),
                Insert::Text(word.to_owned()),
                ItemKind::Word,
                None,
                None,
            ),
        }
    }
}

/// A snippet body as an [`Insert`]: plain text when it has no tab stops.
fn insert_of(body: &str) -> Insert {
    if !body.contains('$') {
        return Insert::Text(body.to_owned());
    }
    match parse_body(body) {
        Ok(chunks) => Insert::Snippet(chunks),
        Err(_) => Insert::Text(body.to_owned()),
    }
}

/// `3.2 · Theorem · Main result`, `(1) · equation`: the `.aux` number (in parentheses for
/// equations), the environment (resolved to its `\newtheorem` display title when abbreviated) and
/// the title.
fn label_detail(
    idx: &ProjectIndex,
    name: &str,
    def: Option<&Label>,
    theorem_titles: Option<&HashMap<Box<str>, Box<str>>>,
) -> Option<String> {
    let env = def.and_then(|d| d.env.as_deref());
    let mut parts = Vec::new();
    if let Some((number, _)) = idx.aux.labels.get(name)
        && !number.is_empty()
    {
        parts.push(if is_equation_label(name, env) {
            format!("({number})")
        } else {
            number.clone()
        });
    }
    if let Some(env) = env {
        let display = theorem_titles
            .and_then(|map| {
                map.get(env)
                    .or_else(|| env.strip_suffix('*').and_then(|base| map.get(base)))
            })
            .map(Box::as_ref)
            .filter(|title| !title.eq_ignore_ascii_case(env))
            .unwrap_or(env);
        parts.push(display.to_owned());
    }
    if let Some(title) = def.and_then(|d| d.title.as_deref()) {
        let title = detex(title);
        if !title.is_empty() {
            parts.push(truncate(&title, 40));
        }
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// `Mac Lane 1998 · Categories for the Working Mathematician`.
fn cite_detail(e: &BibEntry) -> Option<String> {
    let authors = e.author.as_deref().map(short_authors).unwrap_or_default();
    let head = [authors.as_str(), e.year.as_deref().unwrap_or("")]
        .iter()
        .filter(|s| !s.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" ");
    let title = e
        .title
        .as_deref()
        .map(|t| truncate(&detex(t), 60))
        .unwrap_or_default();
    let parts: Vec<&str> = [head.as_str(), title.as_str()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_inserts() {
        assert_eq!(
            file_insert("input", "chapters/a.tex").as_deref(),
            Some("chapters/a")
        );
        assert_eq!(file_insert("include", "refs.bib"), None);
        assert_eq!(
            file_insert("includegraphics", "fig/plot.PDF").as_deref(),
            Some("fig/plot.PDF")
        );
        assert_eq!(file_insert("includegraphics", "main.tex"), None);
        assert_eq!(
            file_insert("bibliography", "refs.bib").as_deref(),
            Some("refs")
        );
        assert_eq!(
            file_insert("addbibresource", "refs.bib").as_deref(),
            Some("refs.bib")
        );
        assert_eq!(
            file_insert("lstinputlisting", "src/a.rs").as_deref(),
            Some("src/a.rs")
        );
        assert_eq!(file_insert("input", "Makefile"), None);
        assert_eq!(
            file_insert("input", ".hidden.tex").as_deref(),
            Some(".hidden")
        );
    }

    #[test]
    fn recency_rewards_frequency_and_freshness() {
        let mut c = Completer::new();
        assert_eq!(c.command_recency("frac"), 0);
        c.record_accepted(r"\frac");
        assert_eq!(c.command_recency("frac"), 2 + 4);
        c.record_accepted(r"\frac");
        assert_eq!(c.command_recency("frac"), 4 + 4);
        for _ in 0..40 {
            c.record_accepted("other");
        }
        assert_eq!(c.command_recency("frac"), 4);
        assert_eq!(c.other_recency("other"), 10 + 4);
        assert_eq!(c.other_recency("frac"), 0);
    }

    #[test]
    fn recency_table_is_capped() {
        let mut c = Completer::new();
        for i in 0..RECENCY_CAP + 10 {
            c.record_accepted(&format!("label{i}"));
        }
        assert_eq!(c.others.len(), RECENCY_CAP);
        assert!(!c.others.contains_key("label0"));
        assert!(
            c.others
                .contains_key(format!("label{}", RECENCY_CAP + 9).as_str())
        );
    }

    #[test]
    fn project_cache_tracks_updates_and_stays_send_sync() {
        fn assert_send_sync_clone<T: Send + Sync + Clone>() {}
        assert_send_sync_clone::<Completer>();

        let db = CompletionDb::builtin();
        let snippets = SnippetSet::defaults();
        let words = WordList::default();
        let mut completer = Completer::new();
        let mut idx = ProjectIndex::default();
        let mut out = Vec::new();

        // Initial file with one macro and one label.
        idx.update_file(
            PathBuf::from("/p/a.tex"),
            Arc::new(lemma_syntax::index_file(
                "\\newcommand{\\foo}{x}\n\\label{lab:a}\n",
            )),
        );
        let ctx_math = lemma_syntax::Context::Math {
            display: false,
            env: None,
        };
        let req_cmd = CompletionRequest::new(&ctx_math, r"$\fo");
        completer.complete(&db, &snippets, &idx, &words, &req_cmd, &mut out);
        assert!(out.iter().any(|i| i.label == "\\foo"));

        // Replacing the Arc invalidates the cache immediately.
        idx.update_file(
            PathBuf::from("/p/a.tex"),
            Arc::new(lemma_syntax::index_file(
                "\\newcommand{\\bar}{y}\n\\label{lab:b}\n",
            )),
        );
        completer.complete(&db, &snippets, &idx, &words, &req_cmd, &mut out);
        assert!(!out.iter().any(|i| i.label == "\\foo"));
        let req_bar = CompletionRequest::new(&ctx_math, r"$\ba");
        completer.complete(&db, &snippets, &idx, &words, &req_bar, &mut out);
        assert!(out.iter().any(|i| i.label == "\\bar"));

        // Aux updates invalidate only the labels cache and surface new aux-only labels.
        let ctx_ref = lemma_syntax::Context::Arg {
            cmd: "ref".into(),
            idx: 0,
            kind: lemma_syntax::ArgKind::Ref,
            start: 5,
        };
        let req_ref = CompletionRequest::new(&ctx_ref, r"\ref{lab:");
        completer.complete(&db, &snippets, &idx, &words, &req_ref, &mut out);
        assert!(out.iter().any(|i| i.label == "lab:b"));
        assert!(!out.iter().any(|i| i.label == "lab:aux"));

        idx.aux = Arc::new(lemma_syntax::parse_aux("\\newlabel{lab:aux}{{1}{1}}\n"));
        completer.complete(&db, &snippets, &idx, &words, &req_ref, &mut out);
        assert!(out.iter().any(|i| i.label == "lab:aux"));

        // Bib updates invalidate the bibs cache.
        let ctx_cite = lemma_syntax::Context::Arg {
            cmd: "cite".into(),
            idx: 0,
            kind: lemma_syntax::ArgKind::Cite,
            start: 6,
        };
        let req_cite = CompletionRequest::new(&ctx_cite, r"\cite{k");
        completer.complete(&db, &snippets, &idx, &words, &req_cite, &mut out);
        assert!(out.is_empty());

        idx.bibs.insert(
            PathBuf::from("/p/refs.bib"),
            Arc::new(lemma_syntax::scan_bib("@book{knuth, title={TeX}}")),
        );
        completer.complete(&db, &snippets, &idx, &words, &req_cite, &mut out);
        assert!(out.iter().any(|i| i.label == "knuth"));
    }
}
