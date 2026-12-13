//! Unified Zotero-style Reference Library model.
//!
//! Merges bibliographic entries from project `.bib` files, external library `.bib` files, local
//! Zotero items, and local PDF directories into a single deduplicated list of [`LibraryEntry`]
//! records enriched with persisted custom PDF links and tags ([`LibraryState`]).

use super::zotero::{ZoteroItem, normalize_arxiv_id, normalize_doi, resolve_zotero_attachment};
use crate::fsutil::{read_regular_bounded, write_atomic_private};
use crate::workspace::normalize;
use frizbee::{Config, Matcher, Pattern, Scoring};
use lemma_core::fnv1a64;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

/// Maximum `library.json` size read from disk (16 MiB).
const MAX_LIBRARY_BYTES: u64 = 16 << 20;
/// Maximum `.bib` file size scanned into the library (16 MiB).
const MAX_BIB_BYTES: u64 = 16 << 20;
/// Maximum PDFs discovered per local PDF directory.
const MAX_PDFS_PER_DIR: usize = 500;
/// Maximum subdirectory depth walked inside each local PDF directory.
const MAX_PDF_DIR_DEPTH: usize = 2;

/// Where a [`LibraryEntry`] primarily originated.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EntrySource {
    ProjectBib(PathBuf),
    LibraryBib(PathBuf),
    Zotero,
    LocalPdf,
}

/// One unified reference shown in the Reference Library.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryEntry {
    pub id: String,
    pub key: String,
    pub kind: String,
    pub title: String,
    pub author: String,
    pub year: String,
    pub venue: String,
    pub doi: Option<String>,
    pub arxiv: Option<String>,
    pub url: Option<String>,
    pub pdf_path: Option<PathBuf>,
    pub tags: Vec<String>,
    pub source: EntrySource,
}

/// Filter applied to the Reference Library list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LibraryFilter {
    #[default]
    All,
    Project,
    WithPdf,
    Zotero,
    Tag(String),
}

/// Persisted user customizations for the Reference Library (`library.json`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LibraryState {
    pub pdf_links: BTreeMap<String, PathBuf>,
    pub custom_tags: BTreeMap<String, Vec<String>>,
    pub imported_items: Vec<ZoteroItem>,
    pub extra_bibs: Vec<PathBuf>,
    pub extra_pdf_dirs: Vec<PathBuf>,
}

impl LibraryState {
    /// Loads `library.json`, returning an empty default if missing or corrupt.
    pub fn load(path: &Path) -> Self {
        let Some(text) = read_regular_bounded(path, MAX_LIBRARY_BYTES) else {
            return Self::default();
        };
        match serde_json::from_str::<Self>(&text) {
            Ok(state) => state,
            Err(e) => {
                tracing::warn!("ignoring corrupt library state {}: {e}", path.display());
                Self::default()
            }
        }
    }

    /// Saves `library.json` atomically, creating parent directories if needed.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        write_atomic_private(path, &bytes)
    }

    /// Associates a local PDF file with citation key (or entry id) `key`.
    pub fn attach_pdf(&mut self, key: &str, pdf: PathBuf) {
        self.pdf_links.insert(key.to_owned(), normalize(&pdf));
    }

    /// Removes any manual PDF link for `key`; returns true if one existed.
    pub fn detach_pdf(&mut self, key: &str) -> bool {
        self.pdf_links.remove(key).is_some()
    }

    /// Adds a custom tag to `key` (case-insensitively deduplicated).
    pub fn add_tag(&mut self, key: &str, tag: &str) {
        let tag = tag.trim();
        if tag.is_empty() {
            return;
        }
        let list = self.custom_tags.entry(key.to_owned()).or_default();
        if !list.iter().any(|t| t.eq_ignore_ascii_case(tag)) {
            list.push(tag.to_owned());
        }
    }

    /// Removes a custom tag from `key`; returns true if it was present.
    pub fn remove_tag(&mut self, key: &str, tag: &str) -> bool {
        let Some(list) = self.custom_tags.get_mut(key) else {
            return false;
        };
        let before = list.len();
        list.retain(|t| !t.eq_ignore_ascii_case(tag));
        let removed = list.len() != before;
        if list.is_empty() {
            self.custom_tags.remove(key);
        }
        removed
    }

    /// Finds the citation key / entry id linked to `pdf`, checking `pdf_links` first and then
    /// `imported_items`.
    pub fn find_key_for_pdf(&self, pdf: &Path) -> Option<String> {
        let target = normalize(pdf);
        for (key, linked) in &self.pdf_links {
            if *linked == target || normalize(linked) == target {
                return Some(key.clone());
            }
        }
        for item in &self.imported_items {
            if let Some(item_pdf) = &item.pdf_path
                && (*item_pdf == target || normalize(item_pdf) == target)
            {
                return Some(item.citekey.clone().unwrap_or_else(|| item.key.clone()));
            }
        }
        None
    }
}

