//! Per-window project document workspace, project walking, turn snapshots, and root detection.

use crate::document::{self, DocRef, Document};
use crate::saver::{self, DiskState, SaveError};
use gio::prelude::*;
use gtk::prelude::*;
use lemma_core::ProjectRoot;
use lemma_syntax::{ProjectIndex, ScanConfig};
use sourceview5::prelude::*;
use std::cell::{Cell, Ref, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

pub const DEFAULT_SNAPSHOT_CAP: usize = 4 << 20;
const SNAPSHOT_MAX_FILES: usize = 20_000;
const SNAPSHOT_MAX_DIRS: usize = 2_000;
const MAX_ROOT_DEPTH: usize = 6;
const MAGIC_PREFIX_BYTES: u64 = 4096;

pub const SOURCE_EXTENSIONS: &[&str] = &[
    "tex", "ltx", "latex", "sty", "cls", "bib", "bbx", "cbx", "dtx", "ins", "def", "cfg", "clo",
    "bst", "txt", "md",
];

#[derive(Clone, Debug, Default)]
pub struct TurnSnapshot {
    pub files: HashMap<PathBuf, String>,
    pub existed: HashSet<PathBuf>,
    pub complete: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectWalk {
    pub files: Vec<PathBuf>,
    pub dirs: Vec<PathBuf>,
    pub truncated: bool,
}

pub fn is_source_file(path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str());
    ext.is_some_and(|e| SOURCE_EXTENSIONS.iter().any(|s| s.eq_ignore_ascii_case(e)))
}

pub fn walk_project(
    root: &Path,
    skip: &[PathBuf],
    max_files: usize,
    max_dirs: usize,
) -> ProjectWalk {
    walk(root, skip, Some(max_files), max_dirs)
}

pub fn walk_project_dirs(root: &Path, skip: &[PathBuf], max_dirs: usize) -> ProjectWalk {
    walk(root, skip, None, max_dirs)
}

fn walk(root: &Path, skip: &[PathBuf], max_files: Option<usize>, max_dirs: usize) -> ProjectWalk {
    let mut out = ProjectWalk::default();
    let mut q = VecDeque::from([root.to_path_buf()]);
    while let Some(dir) = q.pop_front() {
        if out.dirs.len() >= max_dirs {
            out.truncated = true;
            break;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        out.dirs.push(dir);
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() && !skip.contains(&path) {
                q.push_back(path);
            } else if kind.is_file()
                && let Some(cap) = max_files
            {
                if out.files.len() >= cap {
                    out.truncated = true;
                    return out;
                }
                out.files.push(path);
            }
        }
    }
    out.truncated |= !q.is_empty();
    out
}

fn take_snapshot(
    root: &Path,
    in_ws: &HashSet<PathBuf>,
    cap: usize,
    skip: &[PathBuf],
) -> TurnSnapshot {
    let w = walk_project(root, skip, SNAPSHOT_MAX_FILES, SNAPSHOT_MAX_DIRS);
    let mut srcs: Vec<_> = w
        .files
        .into_iter()
        .filter(|p| is_source_file(p))
        .map(|p| {
            (
                normalize(&p),
                std::fs::metadata(&p).map_or(u64::MAX, |m| m.len()),
            )
        })
        .collect();
    let existed: HashSet<_> = srcs.iter().map(|(p, _)| p.clone()).collect();
    let rank = |p: &Path| match p.extension().and_then(|e| e.to_str()) {
        Some("tex" | "ltx" | "latex") => 0,
        Some("bib" | "sty" | "cls") => 1,
        _ => 2,
    };
    srcs.sort_by(|(a, sa), (b, sb)| (rank(a), sa, a).cmp(&(rank(b), sb, b)));
    let (mut files, mut used) = (HashMap::new(), 0usize);
    for (p, sz) in srcs {
        let Ok(sz) = usize::try_from(sz) else {
            continue;
        };
        if in_ws.contains(&p) || used.saturating_add(sz) > cap {
            continue;
        }
        if let Ok(b) = std::fs::read(&p)
            && let Ok(dec) = saver::decode(&b, None)
        {
            used += b.len();
            files.insert(p, dec.text);
        }
    }
    TurnSnapshot {
        files,
        existed,
        complete: !w.truncated,
    }
}

pub struct Workspace {
    root: RefCell<ProjectRoot>,
    docs: RefCell<HashMap<PathBuf, DocRef>>,
    pub index: RefCell<ProjectIndex>,
    scan_config: RefCell<Arc<ScanConfig>>,
}

impl Workspace {
    pub fn new(root: ProjectRoot) -> Rc<Self> {
        Rc::new(Self {
            root: RefCell::new(root),
            docs: RefCell::new(HashMap::new()),
            index: RefCell::new(ProjectIndex::default()),
            scan_config: RefCell::new(Arc::new(ScanConfig::default())),
        })
    }

    pub fn scan_config(&self) -> Arc<ScanConfig> {
        self.scan_config.borrow().clone()
    }
    pub fn root(&self) -> Ref<'_, ProjectRoot> {
        self.root.borrow()
    }
    pub fn set_root(&self, root: ProjectRoot) {
        self.root.replace(root);
    }
    pub fn documents(&self) -> Vec<DocRef> {
        self.docs.borrow().values().cloned().collect()
    }
    pub fn is_empty(&self) -> bool {
        self.docs.borrow().is_empty()
    }
    pub fn dirty_documents(&self) -> Vec<DocRef> {
        self.docs
            .borrow()
            .values()
            .filter(|d| d.is_dirty())
            .cloned()
            .collect()
    }

    pub fn set_scan_config(&self, config: Arc<ScanConfig>) {
        self.scan_config.replace(config.clone());
        for doc in self.documents() {
            doc.set_scan_config(config.clone());
        }
    }

    pub fn get(&self, path: &Path) -> Option<DocRef> {
        let docs = self.docs.borrow();
        docs.get(path)
            .or_else(|| docs.get(&normalize(path)))
            .cloned()
    }

    /// Opens `path` into a buffer, fast-pathing valid UTF-8 files without NUL bytes via
    /// `buffer.set_text` and reusing the slice for `LineIndex` + `LineStates`.
    pub fn open(
        self: &Rc<Self>,
        path: &Path,
    ) -> impl Future<Output = Result<DocRef, String>> + use<> {
        let (path, this) = (normalize(path), self.clone());
        async move {
            if let Some(d) = this.get(&path)
                && !d.is_open()
            {
                this.drop_if_stale(&d).await;
            }
            if let Some(d) = this.get(&path) {
                this.ensure_open(&d)?;
                return Ok(d);
            }
            let err = |e: &str| format!("cannot open {}: {e}", path.display());
            let read = match load_file(&path).await {
                Ok(r) => Some(r),
                Err(e) if e.matches(gio::IOErrorEnum::NotFound) => {
                    tracing::info!("{} does not exist yet; opening it empty", path.display());
                    None
                }
                Err(e) => return Err(err(e.message())),
            };
            let buf = document::new_buffer(&path);
            let (charset, disk, fast_bytes) = match read {
                Some((bytes, etag)) => {
                    let disk = DiskState::of(&bytes, etag);
                    if let Ok(t) = std::str::from_utf8(&bytes)
                        && !t.contains('\0')
                    {
                        buf.begin_irreversible_action();
                        buf.set_text(t);
                        buf.end_irreversible_action();
                        buf.set_modified(false);
                        (None, disk, Some(bytes))
                    } else {
                        let f = sourceview5::File::new();
                        f.set_location(Some(&gio::File::for_path(&path)));
                        let gb = glib::Bytes::from_owned(bytes);
                        load(&buf, &f, &gb).await.map_err(|e| err(&e))?;
                        let cs = f.encoding().charset().to_string();
                        (
                            (!cs.eq_ignore_ascii_case("UTF-8")).then_some(cs),
                            disk,
                            None,
                        )
                    }
                }
                None => (None, DiskState::Absent, None),
            };
            if let Some(d) = this.get(&path) {
                this.ensure_open(&d)?;
                return Ok(d);
            }
            buf.place_cursor(&buf.start_iter());
            let init = match (&disk, &fast_bytes) {
                (DiskState::Absent, _) => Some(""),
                (_, Some(b)) => std::str::from_utf8(b).ok(),
                _ => None,
            };
            let scan = this.scan_config();
            let doc = Document::new_open_with_scan_text(path.clone(), buf, scan, init);
            doc.saver.set_loaded(charset, disk);
            this.docs.borrow_mut().insert(path, doc.clone());
            Ok(doc)
        }
    }

    async fn drop_if_stale(&self, doc: &DocRef) {
        let disk = match load_file(doc.path()).await {
            Ok((b, _)) => Some(b),
            Err(e) if e.matches(gio::IOErrorEnum::NotFound) => None,
            Err(_) => return,
        };
        let still_here = self.get(doc.path()).is_some_and(|d| Rc::ptr_eq(&d, doc));
        let pending = doc.review.borrow().as_ref().is_some_and(|r| !r.is_clean());
        if doc.is_open() || !still_here || doc.is_dirty() || pending {
            return;
        }
        let fresh = disk.as_ref().is_some_and(|b| {
            let cs = doc.charset();
            saver::decode(b, cs.as_deref()).is_ok_and(|d| doc.with_text(|t| t == d.text))
        });
        if !fresh {
            tracing::info!(
                "{} changed on disk; dropping stale closed doc",
                doc.path().display()
            );
            crate::review_ui::drop_review(doc);
            self.docs.borrow_mut().remove(doc.path());
        }
    }

    fn ensure_open(&self, doc: &DocRef) -> Result<(), String> {
        if !doc.is_open() {
            doc.open_in_buffer(&document::new_buffer(doc.path()));
        }
        if doc.is_open() {
            Ok(())
        } else {
            Err(format!(
                "cannot open {}: it contains NUL characters",
                doc.path().display()
            ))
        }
    }

    pub fn get_or_load(
        self: &Rc<Self>,
        path: &Path,
    ) -> impl Future<Output = Result<DocRef, String>> + use<> {
        let (path, this) = (normalize(path), self.clone());
        async move {
            if let Some(d) = this.get(&path) {
                return Ok(d);
            }
            let err = |e: &str| format!("cannot read {}: {e}", path.display());
            let (b, etag) = load_file(&path).await.map_err(|e| err(e.message()))?;
            let dec = saver::decode(&b, None).map_err(|e| err(&e))?;
            if let Some(d) = this.get(&path) {
                return Ok(d);
            }
            let doc = Document::new_closed(path.clone(), dec.text);
            doc.set_scan_config(this.scan_config());
            doc.saver.set_loaded(dec.charset, DiskState::of(&b, etag));
            this.docs.borrow_mut().insert(path, doc.clone());
            Ok(doc)
        }
    }

    pub fn create_closed(&self, path: &Path) -> DocRef {
        self.insert_closed_with(path, String::new(), Some(DiskState::Absent))
    }

    pub fn release(&self, doc: &DocRef) {
        if doc.review.borrow().is_some() {
            doc.close_buffer();
        } else {
            self.docs.borrow_mut().remove(doc.path());
        }
    }

    pub fn save_all_dirty(
        &self,
    ) -> impl Future<Output = Result<(), Vec<(PathBuf, SaveError)>>> + use<> {
        let dirty = self.dirty_documents();
        let saves: Vec<_> = dirty
            .into_iter()
            .map(|d| (d.path().to_path_buf(), d.save()))
            .collect();
        async move {
            let mut fails = Vec::new();
            for (p, s) in saves {
                if let Err(e) = s.await {
                    fails.push((p, e));
                }
            }
            if fails.is_empty() { Ok(()) } else { Err(fails) }
        }
    }

    pub fn turn_snapshot_with(
        &self,
        cap_bytes: usize,
        skip: Vec<PathBuf>,
    ) -> impl Future<Output = TurnSnapshot> + use<> {
        let root = self.root().path().to_path_buf();
        let in_ws: HashSet<_> = self.docs.borrow().keys().cloned().collect();
        async move {
            gio::spawn_blocking(move || take_snapshot(&root, &in_ws, cap_bytes, &skip))
                .await
                .unwrap_or_default()
        }
    }

    pub(crate) fn insert_closed(&self, path: &Path, text: String) -> DocRef {
        self.insert_closed_with(path, text, None)
    }

    fn insert_closed_with(&self, path: &Path, text: String, disk: Option<DiskState>) -> DocRef {
        let path = normalize(path);
        if let Some(d) = self.get(&path) {
            return d;
        }
        let doc = Document::new_closed(path.clone(), text);
        doc.set_scan_config(self.scan_config());
        if let Some(disk) = disk {
            doc.saver.set_loaded(None, disk);
        }
        self.docs.borrow_mut().insert(path, doc.clone());
        doc
    }
}

