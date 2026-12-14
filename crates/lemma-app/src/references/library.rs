//! Unified Zotero-style Reference Library model (`library.json`, `.bib`, Zotero, local PDFs).

use super::zotero::{
    ZoteroItem, is_pdf, normalize_arxiv_id, normalize_doi, resolve_zotero_attachment,
};
use crate::fsutil::read_regular_bounded;
use crate::workspace::normalize;
use lemma_core::fnv1a64;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};

const MAX_BYTES: u64 = 16 << 20;
const MAX_PDFS_PER_DIR: usize = 500;
const MAX_PDF_DIR_DEPTH: usize = 2;

macro_rules! structs {
    ($($(#[$m:meta])* $vis:vis struct $n:ident { $($fv:vis $f:ident: $t:ty),* $(,)? })*) => {
        $($(#[$m])* $vis struct $n { $($fv $f: $t),* })*
    };
}
macro_rules! body {
    ($($t:tt)*) => {{ $($t)* }};
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EntrySource {
    ProjectBib(PathBuf),
    LibraryBib(PathBuf),
    Zotero,
    LocalPdf,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LibraryFilter {
    #[default]
    All,
    Project,
    WithPdf,
    Zotero,
    Tag(String),
}

structs! {
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct LibraryEntry { pub id: String, pub key: String, pub kind: String, pub title: String, pub author: String, pub year: String, pub venue: String, pub doi: Option<String>, pub arxiv: Option<String>, pub url: Option<String>, pub pdf_path: Option<PathBuf>, pub tags: Vec<String>, pub source: EntrySource }
    #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(default)]
    pub struct LibraryState { pub pdf_links: BTreeMap<String, PathBuf>, pub custom_tags: BTreeMap<String, Vec<String>>, pub imported_items: Vec<ZoteroItem>, pub extra_bibs: Vec<PathBuf>, pub extra_pdf_dirs: Vec<PathBuf> }
    #[derive(Default)]
    struct Builder { entries: Vec<LibraryEntry>, by_key: HashMap<String, usize>, by_doi: HashMap<String, usize>, by_arxiv: HashMap<String, usize>, by_pdf: HashMap<PathBuf, usize> }
}

impl LibraryState {
    pub fn load(path: &Path) -> Self {
        super::load_json(path, MAX_BYTES, "library state")
    }
    pub fn save(&self, path: &Path) -> io::Result<()> {
        super::save_json(path, self)
    }
    pub fn attach_pdf(&mut self, key: &str, pdf: PathBuf) {
        self.pdf_links.insert(key.into(), normalize(&pdf));
    }
    pub fn detach_pdf(&mut self, key: &str) -> bool {
        self.pdf_links.remove(key).is_some()
    }

    pub fn add_tag(&mut self, key: &str, tag: &str) {
        body! {
            let t = tag.trim();
            if t.is_empty() { return; }
            let list = self.custom_tags.entry(key.into()).or_default();
            if !list.iter().any(|x| x.eq_ignore_ascii_case(t)) { list.push(t.into()); }
        }
    }

    pub fn remove_tag(&mut self, key: &str, tag: &str) -> bool {
        body! {
            let Some(list) = self.custom_tags.get_mut(key) else { return false };
            let n = list.len();
            list.retain(|x| !x.eq_ignore_ascii_case(tag));
            let removed = list.len() != n;
            if list.is_empty() { self.custom_tags.remove(key); }
            removed
        }
    }

    pub fn find_key_for_pdf(&self, pdf: &Path) -> Option<String> {
        body! {
            let tgt = normalize(pdf);
            let same = |p: &Path| p == tgt.as_path() || normalize(p) == tgt;
            self.pdf_links.iter().find(|(_, p)| same(p)).map(|(k, _)| k.clone()).or_else(|| {
                self.imported_items.iter().find(|it| it.pdf_path.as_deref().is_some_and(same))
                    .map(|it| it.citekey.clone().unwrap_or_else(|| it.key.clone()))
            })
        }
    }
}

pub fn build_entries(
    project_bibs: &[PathBuf],
    library_bibs: &[PathBuf],
    zotero_items: &[ZoteroItem],
    pdf_dirs: &[PathBuf],
    zotero_dir: &Path,
    state: &LibraryState,
) -> Vec<LibraryEntry> {
    body! {
        let (mut b, mut seen, mut seen_dirs) = (Builder::default(), HashSet::new(), HashSet::new());
        for (bib, proj) in project_bibs.iter().map(|p| (p, true)).chain(library_bibs.iter().chain(&state.extra_bibs).map(|p| (p, false))) {
            let n = normalize(bib);
            if seen.insert(n.clone()) {
                let src = if proj { EntrySource::ProjectBib(n.clone()) } else { EntrySource::LibraryBib(n.clone()) };
                b.ingest_bib(&n, src, zotero_dir);
            }
        }
        for item in zotero_items.iter().chain(&state.imported_items) { b.ingest_zotero(item); }
        b.apply_pdf_links(&state.pdf_links);
        for dir in pdf_dirs.iter().chain(&state.extra_pdf_dirs) {
            let n = normalize(dir);
            if seen_dirs.insert(n.clone()) {
                for pdf in collect_pdfs(&n, MAX_PDF_DIR_DEPTH, MAX_PDFS_PER_DIR) { b.ingest_local_pdf(pdf); }
            }
        }
        b.apply_pdf_links(&state.pdf_links);
        for e in &mut b.entries {
            if let Some(ts) = state.custom_tags.get(&e.key) { merge_tags(&mut e.tags, ts); }
            if e.id != e.key && let Some(ts) = state.custom_tags.get(&e.id) { merge_tags(&mut e.tags, ts); }
        }
        b.entries
    }
}

pub fn filter_entries<'a>(
    entries: &'a [LibraryEntry],
    query: &str,
    filter: LibraryFilter,
) -> Vec<&'a LibraryEntry> {
    body! {
        let filtered: Vec<_> = entries.iter().filter(|e| match &filter {
            LibraryFilter::All => true,
            LibraryFilter::Project => matches!(e.source, EntrySource::ProjectBib(_)),
            LibraryFilter::WithPdf => e.pdf_path.is_some(),
            LibraryFilter::Zotero => matches!(e.source, EntrySource::Zotero),
            LibraryFilter::Tag(t) => e.tags.iter().any(|x| x.eq_ignore_ascii_case(t)),
        }).collect();
        let q = query.trim();
        let Some(mut matcher) = (!q.is_empty()).then(|| crate::palette::matcher(q)).flatten() else { return filtered };
        let hays: Vec<_> = filtered.iter().map(|e| searchable(e)).collect();
        let low = q.to_ascii_lowercase();
        let mut scored: Vec<_> = matcher.match_list(&hays).into_iter().map(|m| {
            let (i, mut s) = (m.index as usize, i32::from(m.score));
            let e = filtered[i];
            s += if e.key.eq_ignore_ascii_case(q) { 500 } else if e.key.to_ascii_lowercase().starts_with(&low) { 200 } else { 0 };
            s += 80 * i32::from(e.title.to_ascii_lowercase().contains(&low)) + 60 * i32::from(e.author.to_ascii_lowercase().contains(&low));
            (s, i)
        }).collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        scored.into_iter().map(|(_, i)| filtered[i]).collect()
    }
}

pub fn all_tags(entries: &[LibraryEntry]) -> Vec<String> {
    body! {
        let mut seen = BTreeMap::new();
        for t in entries.iter().flat_map(|e| &e.tags) { seen.entry(t.to_ascii_lowercase()).or_insert_with(|| t.clone()); }
        seen.into_values().collect()
    }
}

impl Builder {
    fn ingest_bib(&mut self, bib_path: &Path, source: EntrySource, zdir: &Path) {
        body! {
            let Some(text) = read_regular_bounded(bib_path, MAX_BYTES) else { return };
            let dir = bib_path.parent();
            for b in lemma_syntax::scan_bib(&text) {
                let arxiv = super::bib_entry_arxiv(&b);
                let url = b.url.filter(|u| !u.trim().is_empty());
                let pdf_path = b.file.as_deref().and_then(|raw| {
                    let res: Vec<_> = lemma_syntax::pdf_paths_from_file_field(raw).iter()
                        .filter_map(|p| resolve_zotero_attachment(p, dir, zdir)).collect();
                    res.iter().find(|p| p.is_file()).or_else(|| res.first()).cloned()
                        .or_else(|| resolve_zotero_attachment(raw, dir, zdir))
                }).map(|p| normalize(&p));
                let mut tags = vec![];
                if let Some(kw) = b.keywords.as_deref() {
                    let ps: Vec<_> = kw.split([',', ';']).map(str::to_owned).collect();
                    merge_tags(&mut tags, &ps);
                }
                self.merge_or_insert(LibraryEntry {
                    id: b.key.clone(), key: b.key, kind: b.kind, title: b.title.unwrap_or_default(),
                    author: b.author.unwrap_or_default(), year: b.year.unwrap_or_default(), venue: b.venue.unwrap_or_default(),
                    doi: b.doi.as_deref().and_then(normalize_doi), arxiv, url, pdf_path, tags, source: source.clone(),
                });
            }
        }
    }

    fn ingest_zotero(&mut self, it: &ZoteroItem) {
        body! {
            let key = it.citekey.clone().filter(|k| !k.trim().is_empty()).unwrap_or_else(|| it.key.clone());
            let id = if key.is_empty() { format!("zotero:{}", it.key) } else { key.clone() };
            let kind = if it.kind.is_empty() { "misc".into() } else { it.kind.clone() };
            self.merge_or_insert(LibraryEntry {
                id, key, kind, title: it.title.clone(), author: it.authors.clone(),
                year: it.year.clone().unwrap_or_default(), venue: it.venue.clone().unwrap_or_default(),
                doi: it.doi.as_deref().and_then(normalize_doi), arxiv: it.arxiv.as_deref().and_then(normalize_arxiv_id),
                url: it.url.clone(), pdf_path: it.pdf_path.as_deref().map(normalize), tags: it.tags.clone(), source: EntrySource::Zotero,
            });
        }
    }

    fn ingest_local_pdf(&mut self, pdf_path: PathBuf) {
        body! {
            let norm = normalize(&pdf_path);
            if self.by_pdf.contains_key(&norm) { return; }
            let stem = norm.file_stem().and_then(|s| s.to_str()).unwrap_or("").trim().to_owned();
            let arxiv = normalize_arxiv_id(&stem).or_else(|| normalize_arxiv_id(&stem.replace('_', "/")));
            let hit = self.by_key.get(&stem.to_ascii_lowercase()).copied()
                .or_else(|| arxiv.as_deref().and_then(|id| self.by_arxiv.get(&id.to_ascii_lowercase()).copied()));
            if let Some(i) = hit {
                if self.entries[i].pdf_path.is_none() { self.entries[i].pdf_path = Some(norm.clone()); self.by_pdf.insert(norm, i); }
                return;
            }
            let hash = fnv1a64(&[norm.as_os_str().as_encoded_bytes()]);
            let title = if stem.is_empty() { norm.display().to_string() } else { stem.replace(['_', '-'], " ") };
            self.merge_or_insert(LibraryEntry {
                id: format!("pdf:{hash:016x}"), key: String::new(), kind: "pdf".into(), title,
                author: String::new(), year: String::new(), venue: String::new(),
                doi: None, arxiv, url: None, pdf_path: Some(norm), tags: vec![], source: EntrySource::LocalPdf,
            });
        }
    }

    fn find_existing(&self, e: &LibraryEntry) -> Option<usize> {
        body! {
            let look = |m: &HashMap<String, usize>, s: &str| m.get(&s.to_ascii_lowercase()).copied();
            (!e.key.is_empty()).then(|| look(&self.by_key, &e.key)).flatten()
                .or_else(|| e.doi.as_deref().and_then(|s| look(&self.by_doi, s)))
                .or_else(|| e.arxiv.as_deref().and_then(|s| look(&self.by_arxiv, s)))
                .or_else(|| e.pdf_path.as_ref().and_then(|p| self.by_pdf.get(p).copied()))
        }
    }

    fn merge_or_insert(&mut self, inc: LibraryEntry) {
        body! {
            let i = if let Some(i) = self.find_existing(&inc) {
                let ex = &mut self.entries[i];
                for (d, s) in [(&mut ex.key, inc.key), (&mut ex.title, inc.title), (&mut ex.author, inc.author), (&mut ex.year, inc.year), (&mut ex.venue, inc.venue)] {
                    if d.is_empty() && !s.is_empty() { *d = s; }
                }
                for (d, s) in [(&mut ex.doi, inc.doi), (&mut ex.arxiv, inc.arxiv), (&mut ex.url, inc.url)] {
                    if d.is_none() { *d = s; }
                }
                if ex.pdf_path.is_none() { ex.pdf_path = inc.pdf_path; }
                merge_tags(&mut ex.tags, &inc.tags);
                i
            } else {
                let i = self.entries.len(); self.entries.push(inc); i
            };
            let e = &self.entries[i];
            if !e.key.is_empty() { self.by_key.entry(e.key.to_ascii_lowercase()).or_insert(i); }
            if let Some(d) = &e.doi { self.by_doi.entry(d.to_ascii_lowercase()).or_insert(i); }
            if let Some(a) = &e.arxiv { self.by_arxiv.entry(a.to_ascii_lowercase()).or_insert(i); }
            if let Some(p) = &e.pdf_path { self.by_pdf.entry(p.clone()).or_insert(i); }
        }
    }

    fn apply_pdf_links(&mut self, links: &BTreeMap<String, PathBuf>) {
        body! {
            for (i, e) in self.entries.iter_mut().enumerate() {
                if let Some(pdf) = links.get(&e.key).or_else(|| links.get(&e.id)) {
                    let n = normalize(pdf); e.pdf_path = Some(n.clone()); self.by_pdf.insert(n, i);
                }
            }
        }
    }
}

fn merge_tags(dest: &mut Vec<String>, extra: &[String]) {
    for t in extra.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if !dest.iter().any(|x| x.eq_ignore_ascii_case(t)) {
            dest.push(t.into());
        }
    }
}

fn searchable(e: &LibraryEntry) -> String {
    body! {
        [&e.key, &e.title, &e.author, &e.year, &e.venue].into_iter().map(String::as_str)
            .chain(e.doi.as_deref()).chain(e.arxiv.as_deref()).chain(e.tags.iter().map(String::as_str))
            .filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ")
    }
}

fn collect_pdfs(root: &Path, max_depth: usize, limit: usize) -> Vec<PathBuf> {
    body! {
        if limit == 0 || !root.is_dir() { return vec![]; }
        let (mut out, mut q) = (vec![], VecDeque::from([(root.to_path_buf(), 0usize)]));
        while let Some((dir, depth)) = q.pop_front() {
            if out.len() >= limit { break; }
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            let mut items: Vec<_> = rd.flatten().collect();
            items.sort_by_key(|e| e.file_name());
            for it in items {
                if out.len() >= limit { break; }
                if it.file_name().to_str().is_some_and(|n| n.starts_with('.')) { continue; }
                let Ok(ft) = it.file_type() else { continue };
                let p = it.path();
                if ft.is_file() && is_pdf(&p) { out.push(p); } else if ft.is_dir() && depth < max_depth { q.push_back((p, depth + 1)); }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_build_dedup_and_filter() {
        body! {
            let dir = tempfile::tempdir().unwrap();
            let (file, zdir, pdir) = (dir.path().join("s/lib.json"), dir.path().join("Z"), dir.path().join("p"));
            let zpdf = zdir.join("storage/ABCD/rel.pdf");
            let _ = std::fs::create_dir_all(zpdf.parent().unwrap());
            let _ = std::fs::create_dir_all(&pdir);
            for p in [&zpdf, &pdir.join("2301.01234.pdf"), &pdir.join("my_notes.pdf"), &pdir.join("c.pdf")] {
                std::fs::write(p, b"%PDF-1.4\n").unwrap();
            }
            let mut st = LibraryState::default();
            st.attach_pdf("knuth1984", pdir.join("c.pdf"));
            st.add_tag("knuth1984", "TeX"); st.add_tag("knuth1984", "tex");
            st.save(&file).unwrap();
            let mut ld = LibraryState::load(&file);
            assert_eq!((ld.clone(), ld.find_key_for_pdf(&pdir.join("./c.pdf"))), (st.clone(), Some("knuth1984".into())));
            assert!(ld.remove_tag("knuth1984", "TEX") && ld.detach_pdf("knuth1984"));
            let (pb, lb) = (dir.path().join("p.bib"), dir.path().join("g.bib"));
            std::fs::write(&pb, "@article{einstein1905, author={Albert Einstein}, title={Electrodynamics}, year={1905}, doi={10.1002/andp.19053221004}, keywords={relativity, physics}}\n@misc{muller2023, author={Jean-Pierre Müller}, title={Étale}, year={2023}, eprint={2301.01234}, archiveprefix={arXiv}}\n").unwrap();
            std::fs::write(&lb, "@article{e_dup, author={Albert Einstein}, journal={Annalen}, doi={10.1002/andp.19053221004}, file={storage:ABCD/rel.pdf}, keywords={classic}}\n@book{knuth1984, author={Donald Knuth}, title={The TeXbook}, publisher={AW}, year={1984}}\n").unwrap();
            let z1 = ZoteroItem { key: "Z1".into(), citekey: Some("mz".into()), kind: "article".into(), venue: Some("JAG".into()), arxiv: Some("2301.01234".into()), tags: vec!["algebra".into()], ..Default::default() };
            let z2 = ZoteroItem { key: "Z2".into(), citekey: Some("g57".into()), kind: "article".into(), title: "Alg".into(), doi: Some("10.2748/tmj/1178244839".into()), tags: vec!["hom".into()], ..Default::default() };
            let es = build_entries(&[pb], &[lb], &[z1, z2], std::slice::from_ref(&pdir), &zdir, &st);
            let by = |k: &str| es.iter().find(|e| e.key == k).unwrap();
            assert_eq!(es.len(), 5);
            assert_eq!((&*by("einstein1905").venue, by("einstein1905").pdf_path.as_ref()), ("Annalen", Some(&normalize(&zpdf))));
            assert_eq!(by("einstein1905").tags, ["relativity", "physics", "classic"]);
            assert_eq!((&*by("muller2023").venue, by("muller2023").pdf_path.as_ref()), ("JAG", Some(&normalize(&pdir.join("2301.01234.pdf")))));
            assert_eq!(by("knuth1984").pdf_path, Some(normalize(&pdir.join("c.pdf"))));
            assert_eq!(filter_entries(&es, "", LibraryFilter::Project).len(), 2);
            assert_eq!(filter_entries(&es, "", LibraryFilter::WithPdf).len(), 4);
            assert_eq!(filter_entries(&es, "", LibraryFilter::Zotero).len(), 1);
            assert_eq!(filter_entries(&es, "", LibraryFilter::Tag("PHYSICS".into())).len(), 1);
            assert_eq!(filter_entries(&es, "einstein 1905", LibraryFilter::All)[0].key, "einstein1905");
            assert_eq!(filter_entries(&es, "texbook", LibraryFilter::All)[0].key, "knuth1984");
            assert_eq!(all_tags(&es), ["algebra", "classic", "hom", "physics", "relativity", "TeX"]);
        }
    }
}