/// Merges entries from project `.bib` files, external library `.bib` files, Zotero items, and
/// local PDF directories, deduplicating by citation key, DOI, arXiv ID, and PDF path, and
/// enriching with `state.pdf_links` and `state.custom_tags`.
pub fn build_entries(
    project_bibs: &[PathBuf],
    library_bibs: &[PathBuf],
    zotero_items: &[ZoteroItem],
    pdf_dirs: &[PathBuf],
    zotero_dir: &Path,
    state: &LibraryState,
) -> Vec<LibraryEntry> {
    let mut builder = LibraryBuilder::default();

    // 1. Project .bib files (highest priority).
    let mut seen_bibs: HashSet<PathBuf> = HashSet::new();
    for bib in project_bibs {
        let norm = normalize(bib);
        if seen_bibs.insert(norm.clone()) {
            builder.ingest_bib(&norm, EntrySource::ProjectBib(norm.clone()), zotero_dir);
        }
    }

    // 2. External library .bib files + persisted extra_bibs.
    for bib in library_bibs.iter().chain(state.extra_bibs.iter()) {
        let norm = normalize(bib);
        if seen_bibs.insert(norm.clone()) {
            builder.ingest_bib(&norm, EntrySource::LibraryBib(norm.clone()), zotero_dir);
        }
    }

    // 3. Zotero items (live fetched + persisted imported_items).
    for item in zotero_items.iter().chain(state.imported_items.iter()) {
        builder.ingest_zotero(item);
    }

    // Apply explicit PDF links before scanning local PDF directories so already-linked PDFs are
    // not duplicated as standalone LocalPdf entries.
    builder.apply_pdf_links(&state.pdf_links);

    // 4. Local PDF directories + persisted extra_pdf_dirs.
    let mut seen_dirs: HashSet<PathBuf> = HashSet::new();
    for dir in pdf_dirs.iter().chain(state.extra_pdf_dirs.iter()) {
        let norm = normalize(dir);
        if seen_dirs.insert(norm.clone()) {
            for pdf in collect_pdfs(&norm, MAX_PDF_DIR_DEPTH, MAX_PDFS_PER_DIR) {
                builder.ingest_local_pdf(pdf);
            }
        }
    }

    // 5. Enrich all entries with custom tags and final PDF links.
    builder.apply_pdf_links(&state.pdf_links);
    builder.apply_custom_tags(&state.custom_tags);

    builder.entries
}