async fn load(
    buf: &sourceview5::Buffer,
    file: &sourceview5::File,
    bytes: &glib::Bytes,
) -> Result<(), String> {
    let mut fb = None;
    loop {
        let stream = gio::MemoryInputStream::from_bytes(bytes);
        let loader = sourceview5::FileLoader::from_stream(buf, file, &stream);
        if let Some(enc) = &fb {
            set_candidate_encoding(&loader, enc);
        }
        match loader.load_future(glib::Priority::DEFAULT).0.await {
            Ok(()) => return Ok(()),
            Err(e)
                if fb.is_none() && e.matches(sourceview5::FileLoaderError::ConversionFallback) =>
            {
                fb = sourceview5::Encoding::from_charset(saver::FALLBACK_CHARSET);
                if fb.is_none() {
                    return Err(e.message().to_owned());
                }
            }
            Err(e) => return Err(e.message().to_owned()),
        }
    }
}

fn set_candidate_encoding(loader: &sourceview5::FileLoader, enc: &sourceview5::Encoding) {
    use glib::translate::ToGlibPtr;
    // SAFETY: borrowed pointer outlives call; loader copies list (`transfer none`).
    unsafe {
        let raw: *const sourceview5::ffi::GtkSourceEncoding = enc.to_glib_none().0;
        let list = glib::ffi::g_slist_prepend(std::ptr::null_mut(), raw as glib::ffi::gpointer);
        sourceview5::ffi::gtk_source_file_loader_set_candidate_encodings(
            loader.to_glib_none().0,
            list,
        );
        glib::ffi::g_slist_free(list);
    }
}

