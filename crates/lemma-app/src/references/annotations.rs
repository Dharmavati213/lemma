//! Non-destructive per-PDF highlights, bookmarks, and notes (sidecar JSON in `pdf_notes_dir`).

use crate::fsutil::unix_now;
use crate::workspace::normalize;
use lemma_core::fnv1a64;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

const MAX_BYTES: u64 = 16 << 20;
type Rect = (f64, f64, f64, f64);

macro_rules! structs {
    ($($(#[$m:meta])* $vis:vis struct $n:ident { $($fv:vis $f:ident: $t:ty),* $(,)? })*) => {
        $($(#[$m])* $vis struct $n { $($fv $f: $t),* })*
    };
}
macro_rules! body {
    ($($t:tt)*) => {{ $($t)* }};
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HighlightColor {
    #[default]
    Yellow,
    Green,
    Blue,
    Pink,
}

impl HighlightColor {
    pub const ALL: [HighlightColor; 4] = [Self::Yellow, Self::Green, Self::Blue, Self::Pink];
    pub fn rgba(self, dark: bool) -> (f32, f32, f32, f32) {
        const P: [[(f32, f32, f32, f32); 4]; 2] = [
            [
                (0.98, 0.85, 0.25, 0.36),
                (0.36, 0.82, 0.45, 0.30),
                (0.35, 0.65, 0.98, 0.30),
                (0.96, 0.48, 0.68, 0.32),
            ],
            [
                (0.95, 0.78, 0.20, 0.28),
                (0.30, 0.78, 0.45, 0.26),
                (0.35, 0.64, 0.98, 0.28),
                (0.94, 0.44, 0.66, 0.28),
            ],
        ];
        P[usize::from(dark)][self as usize]
    }
    pub fn label(self) -> &'static str {
        ["Yellow", "Green", "Blue", "Pink"][self as usize]
    }
}

structs! {
    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    #[serde(default)]
    pub struct PdfHighlight { pub id: u64, pub page: u32, pub rects: Vec<Rect>, pub text: String, pub color: HighlightColor, pub note: String, pub created_unix: u64 }
    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    #[serde(default)]
    pub struct PdfBookmark { pub page: u32, pub y_bp: f64, pub label: String }
    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    #[serde(default)]
    pub struct PdfAnnotations { pub path: String, pub highlights: Vec<PdfHighlight>, pub bookmarks: Vec<PdfBookmark>, pub notes: String }
}

impl PdfAnnotations {
    pub fn sidecar_path(notes_dir: &Path, pdf: &Path) -> PathBuf {
        notes_dir.join(format!(
            "{:016x}.json",
            fnv1a64(&[normalize(pdf).as_os_str().as_encoded_bytes()])
        ))
    }
    pub fn load(notes_dir: &Path, pdf: &Path) -> Self {
        super::load_json(
            &Self::sidecar_path(notes_dir, pdf),
            MAX_BYTES,
            "PDF annotations",
        )
    }
    pub fn save(&self, notes_dir: &Path, pdf: &Path) -> io::Result<()> {
        body! {
            let sc = Self::sidecar_path(notes_dir, pdf);
            if self.is_empty() {
                return match std::fs::remove_file(&sc) { Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e), _ => Ok(()) };
            }
            let mut out = self.clone();
            if out.path.is_empty() { out.path = normalize(pdf).to_string_lossy().into(); }
            super::save_json(&sc, &out)
        }
    }
    pub fn add_highlight(
        &mut self,
        page: u32,
        rects: Vec<Rect>,
        text: String,
        color: HighlightColor,
        note: String,
    ) -> u64 {
        body! {
            let id = self.highlights.iter().map(|h| h.id).max().unwrap_or(0) + 1;
            self.highlights.push(PdfHighlight { id, page, rects, text, color, note, created_unix: unix_now() });
            id
        }
    }
    pub fn update_highlight(&mut self, id: u64, color: HighlightColor, note: String) -> bool {
        body! {
            let Some(h) = self.highlights.iter_mut().find(|h| h.id == id) else { return false };
            (h.color, h.note) = (color, note); true
        }
    }
    pub fn remove_highlight(&mut self, id: u64) -> bool {
        let n = self.highlights.len();
        self.highlights.retain(|h| h.id != id);
        self.highlights.len() != n
    }
    pub fn highlights_on_page(&self, page: u32) -> impl Iterator<Item = &PdfHighlight> {
        self.highlights.iter().filter(move |h| h.page == page)
    }
    pub fn hit_highlight(&self, page: u32, x: f64, y: f64) -> Option<&PdfHighlight> {
        body! {
            let ok = |&(rx, ry, rw, rh): &Rect| x >= rx.min(rx + rw) && x <= rx.max(rx + rw) && y >= ry.min(ry + rh) && y <= ry.max(ry + rh);
            self.highlights.iter().rev().find(|h| h.page == page && h.rects.iter().any(ok))
        }
    }
    pub fn add_bookmark(&mut self, page: u32, y_bp: f64, label: String) {
        self.bookmarks.push(PdfBookmark { page, y_bp, label });
        self.bookmarks
            .sort_by(|a, b| a.page.cmp(&b.page).then(a.y_bp.total_cmp(&b.y_bp)));
    }
    pub fn remove_bookmark(&mut self, idx: usize) -> bool {
        (idx < self.bookmarks.len())
            .then(|| self.bookmarks.remove(idx))
            .is_some()
    }
    pub fn is_empty(&self) -> bool {
        self.highlights.is_empty() && self.bookmarks.is_empty() && self.notes.trim().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annotations_roundtrip_and_hit_test() {
        body! {
            for c in HighlightColor::ALL { assert!(!c.label().is_empty() && c.rgba(false).3 > 0.0 && c.rgba(true).3 < 0.6); }
            let d = tempfile::tempdir().unwrap();
            let (nd, pdf) = (d.path().join("n"), d.path().join("p.pdf"));
            std::fs::write(&pdf, b"%PDF").unwrap();
            let sc = PdfAnnotations::sidecar_path(&nd, &pdf);
            assert_eq!(sc, PdfAnnotations::sidecar_path(&nd, &d.path().join("./p.pdf")));
            assert!(PdfAnnotations::load(&nd, &pdf).is_empty());
            let mut a = PdfAnnotations::default();
            let id1 = a.add_highlight(0, vec![(10., 20., 100., 12.)], "T".into(), HighlightColor::Yellow, "K".into());
            let id2 = a.add_highlight(0, vec![(50., 20., 40., 12.)], "C".into(), HighlightColor::Blue, "".into());
            assert_eq!((id1, id2, a.highlights_on_page(0).count()), (1, 2, 2));
            assert_eq!((a.hit_highlight(0, 20., 25.).map(|h| h.id), a.hit_highlight(0, 60., 25.).map(|h| h.id)), (Some(id1), Some(id2)));
            assert!(a.hit_highlight(0, 5., 25.).is_none() && a.update_highlight(id1, HighlightColor::Pink, "U".into()));
            a.add_bookmark(2, 120., "S3".into()); a.add_bookmark(0, 40., "I".into()); a.notes = "N".into();
            a.save(&nd, &pdf).unwrap();
            let mut l = PdfAnnotations::load(&nd, &pdf);
            assert_eq!((l.highlights.len(), l.bookmarks.len(), &*l.bookmarks[0].label), (2, 2, "I"));
            assert!(l.remove_highlight(id1) && l.remove_highlight(id2) && l.remove_bookmark(0) && l.remove_bookmark(0));
            l.notes = " ".into(); l.save(&nd, &pdf).unwrap();
            assert!(!sc.exists());
        }
    }
}