/// Filters and ranks `entries` by `filter` and fuzzy `query` (using `frizbee`) across title,
/// author, year, key, venue, DOI, arXiv ID, and tags.
pub fn filter_entries<'a>(
    entries: &'a [LibraryEntry],
    query: &str,
    filter: LibraryFilter,
) -> Vec<&'a LibraryEntry> {
    let filtered: Vec<&'a LibraryEntry> = entries
        .iter()
        .filter(|e| matches_filter(e, &filter))
        .collect();

    let trimmed = query.trim();
    if trimmed.is_empty() {
        return filtered;
    }

    let patterns: Vec<Pattern> = Pattern::parse_query(trimmed)
        .into_iter()
        .map(|p| {
            let typos = u16::from(p.needle.chars().count() >= 5);
            p.max_typos(Some(typos))
        })
        .collect();
    if patterns.is_empty() {
        return filtered;
    }

    let config = Config {
        scoring: Scoring {
            matching_case_bonus: 0,
            ..Scoring::default()
        },
        ..Config::default()
    };
    let mut matcher = Matcher::from_patterns(&patterns, &config);

    let haystacks: Vec<String> = filtered.iter().map(|e| searchable_text(e)).collect();
    let lower_query = trimmed.to_ascii_lowercase();

    let mut scored: Vec<(i32, usize)> = matcher
        .match_list(&haystacks)
        .into_iter()
        .map(|m| {
            let idx = m.index as usize;
            let entry = filtered[idx];
            let mut score = i32::from(m.score);
            if entry.key.eq_ignore_ascii_case(trimmed) {
                score += 500;
            } else if entry.key.to_ascii_lowercase().starts_with(&lower_query) {
                score += 200;
            }
            if entry.title.to_ascii_lowercase().contains(&lower_query) {
                score += 80;
            }
            if entry.author.to_ascii_lowercase().contains(&lower_query) {
                score += 60;
            }
            (score, idx)
        })
        .collect();

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, idx)| filtered[idx]).collect()
}

/// Returns all unique tags across `entries`, sorted case-insensitively.
pub fn all_tags(entries: &[LibraryEntry]) -> Vec<String> {
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    for entry in entries {
        for tag in &entry.tags {
            let lower = tag.to_ascii_lowercase();
            seen.entry(lower).or_insert_with(|| tag.clone());
        }
    }
    seen.into_values().collect()
}

// ----- Merging & Deduplication Internals -----

#[derive(Default)]
struct LibraryBuilder {
    entries: Vec<LibraryEntry>,
    by_key: HashMap<String, usize>,
    by_doi: HashMap<String, usize>,
    by_arxiv: HashMap<String, usize>,
    by_pdf: HashMap<PathBuf, usize>,
}

impl LibraryBuilder {
    fn ingest_bib(&mut self, bib_path: &Path, source: EntrySource, zotero_dir: &Path) {
        let Some(text) = read_regular_bounded(bib_path, MAX_BIB_BYTES) else {
            return;
        };
        let bib_dir = bib_path.parent();
        for bib in lemma_syntax::scan_bib(&text) {
            let doi = bib.doi.as_deref().and_then(normalize_doi);
            let url = bib.url.filter(|u| !u.trim().is_empty());
            let arxiv = bib
                .eprint
                .as_deref()
                .filter(|_| {
                    bib.archive_prefix
                        .as_deref()
                        .is_none_or(|p| p.eq_ignore_ascii_case("arxiv"))
                })
                .and_then(normalize_arxiv_id)
                .or_else(|| {
                    url.as_deref()
                        .filter(|u| {
                            let l = u.to_ascii_lowercase();
                            l.contains("arxiv.org/abs/") || l.contains("arxiv.org/pdf/")
                        })
                        .and_then(normalize_arxiv_id)
                });
            let pdf_path = bib
                .file
                .as_deref()
                .and_then(|raw| {
                    let pdfs = lemma_syntax::pdf_paths_from_file_field(raw);
                    let resolved: Vec<PathBuf> = pdfs
                        .iter()
                        .filter_map(|p| resolve_zotero_attachment(p, bib_dir, zotero_dir))
                        .collect();
                    resolved
                        .iter()
                        .find(|p| p.is_file())
                        .or_else(|| resolved.first())
                        .cloned()
                        .or_else(|| resolve_zotero_attachment(raw, bib_dir, zotero_dir))
                })
                .map(|p| normalize(&p));
            let tags = parse_keywords(bib.keywords.as_deref());

            let entry = LibraryEntry {
                id: bib.key.clone(),
                key: bib.key,
                kind: bib.kind,
                title: bib.title.unwrap_or_default(),
                author: bib.author.unwrap_or_default(),
                year: bib.year.unwrap_or_default(),
                venue: bib.venue.unwrap_or_default(),
                doi,
                arxiv,
                url,
                pdf_path,
                tags,
                source: source.clone(),
            };
            self.merge_or_insert(entry);
        }
    }

