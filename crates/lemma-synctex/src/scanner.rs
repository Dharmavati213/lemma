use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::ffi::CStr;
use std::fmt;
use std::os::raw::c_int;
use std::path::{Component, Path, PathBuf};
use std::ptr::{self, NonNull};
use std::sync::{Mutex, PoisonError};

use lemma_core::path::normalize_lexical as norm;

use crate::inputs::{Input, c_path, common_suffix_len};
use crate::{SyncBox, SyncTarget, ffi};

static LIBRARY: Mutex<()> = Mutex::new(());
const MAX_OUTDIR_DEPTH: usize = 3;

fn with_lib<R>(f: impl FnOnce() -> R) -> R {
    let _g = LIBRARY.lock().unwrap_or_else(PoisonError::into_inner);
    f()
}

/// Parsed SyncTeX scanner for forward (source -> PDF) and inverse (PDF -> source) search.
pub struct Scanner {
    raw: NonNull<ffi::synctex_scanner_s>,
    pdf_dir: PathBuf,
    inputs: Vec<Input>,
    locations: Vec<OnceCell<Option<PathBuf>>>,
    tex_cwd: Option<PathBuf>,
    matches: HashMap<PathBuf, Box<[usize]>>,
}

// SAFETY: `raw` is exclusively owned, used only via `&mut self`/`Drop`, and serialized by `LIBRARY`.
unsafe impl Send for Scanner {}

impl Scanner {
    /// Opens `<stem>.synctex.gz` or `<stem>.synctex` next to `pdf`; returns `None` on failure.
    pub fn open(pdf: &Path) -> Option<Self> {
        let pdf = std::path::absolute(pdf).ok()?;
        let c_pdf = c_path(&pdf)?;
        // SAFETY: `c_pdf` is NUL-terminated; null build dir is allowed.
        let raw = NonNull::new(with_lib(|| unsafe {
            ffi::synctex_scanner_new_with_output_file(c_pdf.as_ptr(), ptr::null(), 1)
        }))?;
        let canon = lemma_core::canonicalize(&pdf).unwrap_or_else(|_| norm(&pdf));
        let pdf_dir = canon.parent().map(Path::to_path_buf).unwrap_or_default();
        let mut s = Self {
            raw,
            pdf_dir,
            inputs: Vec::new(),
            locations: Vec::new(),
            tex_cwd: None,
            matches: HashMap::new(),
        };
        // SAFETY: `raw` is a live parsed scanner; `Scanner` drops it on unwind.
        s.inputs = with_lib(|| unsafe { read_inputs(raw.as_ptr()) });
        s.locations = (0..s.inputs.len()).map(|_| OnceCell::new()).collect();
        s.tex_cwd = tex_cwd(&s.inputs, &s.pdf_dir);
        Some(s)
    }

    /// Forward search: deduplicated PDF boxes in bp for 1-based `line` of `file`.
    pub fn forward(&mut self, file: &Path, line: u32) -> Vec<SyncBox> {
        let Some(line) = c_int::try_from(line).ok().filter(|&l| l > 0) else {
            return Vec::new();
        };
        if !self.matches.contains_key(file) {
            let m = self.match_inputs(file);
            self.matches.insert(file.to_path_buf(), m);
        }
        let (matched, raw, mut boxes, mut seen) = (
            &self.matches[file],
            self.raw.as_ptr(),
            Vec::new(),
            HashSet::new(),
        );
        with_lib(|| {
            for &i in matched.iter() {
                // SAFETY: `raw` is live; `name` belongs to this scanner.
                unsafe {
                    if ffi::synctex_display_query(raw, self.inputs[i].name.as_ptr(), line, 0, 0)
                        <= 0
                    {
                        continue;
                    }
                    while let Some(node) = NonNull::new(ffi::synctex_scanner_next_result(raw)) {
                        let n = node.as_ptr();
                        let Some(page) = u32::try_from(ffi::synctex_node_page(n))
                            .ok()
                            .filter(|&p| p > 0)
                        else {
                            continue;
                        };
                        let (v, h) = (
                            ffi::synctex_node_box_visible_v(n),
                            ffi::synctex_node_box_visible_height(n),
                        );
                        let b = SyncBox {
                            page,
                            h: ffi::synctex_node_box_visible_h(n),
                            v_top: v - h,
                            width: ffi::synctex_node_box_visible_width(n).abs(),
                            height: h + ffi::synctex_node_box_visible_depth(n),
                        };
                        if seen
                            .insert((b.page, [b.h, b.v_top, b.width, b.height].map(f32::to_bits)))
                        {
                            boxes.push(b);
                        }
                    }
                }
            }
        });
        boxes
    }

