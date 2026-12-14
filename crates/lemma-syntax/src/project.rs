//! Project-wide index: file structures, bibliographies, and `.aux` numbers.
use crate::lex::FxBuild;
use crate::{AuxInfo, BibEntry, FileIndex, Include, IncludeKind, Label};
use lemma_core::path::normalize_lexical;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Debug, Default)]
pub struct ProjectIndex {
    pub files: BTreeMap<PathBuf, Arc<FileIndex>>,
    pub bibs: BTreeMap<PathBuf, Arc<Vec<BibEntry>>>,
    pub aux: Arc<AuxInfo>,
}
impl ProjectIndex {
    pub fn update_file(&mut self, path: PathBuf, idx: Arc<FileIndex>) {
        self.files.insert(path, idx);
    }
    pub fn find_label(&self, name: &str) -> Option<(&Path, &Label)> {
        self.files.iter().find_map(|(p, i)| {
            i.labels
                .iter()
                .find(|l| l.name == name)
                .map(|l| (p.as_path(), l))
        })
    }
    pub fn all_labels(&self) -> Vec<(&Path, &Label)> {
        self.files
            .iter()
            .flat_map(|(p, i)| i.labels.iter().map(move |l| (p.as_path(), l)))
            .collect()
    }
    pub fn all_bib(&self) -> Vec<&BibEntry> {
        self.bibs.values().flat_map(|e| e.iter()).collect()
    }
    pub fn packages(&self) -> Vec<String> {
        dedup_sorted(self.files.values().flat_map(|f| &f.packages).cloned())
    }
    pub fn theorem_names(&self) -> Vec<String> {
        let it = self.files.values().flat_map(|f| &f.macros);
        dedup_sorted(it.filter(|m| m.is_theorem).map(|m| m.name.clone()))
    }
    pub fn project_files(&self, root: &Path) -> Vec<PathBuf> {
        self.project_files_with_dirs(root)
            .into_iter()
            .map(|p| p.0)
            .collect()
    }
    pub fn project_files_with_dirs(&self, root: &Path) -> Vec<(PathBuf, PathBuf)> {
        let rd = root.parent().map(normalize_lexical).unwrap_or_default();
        let mut out = vec![(root.to_path_buf(), rd.clone())];
        let mut seen: HashSet<PathBuf, FxBuild> = HashSet::default();
        seen.extend([root.to_path_buf(), normalize_lexical(root)]);
        self.visit(root, [&rd, &rd], &mut seen, &mut out, 0);
        out
    }
    fn visit(
        &self,
        file: &Path,
        dirs: [&Path; 2],
        seen: &mut HashSet<PathBuf, FxBuild>,
        out: &mut Vec<(PathBuf, PathBuf)>,
        depth: usize,
    ) {
        use IncludeKind as I;
        let Some(idx) = self.files.get(file).filter(|_| depth < 64) else {
            return;
        };
        for inc in &idx.includes {
            if !matches!(inc.kind, I::Input | I::Include | I::Subfile | I::Import) {
                continue;
            }
            let ns = candidate_names(inc);
            let cs: Vec<_> = dirs
                .into_iter()
                .flat_map(|d| ns.iter().map(move |n| normalize_lexical(&d.join(n))))
                .collect();
            let path = cs
                .iter()
                .find(|p| self.files.contains_key(*p))
                .or(cs.first())
                .cloned()
                .unwrap_or_default();
            if !seen.insert(path.clone()) {
                continue;
            }
            let child = if matches!(inc.kind, I::Subfile | I::Import) {
                path.parent().map(Path::to_path_buf).unwrap_or_default()
            } else {
                dirs[0].to_path_buf()
            };
            out.push((path.clone(), child.clone()));
            self.visit(&path, [&child, dirs[1]], seen, out, depth + 1);
        }
    }
    pub fn includers_of(&self, file: &Path) -> Vec<PathBuf> {
        let f = normalize_lexical(file);
        self.files
            .iter()
            .filter(|(p, idx)| {
                let dir = p.parent().unwrap_or(Path::new(""));
                normalize_lexical(p) != f
                    && idx.includes.iter().any(|inc| {
                        candidate_names(inc).iter().any(|n| {
                            dir.ancestors()
                                .take(6)
                                .any(|d| normalize_lexical(&d.join(n)) == f)
                        })
                    })
            })
            .map(|(p, _)| p.clone())
            .collect()
    }
}

fn dedup_sorted(it: impl Iterator<Item = String>) -> Vec<String> {
    let mut v: Vec<_> = it.collect();
    v.sort();
    v.dedup();
    v
}
fn candidate_names(inc: &Include) -> Vec<String> {
    use IncludeKind as I;
    let t = inc.target.as_str();
    let ext = Path::new(t)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match (inc.kind, ext.as_deref()) {
        (I::Bibliography | I::BibResource, Some("bib")) => vec![t.into()],
        (I::Bibliography, _) => vec![format!("{t}.bib"), t.into()],
        (I::BibResource, _) => vec![t.into(), format!("{t}.bib")],
        (I::Package, _) => vec![format!("{t}.sty")],
        (I::Graphics, Some(_)) => vec![t.into()],
        (I::Graphics, None) => ["pdf", "png", "jpg", "jpeg", "eps"]
            .map(|e| format!("{t}.{e}"))
            .into(),
        (_, Some("tex")) => vec![t.into()],
        (_, None) | (I::Include, _) => vec![format!("{t}.tex")],
        (_, Some(_)) => vec![t.into(), format!("{t}.tex")],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn normalize_and_candidates() {
        for (a, b) in [
            ("/a/./b/../c", "/a/c"),
            ("/../a", "/a"),
            ("../../a/..", "../.."),
            ("a/b/../../..", ".."),
        ] {
            assert_eq!(normalize_lexical(Path::new(a)), PathBuf::from(b));
        }
        use IncludeKind as I;
        for (kind, t, exp) in [
            (I::Input, "a", &["a.tex"][..]),
            (I::Input, "a.TEX", &["a.TEX"]),
            (I::Input, "a.tikz", &["a.tikz", "a.tikz.tex"]),
            (I::Include, "ch.1", &["ch.1.tex"]),
            (I::Bibliography, "refs", &["refs.bib", "refs"]),
            (I::BibResource, "refs", &["refs", "refs.bib"]),
            (I::Package, "defs", &["defs.sty"]),
            (I::Graphics, "f.png", &["f.png"]),
        ] {
            assert_eq!(
                candidate_names(&Include {
                    kind,
                    target: t.into(),
                    line: 0
                }),
                exp
            );
        }
    }
}