    fn ingest_zotero(&mut self, item: &ZoteroItem) {
        let key = item
            .citekey
            .clone()
            .filter(|k| !k.trim().is_empty())
            .unwrap_or_else(|| item.key.clone());
        let id = if !key.is_empty() {
            key.clone()
        } else {
            format!("zotero:{}", item.key)
        };
        let entry = LibraryEntry {
            id,
            key,
            kind: if item.kind.is_empty() {
                "misc".to_owned()
            } else {
                item.kind.clone()
            },
            title: item.title.clone(),
            author: item.authors.clone(),
            year: item.year.clone().unwrap_or_default(),
            venue: item.venue.clone().unwrap_or_default(),
            doi: item.doi.as_deref().and_then(normalize_doi),
            arxiv: item.arxiv.as_deref().and_then(normalize_arxiv_id),
            url: item.url.clone(),
            pdf_path: item.pdf_path.as_deref().map(normalize),
            tags: item.tags.clone(),
            source: EntrySource::Zotero,
        };
        self.merge_or_insert(entry);
    }

    fn ingest_local_pdf(&mut self, pdf_path: PathBuf) {
        let norm = normalize(&pdf_path);
        if self.by_pdf.contains_key(&norm) {
            return;
        }
        let stem = norm
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .trim()
            .to_owned();

        // Attach to an existing entry whose citekey or arXiv ID matches the filename stem.
        let stem_lower = stem.to_ascii_lowercase();
        let matched_idx = self.by_key.get(&stem_lower).copied().or_else(|| {
            let arxiv_candidate =
                normalize_arxiv_id(&stem).or_else(|| normalize_arxiv_id(&stem.replace('_', "/")));
            arxiv_candidate
                .as_deref()
                .and_then(|id| self.by_arxiv.get(&id.to_ascii_lowercase()).copied())
        });
        if let Some(idx) = matched_idx {
            if self.entries[idx].pdf_path.is_none() {
                self.entries[idx].pdf_path = Some(norm.clone());
                self.by_pdf.insert(norm, idx);
            }
            return;
        }

        let hash = fnv1a64(&[norm.as_os_str().as_encoded_bytes()]);
        let title = if stem.is_empty() {
            norm.display().to_string()
        } else {
            stem.replace(['_', '-'], " ")
        };
        let arxiv =
            normalize_arxiv_id(&stem).or_else(|| normalize_arxiv_id(&stem.replace('_', "/")));
        let entry = LibraryEntry {
            id: format!("pdf:{hash:016x}"),
            key: String::new(),
            kind: "pdf".to_owned(),
            title,
            author: String::new(),
            year: String::new(),
            venue: String::new(),
            doi: None,
            arxiv,
            url: None,
            pdf_path: Some(norm),
            tags: Vec::new(),
            source: EntrySource::LocalPdf,
        };
        self.merge_or_insert(entry);
    }

    fn find_existing(&self, entry: &LibraryEntry) -> Option<usize> {
        if !entry.key.is_empty()
            && let Some(&idx) = self.by_key.get(&entry.key.to_ascii_lowercase())
        {
            return Some(idx);
        }
        if let Some(doi) = &entry.doi
            && let Some(&idx) = self.by_doi.get(&doi.to_ascii_lowercase())
        {
            return Some(idx);
        }
        if let Some(arxiv) = &entry.arxiv
            && let Some(&idx) = self.by_arxiv.get(&arxiv.to_ascii_lowercase())
        {
            return Some(idx);
        }
        if let Some(pdf) = &entry.pdf_path
            && let Some(&idx) = self.by_pdf.get(pdf)
        {
            return Some(idx);
        }
        None
    }