pub(crate) async fn load_file(
    path: &Path,
) -> Result<(glib::Slice<u8>, Option<glib::GString>), glib::Error> {
    let f = gio::File::for_path(path);
    let attr = gio::FILE_ATTRIBUTE_STANDARD_TYPE;
    let info = f
        .query_info_future(attr, gio::FileQueryInfoFlags::NONE, glib::Priority::DEFAULT)
        .await;
    if info.is_ok_and(|i| i.file_type() == gio::FileType::Special) {
        let msg = "it is not a regular file (a named pipe, a socket or a device)";
        return Err(glib::Error::new(gio::IOErrorEnum::NotRegularFile, msg));
    }
    f.load_contents_future().await
}

thread_local! {
    static NORMALIZED: Cell<u64> = const { Cell::new(0) };
}

pub fn normalizations() -> u64 {
    NORMALIZED.with(Cell::get)
}

pub async fn detect_project_root_async(path: PathBuf) -> Option<PathBuf> {
    gio::spawn_blocking(move || detect_project_root(&path))
        .await
        .ok()
        .flatten()
}

fn root_boundaries() -> &'static (Option<PathBuf>, PathBuf) {
    static B: OnceLock<(Option<PathBuf>, PathBuf)> = OnceLock::new();
    B.get_or_init(|| {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(|p| normalize(&PathBuf::from(p)));
        (home, normalize(&std::env::temp_dir()))
    })
}