    /// Inverse search at `(x_bp, y_bp)` on 1-based `page`, skipping generated/system files.
    pub fn inverse(&mut self, page: u32, x_bp: f32, y_bp: f32) -> Option<SyncTarget> {
        let page = c_int::try_from(page).ok().filter(|&p| p > 0)?;
        if !(x_bp.is_finite() && y_bp.is_finite()) {
            return None;
        }
        let raw = self.raw.as_ptr();
        // SAFETY: `raw` is live; result nodes are consumed before the next query.
        let candidates: Vec<(i32, u32)> = with_lib(|| unsafe {
            if ffi::synctex_edit_query(raw, page, x_bp, y_bp) <= 0 {
                return Vec::new();
            }
            let mut out = Vec::new();
            while let Some(node) = NonNull::new(ffi::synctex_scanner_next_result(raw)) {
                let line = ffi::synctex_node_line(node.as_ptr());
                if line > 0 {
                    out.push((ffi::synctex_node_tag(node.as_ptr()), line.unsigned_abs()));
                }
            }
            out
        });
        for (tag, line) in candidates {
            let Ok(i) = self.inputs.binary_search_by_key(&tag, |i| i.tag) else {
                continue;
            };
            let file = self.location_of(i).cloned().unwrap_or_else(|| {
                match (&self.tex_cwd, &self.inputs[i].rel) {
                    (Some(cwd), Some(rel)) => norm(&cwd.join(rel)),
                    _ if self.inputs[i].path.is_absolute() => self.inputs[i].path.clone(),
                    _ => norm(&self.pdf_dir.join(&self.inputs[i].path)),
                }
            });
            if !is_generated_or_system(&file) {
                return Some(SyncTarget { file, line });
            }
        }
        None
    }

    /// Tries [`Scanner::inverse`] on each `(1-based page, x_bp, y_bp)` candidate in order.
    pub fn inverse_first_of(&mut self, points: &[(u32, f32, f32)]) -> Option<SyncTarget> {
        points.iter().find_map(|&(p, x, y)| self.inverse(p, x, y))
    }

    /// Matches `file` against inputs, pre-filtering by `file_name()` before `canonicalize()`.
    fn match_inputs(&self, file: &Path) -> Box<[usize]> {
        let Ok(want) = std::path::absolute(file).map(|p| norm(&p)) else {
            return Box::default();
        };
        let Some(fname) = want.file_name() else {
            return Box::default();
        };
        if let Ok(canon) = lemma_core::canonicalize(file) {
            for same in [true, false] {
                let exact: Vec<usize> = (0..self.inputs.len())
                    .filter(|&i| (self.inputs[i].path.file_name() == Some(fname)) == same)
                    .filter(|&i| self.location_of(i) == Some(&canon))
                    .collect();
                if !exact.is_empty() {
                    return self.distinct_names(exact);
                }
            }
        }
        let stale: Vec<(usize, usize)> = (0..self.inputs.len())
            .filter(|&i| {
                self.inputs[i].path.file_name() == Some(fname) && self.location_of(i).is_none()
            })
            .map(|i| (i, common_suffix_len(&self.inputs[i].path, &want)))
            .collect();
        let Some(max_l) = stale.iter().map(|&(_, l)| l).max() else {
            return Box::default();
        };
        let best: Vec<usize> = stale
            .into_iter()
            .filter_map(|(i, l)| (l == max_l).then_some(i))
            .collect();
        if best
            .iter()
            .any(|&i| self.inputs[i].path != self.inputs[best[0]].path)
        {
            return Box::default();
        }
        self.distinct_names(best)
    }