    fn merge_or_insert(&mut self, incoming: LibraryEntry) {
        if let Some(idx) = self.find_existing(&incoming) {
            let existing = &mut self.entries[idx];
            if existing.key.is_empty() && !incoming.key.is_empty() {
                existing.key = incoming.key;
            }
            if existing.title.is_empty() && !incoming.title.is_empty() {
                existing.title = incoming.title;
            }
            if existing.author.is_empty() && !incoming.author.is_empty() {
                existing.author = incoming.author;
            }
            if existing.year.is_empty() && !incoming.year.is_empty() {
                existing.year = incoming.year;
            }
            if existing.venue.is_empty() && !incoming.venue.is_empty() {
                existing.venue = incoming.venue;
            }
            if existing.doi.is_none() && incoming.doi.is_some() {
                existing.doi = incoming.doi;
            }
            if existing.arxiv.is_none() && incoming.arxiv.is_some() {
                existing.arxiv = incoming.arxiv;
            }
            if existing.url.is_none() && incoming.url.is_some() {
                existing.url = incoming.url;
            }
            if existing.pdf_path.is_none() && incoming.pdf_path.is_some() {
                existing.pdf_path = incoming.pdf_path;
            }
            merge_tags(&mut existing.tags, &incoming.tags);
            self.index_entry(idx);
        } else {
            let idx = self.entries.len();
            self.entries.push(incoming);
            self.index_entry(idx);
        }
    }

    fn index_entry(&mut self, idx: usize) {
        let e = &self.entries[idx];
        if !e.key.is_empty() {
            self.by_key.entry(e.key.to_ascii_lowercase()).or_insert(idx);
        }
        if let Some(doi) = &e.doi {
            self.by_doi.entry(doi.to_ascii_lowercase()).or_insert(idx);
        }
        if let Some(arxiv) = &e.arxiv {
            self.by_arxiv
                .entry(arxiv.to_ascii_lowercase())
                .or_insert(idx);
        }
        if let Some(pdf) = &e.pdf_path {
            self.by_pdf.entry(pdf.clone()).or_insert(idx);
        }
    }

    fn apply_pdf_links(&mut self, links: &BTreeMap<String, PathBuf>) {
        for idx in 0..self.entries.len() {
            let linked = links
                .get(&self.entries[idx].key)
                .or_else(|| links.get(&self.entries[idx].id));
            if let Some(pdf) = linked {
                let norm = normalize(pdf);
                self.entries[idx].pdf_path = Some(norm.clone());
                self.by_pdf.insert(norm, idx);
            }
        }
    }

    fn apply_custom_tags(&mut self, custom_tags: &BTreeMap<String, Vec<String>>) {
        for entry in &mut self.entries {
            if let Some(tags) = custom_tags.get(&entry.key) {
                merge_tags(&mut entry.tags, tags);
            }
            if entry.id != entry.key
                && let Some(tags) = custom_tags.get(&entry.id)
            {
                merge_tags(&mut entry.tags, tags);
            }
        }
    }
}

fn merge_tags(dest: &mut Vec<String>, extra: &[String]) {
    for tag in extra {
        let tag = tag.trim();
        if !tag.is_empty() && !dest.iter().any(|t| t.eq_ignore_ascii_case(tag)) {
            dest.push(tag.to_owned());
        }
    }
}

fn matches_filter(entry: &LibraryEntry, filter: &LibraryFilter) -> bool {
    match filter {
        LibraryFilter::All => true,
        LibraryFilter::Project => matches!(entry.source, EntrySource::ProjectBib(_)),
        LibraryFilter::WithPdf => entry.pdf_path.is_some(),
        LibraryFilter::Zotero => matches!(entry.source, EntrySource::Zotero),
        LibraryFilter::Tag(tag) => entry.tags.iter().any(|t| t.eq_ignore_ascii_case(tag)),
    }
}