fn find_anc(
    dir: &Path,
    max: usize,
    stop: &impl Fn(&Path) -> bool,
    ok: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    dir.ancestors()
        .skip(1)
        .take(max)
        .take_while(|a| !stop(a))
        .find(|a| ok(a))
        .map(Path::to_path_buf)
}

fn any_tex_root(dir: &Path, cap: u64, ok: impl Fn(&str) -> bool) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    rd.flatten().any(|e| {
        let p = e.path();
        p.extension().is_some_and(|x| x == "tex")
            && p.is_file()
            && crate::fsutil::read_regular_prefix(&p, cap)
                .is_some_and(|t| t.contains("\\documentclass") && ok(&t))
    })
}

pub fn detect_project_root(file: &Path) -> Option<PathBuf> {
    let dir = file.parent()?;
    dir.parent()?;
    if let Some(pre) = crate::fsutil::read_regular_prefix(file, MAGIC_PREFIX_BYTES)
        && let Some(mr) = lemma_syntax::parse_magic(&pre).root
    {
        let tgt = normalize(&dir.join(mr));
        if tgt.is_file()
            && let Some(p) = tgt.parent().filter(|p| p.parent().is_some())
        {
            return Some(p.to_path_buf());
        }
    }
    let (home, tmp) = root_boundaries();
    let stop = |c: &Path| {
        let tmp_name =
            |n: &std::ffi::OsStr| n.eq_ignore_ascii_case("tmp") || n.eq_ignore_ascii_case("temp");
        c.parent().is_none()
            || home.as_deref() == Some(c)
            || c == tmp
            || c.file_name().is_some_and(tmp_name)
    };
    let mkrc = |d: &Path| d.join("latexmkrc").is_file() || d.join(".latexmkrc").is_file();
    if mkrc(dir) {
        return Some(dir.to_path_buf());
    }
    if let Some(a) = find_anc(dir, MAX_ROOT_DEPTH, &stop, mkrc) {
        return Some(a);
    }
    let has_git = dir.join(".git").exists();
    if !has_git
        && let Some(a) = find_anc(dir, 2, &stop, |p| {
            file.strip_prefix(p).is_ok_and(|rel| {
                let s = rel.to_string_lossy().replace('\\', "/");
                let no_ext = s.strip_suffix(".tex").unwrap_or(&s);
                any_tex_root(p, 128 * 1024, |t| t.contains(&s) || t.contains(no_ext))
            })
        })
    {
        return Some(a);
    }
    if has_git || any_tex_root(dir, 8192, |_| true) {
        return Some(dir.to_path_buf());
    }
    find_anc(dir, MAX_ROOT_DEPTH, &stop, |d| d.join(".git").exists())
        .or_else(|| Some(dir.to_path_buf()))
}