    fn distinct_names(&self, mut matched: Vec<usize>) -> Box<[usize]> {
        let mut seen = HashSet::new();
        matched.retain(|&i| seen.insert(self.inputs[i].name.as_c_str()));
        matched.into()
    }

    fn location_of(&self, i: usize) -> Option<&PathBuf> {
        self.locations[i]
            .get_or_init(|| {
                let inp = &self.inputs[i];
                if let (Some(cwd), Some(rel)) = (&self.tex_cwd, &inp.rel)
                    && let Ok(p) = lemma_core::canonicalize(cwd.join(rel))
                {
                    return Some(p);
                }
                inp.path
                    .is_absolute()
                    .then(|| lemma_core::canonicalize(&inp.path).ok())
                    .flatten()
            })
            .as_ref()
    }
}

impl Drop for Scanner {
    fn drop(&mut self) {
        // SAFETY: `raw` is freed once here.
        with_lib(|| unsafe { ffi::synctex_scanner_free(self.raw.as_ptr()) });
    }
}

impl fmt::Debug for Scanner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Scanner")
            .field("pdf_dir", &self.pdf_dir)
            .field("tex_cwd", &self.tex_cwd)
            .field("inputs", &self.inputs.len())
            .finish_non_exhaustive()
    }
}

unsafe fn read_inputs(raw: ffi::synctex_scanner_p) -> Vec<Input> {
    let mut inputs = Vec::new();
    // SAFETY: caller holds `LIBRARY` and `raw` is a live parsed scanner.
    let mut node = unsafe { ffi::synctex_scanner_input(raw) };
    while !node.is_null() {
        let tag = unsafe { ffi::synctex_node_tag(node) };
        let name = unsafe { ffi::synctex_scanner_get_name(raw, tag) };
        if !name.is_null() {
            let cstr = unsafe { CStr::from_ptr(name) };
            if !cstr.is_empty() {
                inputs.push(Input::new(tag, cstr.to_owned()));
            }
        }
        node = unsafe { ffi::synctex_node_sibling(node) };
    }
    inputs.sort_by_key(|i| i.tag);
    inputs
}

fn tex_cwd(inputs: &[Input], pdf_dir: &Path) -> Option<PathBuf> {
    let root = inputs.first()?;
    if let Some(cwd) = &root.cwd
        && (pdf_dir.starts_with(cwd)
            || lemma_core::canonicalize(cwd).is_ok_and(|c| pdf_dir.starts_with(&c)))
    {
        return Some(cwd.clone());
    }
    let rel = root.rel.as_ref()?;
    let rec = root.cwd.as_ref().filter(|cwd| cwd.join(rel).is_file());
    let is_copy = |dir: &Path, cwd: &Path| {
        !cwd.starts_with(dir)
            && inputs
                .iter()
                .filter(|i| i.cwd.as_deref() == Some(cwd))
                .filter_map(|i| i.rel.as_deref())
                .filter(|r| r.extension().is_some_and(|e| e == "tex") && cwd.join(r).is_file())
                .all(|r| dir.join(r).is_file())
    };
    pdf_dir
        .ancestors()
        .take(MAX_OUTDIR_DEPTH + 1)
        .find(|d| d.join(rel).is_file() && rec.is_none_or(|cwd| is_copy(d, cwd)))
        .or(rec.map(PathBuf::as_path))
        .map(Path::to_path_buf)
}

fn is_generated_or_system(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()).is_some_and(lemma_core::path::is_tex_artifact_name)
        || path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
            ["pdf", "gz", "xml"].iter().any(|g| e.eq_ignore_ascii_case(g))
        })
        || path.components().any(|c| matches!(c, Component::Normal(s) if s.to_str().is_some_and(|s| {
            s.eq_ignore_ascii_case("texmf") || s.eq_ignore_ascii_case("texlive") || s.eq_ignore_ascii_case("miktex")
                || (s.len() >= 6 && s.is_char_boundary(6) && s[..6].eq_ignore_ascii_case("texmf-"))
        })))
}