fn searchable_text(entry: &LibraryEntry) -> String {
    let mut parts = Vec::with_capacity(8);
    if !entry.key.is_empty() {
        parts.push(entry.key.as_str());
    }
    if !entry.title.is_empty() {
        parts.push(entry.title.as_str());
    }
    if !entry.author.is_empty() {
        parts.push(entry.author.as_str());
    }
    if !entry.year.is_empty() {
        parts.push(entry.year.as_str());
    }
    if !entry.venue.is_empty() {
        parts.push(entry.venue.as_str());
    }
    if let Some(doi) = &entry.doi {
        parts.push(doi.as_str());
    }
    if let Some(arxiv) = &entry.arxiv {
        parts.push(arxiv.as_str());
    }
    for tag in &entry.tags {
        parts.push(tag.as_str());
    }
    parts.join(" ")
}

/// Walks `root` up to `max_depth` collecting up to `limit` regular `.pdf` files, skipping hidden
/// entries and symlinks.
fn collect_pdfs(root: &Path, max_depth: usize, limit: usize) -> Vec<PathBuf> {
    if limit == 0 || !root.is_dir() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut queue = std::collections::VecDeque::from([(root.to_path_buf(), 0usize)]);
    while let Some((dir, depth)) = queue.pop_front() {
        if out.len() >= limit {
            break;
        }
        let Ok(read_dir) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut items: Vec<_> = read_dir.flatten().collect();
        items.sort_by_key(|e| e.file_name());
        for item in items {
            if out.len() >= limit {
                break;
            }
            if item
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with('.'))
            {
                continue;
            }
            let Ok(ft) = item.file_type() else {
                continue;
            };
            let path = item.path();
            if ft.is_file() {
                if path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
                {
                    out.push(path);
                }
            } else if ft.is_dir() && depth < max_depth {
                queue.push_back((path, depth + 1));
            }
        }
    }
    out
}