pub fn normalize(path: &Path) -> PathBuf {
    NORMALIZED.with(|n| n.set(n.get() + 1));
    if let Ok(p) = lemma_core::canonicalize(path) {
        return p;
    }
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    match (abs.parent(), abs.file_name()) {
        (Some(p), Some(n)) => {
            lemma_core::canonicalize(p).map_or_else(|_| abs.clone(), |c| c.join(n))
        }
        _ => abs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir = crate::fsutil::private_temp_dir(&format!("lemma-ws-{name}-")).unwrap();
        for (f, t) in files {
            let p = dir.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, t).unwrap();
        }
        lemma_core::canonicalize(&dir).unwrap()
    }

    #[test]
    fn workspace_helpers() {
        let tmp = std::env::temp_dir();
        let can = lemma_core::canonicalize(&tmp).unwrap();
        assert_eq!(normalize(&tmp.join(".")), can);
        assert_eq!(normalize(&tmp.join("no-such.tex")), can.join("no-such.tex"));
        assert!(normalize(Path::new("rel.tex")).is_absolute());

        let fs = &[
            ("b.tex", ""),
            ("a.tex", ""),
            ("sub/deep/x.tex", ""),
            ("sub/y.bib", ""),
            ("out/m.pdf", ""),
            (".git/HEAD", ""),
            (".h.tex", ""),
        ];
        let dir = tree("walk", fs);
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc", dir.join("link")).unwrap();
        let skip = [dir.join("out")];
        let rel = |ps: &[PathBuf]| -> Vec<String> {
            ps.iter()
                .map(|p| {
                    p.strip_prefix(&dir)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/")
                })
                .collect()
        };
        let w = walk_project(&dir, &skip, 100, 100);
        assert_eq!(
            rel(&w.files),
            ["a.tex", "b.tex", "sub/y.bib", "sub/deep/x.tex"]
        );
        assert!(rel(&w.dirs) == ["", "sub", "sub/deep"] && !w.truncated);
        let c = walk_project(&dir, &skip, 2, 100);
        assert!(rel(&c.files) == ["a.tex", "b.tex"] && c.truncated);
        let d = walk_project_dirs(&dir, &skip, 2);
        assert!(d.files.is_empty() && d.truncated && rel(&d.dirs) == ["", "sub"]);
        let _ = std::fs::remove_dir_all(&dir);

        let big = "x".repeat(100);
        let sfs = &[
            ("main.tex", "m\n"),
            ("ch.tex", "c\n"),
            ("refs.bib", "@b{x}\n"),
            ("big.tex", big.as_str()),
            ("notes.md", "n\n"),
            ("m.pdf", "%P"),
            ("latin.tex", ""),
        ];
        let dir = tree("snap", sfs);
        std::fs::write(dir.join("latin.tex"), b"caf\xe9\n").unwrap();
        let snap = take_snapshot(&dir, &HashSet::from([dir.join("main.tex")]), 40, &[]);
        let mut ks: Vec<_> = snap
            .files
            .keys()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        ks.sort();
        assert_eq!(ks, ["ch.tex", "latin.tex", "notes.md", "refs.bib"]);
        assert_eq!(snap.files[&dir.join("latin.tex")], "café\n");
        assert!(
            snap.existed.contains(&dir.join("main.tex"))
                && snap.existed.contains(&dir.join("big.tex"))
        );
        assert!(!snap.existed.contains(&dir.join("m.pdf")) && snap.complete);
        assert!(is_source_file(Path::new("a/b.TEX")) && !is_source_file(Path::new("a/b.aux")));
        let _ = std::fs::remove_dir_all(&dir);

        let doc = "\\documentclass{book}\n";
        type RootCase<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a str, &'a str);
        let cases: &[RootCase<'_>] = &[
            (
                "git",
                &[(".git/HEAD", "ref\n"), ("ch/i.tex", "\\section{I}\n")],
                "ch/i.tex",
                "",
            ),
            (
                "mag",
                &[("m.tex", doc), ("s/c.tex", "% !TEX root = ../m.tex\n")],
                "s/c.tex",
                "",
            ),
            (
                "inc",
                &[
                    ("m.tex", "\\documentclass{book}\n\\input{ch/i}\n"),
                    ("ch/i.tex", ""),
                ],
                "ch/i.tex",
                "",
            ),
            ("solo", &[("n.tex", "hi\n")], "n.tex", ""),
            (
                "nest",
                &[
                    (".git/HEAD", "r\n"),
                    ("c/m.tex", "\\documentclass{book}\n\\input{ch/y}\n"),
                    ("c/ch/y.tex", ""),
                ],
                "c/ch/y.tex",
                "c",
            ),
        ];
        for (n, f, t, w) in cases {
            let d = tree(n, f);
            let exp = if w.is_empty() { d.clone() } else { d.join(w) };
            assert_eq!(
                detect_project_root(&d.join(t)).as_deref(),
                Some(exp.as_path()),
                "{n}"
            );
            let _ = std::fs::remove_dir_all(&d);
        }
        let n = tree("np", &[(".git/HEAD", "r\n"), ("p/a/m.tex", doc)]);
        let paper = n.join("p/a/m.tex");
        assert_eq!(
            detect_project_root(&paper).as_deref(),
            Some(n.join("p/a").as_path())
        );
        std::fs::write(n.join("latexmkrc"), "$pdf_mode = 1;\n").unwrap();
        assert_eq!(detect_project_root(&paper).as_deref(), Some(n.as_path()));
        std::fs::remove_file(n.join("latexmkrc")).unwrap();
        std::fs::write(n.join("m.tex"), "\\documentclass{book}\n\\subfile{p/a/m}\n").unwrap();
        assert_eq!(detect_project_root(&paper).as_deref(), Some(n.as_path()));
        let _ = std::fs::remove_dir_all(&n);
    }
}