fn parse_keywords(raw: Option<&str>) -> Vec<String> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for part in raw.split([',', ';']) {
        let t = part.trim();
        if !t.is_empty()
            && !out
                .iter()
                .any(|existing: &String| existing.eq_ignore_ascii_case(t))
        {
            out.push(t.to_owned());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_state_round_trip_and_pdf_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("state").join("library.json");
        let pdf = dir.path().join("papers").join("einstein.pdf");
        std::fs::create_dir_all(pdf.parent().unwrap()).unwrap();
        std::fs::write(&pdf, b"%PDF-1.4\n").unwrap();

        assert_eq!(LibraryState::load(&file), LibraryState::default());

        let mut st = LibraryState::default();
        st.attach_pdf("einstein1905", pdf.clone());
        st.add_tag("einstein1905", "Relativity");
        st.add_tag("einstein1905", "relativity"); // case-insensitive dedup
        st.add_tag("einstein1905", "physics");
        assert_eq!(
            st.find_key_for_pdf(&dir.path().join("papers").join(".").join("einstein.pdf")),
            Some("einstein1905".into())
        );

        st.save(&file).unwrap();
        let mut loaded = LibraryState::load(&file);
        assert_eq!(loaded, st);
        assert_eq!(
            loaded.custom_tags["einstein1905"],
            vec!["Relativity", "physics"]
        );

        assert!(loaded.remove_tag("einstein1905", "PHYSICS"));
        assert!(!loaded.remove_tag("einstein1905", "missing"));
        assert!(loaded.detach_pdf("einstein1905"));
        assert!(!loaded.detach_pdf("einstein1905"));
        assert_eq!(loaded.find_key_for_pdf(&pdf), None);
    }

    #[test]
    fn build_entries_merges_deduplicates_and_enriches() {
        let dir = tempfile::tempdir().unwrap();
        let zotero_dir = dir.path().join("Zotero");
        let zotero_pdf = zotero_dir
            .join("storage")
            .join("ABCD1234")
            .join("relativity.pdf");
        std::fs::create_dir_all(zotero_pdf.parent().unwrap()).unwrap();
        std::fs::write(&zotero_pdf, b"%PDF-1.4\n").unwrap();

        let pdf_dir = dir.path().join("pdfs");
        std::fs::create_dir_all(&pdf_dir).unwrap();
        let arxiv_pdf = pdf_dir.join("2301.01234.pdf");
        let standalone_pdf = pdf_dir.join("my_notes.pdf");
        let linked_pdf = pdf_dir.join("custom_copy.pdf");
        std::fs::write(&arxiv_pdf, b"%PDF-1.4\n").unwrap();
        std::fs::write(&standalone_pdf, b"%PDF-1.4\n").unwrap();
        std::fs::write(&linked_pdf, b"%PDF-1.4\n").unwrap();

        let proj_bib = dir.path().join("project.bib");
        std::fs::write(
            &proj_bib,
            r#"
@article{einstein1905,
  author = {Albert Einstein},
  title = {On the Electrodynamics of Moving Bodies},
  year = {1905},
  doi = {10.1002/andp.19053221004},
  keywords = {relativity, physics}
}
@misc{muller2023,
  author = {Jean-Pierre Müller},
  title = {Étale Cohomology},
  year = {2023},
  eprint = {2301.01234},
  archiveprefix = {arXiv}
}
"#,
        )
        .unwrap();

        let lib_bib = dir.path().join("global.bib");
        std::fs::write(
            &lib_bib,
            r#"
@article{einstein_dup,
  author = {Albert Einstein},
  title = {On the Electrodynamics of Moving Bodies},
  journal = {Annalen der Physik},
  doi = {10.1002/andp.19053221004},
  file = {storage:ABCD1234/relativity.pdf},
  keywords = {classic}
}
@book{knuth1984,
  author = {Donald E. Knuth},
  title = {The TeXbook},
  publisher = {Addison-Wesley},
  year = {1984}
}
"#,
        )
        .unwrap();

        let zotero_items = vec![
            // Duplicate of muller2023 by arXiv ID -> enriches venue/tags without duplicating.
            ZoteroItem {
                key: "Z1".into(),
                citekey: Some("muller_zot".into()),
                kind: "article".into(),
                title: "Étale Cohomology".into(),
                authors: "Jean-Pierre Müller".into(),
                year: Some("2023".into()),
                venue: Some("J. Alg. Geom.".into()),
                doi: None,
                arxiv: Some("2301.01234".into()),
                url: Some("https://arxiv.org/abs/2301.01234".into()),
                tags: vec!["algebra".into()],
                pdf_path: None,
            },
            // Distinct Zotero-only item.
            ZoteroItem {
                key: "Z2".into(),
                citekey: Some("grothendieck1957".into()),
                kind: "article".into(),
                title: "Sur quelques points d'algèbre homologique".into(),
                authors: "Alexander Grothendieck".into(),
                year: Some("1957".into()),
                venue: Some("Tohoku Math. J.".into()),
                doi: Some("10.2748/tmj/1178244839".into()),
                arxiv: None,
                url: None,
                tags: vec!["homological".into()],
                pdf_path: None,
            },
        ];

        let mut state = LibraryState::default();
        state.attach_pdf("knuth1984", linked_pdf.clone());
        state.add_tag("knuth1984", "TeX");

        let entries = build_entries(
            std::slice::from_ref(&proj_bib),
            std::slice::from_ref(&lib_bib),
            &zotero_items,
            &[pdf_dir],
            &zotero_dir,
            &state,
        );

        // Expect 5 entries: einstein1905, muller2023, knuth1984, grothendieck1957, my_notes.pdf
        assert_eq!(entries.len(), 5, "{entries:#?}");

        let einstein = entries.iter().find(|e| e.key == "einstein1905").unwrap();
        assert_eq!(
            einstein.source,
            EntrySource::ProjectBib(normalize(&proj_bib))
        );
        assert_eq!(einstein.venue, "Annalen der Physik");
        assert_eq!(einstein.pdf_path, Some(normalize(&zotero_pdf)));
        assert_eq!(einstein.tags, vec!["relativity", "physics", "classic"]);

        let muller = entries.iter().find(|e| e.key == "muller2023").unwrap();
        assert_eq!(muller.venue, "J. Alg. Geom.");
        assert_eq!(muller.pdf_path, Some(normalize(&arxiv_pdf)));
        assert_eq!(muller.tags, vec!["algebra"]);

        let knuth = entries.iter().find(|e| e.key == "knuth1984").unwrap();
        assert_eq!(knuth.source, EntrySource::LibraryBib(normalize(&lib_bib)));
        assert_eq!(knuth.pdf_path, Some(normalize(&linked_pdf)));
        assert_eq!(knuth.tags, vec!["TeX"]);

        let groth = entries
            .iter()
            .find(|e| e.key == "grothendieck1957")
            .unwrap();
        assert_eq!(groth.source, EntrySource::Zotero);

        let local = entries
            .iter()
            .find(|e| e.source == EntrySource::LocalPdf)
            .unwrap();
        assert_eq!(local.pdf_path, Some(normalize(&standalone_pdf)));
        assert_eq!(local.title, "my notes");
    }

    #[test]
    fn filter_entries_supports_filters_and_fuzzy_queries() {
        let entries = vec![
            LibraryEntry {
                id: "einstein1905".into(),
                key: "einstein1905".into(),
                kind: "article".into(),
                title: "On the Electrodynamics of Moving Bodies".into(),
                author: "Albert Einstein".into(),
                year: "1905".into(),
                venue: "Annalen der Physik".into(),
                doi: Some("10.1002/andp.19053221004".into()),
                arxiv: None,
                url: None,
                pdf_path: Some(PathBuf::from("/tmp/einstein.pdf")),
                tags: vec!["relativity".into(), "physics".into()],
                source: EntrySource::ProjectBib(PathBuf::from("/p/refs.bib")),
            },
            LibraryEntry {
                id: "knuth1984".into(),
                key: "knuth1984".into(),
                kind: "book".into(),
                title: "The TeXbook".into(),
                author: "Donald E. Knuth".into(),
                year: "1984".into(),
                venue: "Addison-Wesley".into(),
                doi: None,
                arxiv: None,
                url: None,
                pdf_path: None,
                tags: vec!["TeX".into()],
                source: EntrySource::Zotero,
            },
        ];

        assert_eq!(filter_entries(&entries, "", LibraryFilter::All).len(), 2);
        assert_eq!(
            filter_entries(&entries, "", LibraryFilter::Project)
                .into_iter()
                .map(|e| e.key.as_str())
                .collect::<Vec<_>>(),
            vec!["einstein1905"]
        );
        assert_eq!(
            filter_entries(&entries, "", LibraryFilter::WithPdf)
                .into_iter()
                .map(|e| e.key.as_str())
                .collect::<Vec<_>>(),
            vec!["einstein1905"]
        );
        assert_eq!(
            filter_entries(&entries, "", LibraryFilter::Zotero)
                .into_iter()
                .map(|e| e.key.as_str())
                .collect::<Vec<_>>(),
            vec!["knuth1984"]
        );
        assert_eq!(
            filter_entries(&entries, "", LibraryFilter::Tag("PHYSICS".into()))
                .into_iter()
                .map(|e| e.key.as_str())
                .collect::<Vec<_>>(),
            vec!["einstein1905"]
        );

        // Multi-word fuzzy match across author + year.
        let hits = filter_entries(&entries, "einstein 1905", LibraryFilter::All);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].key, "einstein1905");

        // Tag query.
        let hits = filter_entries(&entries, "texbook", LibraryFilter::All);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].key, "knuth1984");

        // All tags helper.
        assert_eq!(all_tags(&entries), vec!["physics", "relativity", "TeX"]);
    }
}
