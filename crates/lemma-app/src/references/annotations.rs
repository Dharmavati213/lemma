//! Non-destructive per-PDF highlights, bookmarks, and notes.
//!
//! Each PDF's annotations live in a JSON sidecar file inside the user's `pdf_notes_dir`, keyed by
//! the `fnv1a64` hash of the normalized PDF path (`<hash:016x>.json`). The PDF itself is never
//! modified. Empty annotation sets remove any existing sidecar so no empty files linger on disk.

use crate::fsutil::{read_regular_bounded, unix_now, write_atomic_private};
use crate::workspace::normalize;
use lemma_core::fnv1a64;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

/// Maximum sidecar size read from disk (16 MiB).
const MAX_SIDECAR_BYTES: u64 = 16 << 20;

/// Highlight colour choices shown on top of rendered PDF pages.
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
    /// Every colour, in palette order.
    pub const ALL: [HighlightColor; 4] = [Self::Yellow, Self::Green, Self::Blue, Self::Pink];

    /// Soft, translucent RGBA fill for light and dark (inverted) PDF pages.
    pub fn rgba(self, dark: bool) -> (f32, f32, f32, f32) {
        if dark {
            match self {
                Self::Yellow => (0.95, 0.78, 0.20, 0.28),
                Self::Green => (0.30, 0.78, 0.45, 0.26),
                Self::Blue => (0.35, 0.64, 0.98, 0.28),
                Self::Pink => (0.94, 0.44, 0.66, 0.28),
            }
        } else {
            match self {
                Self::Yellow => (0.98, 0.85, 0.25, 0.36),
                Self::Green => (0.36, 0.82, 0.45, 0.30),
                Self::Blue => (0.35, 0.65, 0.98, 0.30),
                Self::Pink => (0.96, 0.48, 0.68, 0.32),
            }
        }
    }

    /// Human-readable colour label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Yellow => "Yellow",
            Self::Green => "Green",
            Self::Blue => "Blue",
            Self::Pink => "Pink",
        }
    }
}

/// One highlighted text span on a PDF page.
///
/// Rectangles use PDF big points (`bp`), top-left origin: `(x, y, width, height)`, matching
/// `crate::pdf::pdf_view::PageRect`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PdfHighlight {
    pub id: u64,
    /// 0-based page index.
    pub page: u32,
    pub rects: Vec<(f64, f64, f64, f64)>,
    pub text: String,
    pub color: HighlightColor,
    pub note: String,
    pub created_unix: u64,
}

/// A named reading bookmark on a PDF page.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PdfBookmark {
    /// 0-based page index.
    pub page: u32,
    /// Vertical position on the page in bp from the top.
    pub y_bp: f64,
    pub label: String,
}

/// All non-destructive annotations attached to one PDF file.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PdfAnnotations {
    pub path: String,
    pub highlights: Vec<PdfHighlight>,
    pub bookmarks: Vec<PdfBookmark>,
    pub notes: String,
}

impl PdfAnnotations {
    /// Sidecar JSON path for `pdf_path` inside `notes_dir`: `<fnv1a64(normalized):016x>.json`.
    pub fn sidecar_path(notes_dir: &Path, pdf_path: &Path) -> PathBuf {
        let norm = normalize(pdf_path);
        let hash = fnv1a64(&[norm.as_os_str().as_encoded_bytes()]);
        notes_dir.join(format!("{hash:016x}.json"))
    }

    /// Loads annotations for `pdf_path`, returning an empty default if missing or corrupt.
    pub fn load(notes_dir: &Path, pdf_path: &Path) -> Self {
        let sidecar = Self::sidecar_path(notes_dir, pdf_path);
        let Some(text) = read_regular_bounded(&sidecar, MAX_SIDECAR_BYTES) else {
            return Self::default();
        };
        match serde_json::from_str::<Self>(&text) {
            Ok(annotations) => annotations,
            Err(e) => {
                tracing::warn!(
                    "ignoring corrupt PDF annotations {}: {e}",
                    sidecar.display()
                );
                Self::default()
            }
        }
    }

    /// Saves annotations atomically to the sidecar file, creating `notes_dir` if needed.
    ///
    /// When [`Self::is_empty`] is true, any existing sidecar file is removed instead of writing
    /// an empty file.
    pub fn save(&self, notes_dir: &Path, pdf_path: &Path) -> io::Result<()> {
        let sidecar = Self::sidecar_path(notes_dir, pdf_path);
        if self.is_empty() {
            match std::fs::remove_file(&sidecar) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        } else {
            let mut to_write = self.clone();
            if to_write.path.is_empty() {
                to_write.path = normalize(pdf_path).to_string_lossy().into_owned();
            }
            let bytes = serde_json::to_vec_pretty(&to_write)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            write_atomic_private(&sidecar, &bytes)
        }
    }

    /// Adds a highlight with a newly allocated unique id and returns that id.
    pub fn add_highlight(
        &mut self,
        page: u32,
        rects: Vec<(f64, f64, f64, f64)>,
        text: String,
        color: HighlightColor,
        note: String,
    ) -> u64 {
        let id = self
            .highlights
            .iter()
            .map(|h| h.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        self.highlights.push(PdfHighlight {
            id,
            page,
            rects,
            text,
            color,
            note,
            created_unix: unix_now(),
        });
        id
    }

    /// Updates a highlight's colour and note by id; returns true when found.
    pub fn update_highlight(&mut self, id: u64, color: HighlightColor, note: String) -> bool {
        if let Some(h) = self.highlights.iter_mut().find(|h| h.id == id) {
            h.color = color;
            h.note = note;
            true
        } else {
            false
        }
    }

    /// Removes the highlight with `id`; returns true when one was removed.
    pub fn remove_highlight(&mut self, id: u64) -> bool {
        let before = self.highlights.len();
        self.highlights.retain(|h| h.id != id);
        self.highlights.len() != before
    }

    /// All highlights on `page` (0-based), in creation order.
    pub fn highlights_on_page(&self, page: u32) -> impl Iterator<Item = &PdfHighlight> {
        self.highlights.iter().filter(move |h| h.page == page)
    }

    /// Topmost highlight on `page` containing `(x_bp, y_bp)` (top-left origin, bp).
    pub fn hit_highlight(&self, page: u32, x_bp: f64, y_bp: f64) -> Option<&PdfHighlight> {
        self.highlights.iter().rev().find(|h| {
            h.page == page
                && h.rects.iter().any(|&(rx, ry, rw, rh)| {
                    let (x0, x1) = if rw >= 0.0 {
                        (rx, rx + rw)
                    } else {
                        (rx + rw, rx)
                    };
                    let (y0, y1) = if rh >= 0.0 {
                        (ry, ry + rh)
                    } else {
                        (ry + rh, ry)
                    };
                    x_bp >= x0 && x_bp <= x1 && y_bp >= y0 && y_bp <= y1
                })
        })
    }

    /// Adds a bookmark, keeping bookmarks ordered by `(page, y_bp)`.
    pub fn add_bookmark(&mut self, page: u32, y_bp: f64, label: String) {
        self.bookmarks.push(PdfBookmark { page, y_bp, label });
        self.bookmarks
            .sort_by(|a, b| a.page.cmp(&b.page).then_with(|| a.y_bp.total_cmp(&b.y_bp)));
    }

    /// Removes the bookmark at `index`; returns true if it existed.
    pub fn remove_bookmark(&mut self, index: usize) -> bool {
        if index < self.bookmarks.len() {
            self.bookmarks.remove(index);
            true
        } else {
            false
        }
    }

    /// True when there are no highlights, no bookmarks, and no non-whitespace notes.
    pub fn is_empty(&self) -> bool {
        self.highlights.is_empty() && self.bookmarks.is_empty() && self.notes.trim().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlight_color_rgba_and_labels_are_valid() {
        for color in HighlightColor::ALL {
            assert!(!color.label().is_empty());
            for dark in [false, true] {
                let (r, g, b, a) = color.rgba(dark);
                assert!((0.0..=1.0).contains(&r));
                assert!((0.0..=1.0).contains(&g));
                assert!((0.0..=1.0).contains(&b));
                assert!(a > 0.0 && a < 0.6, "alpha should stay translucent: {a}");
            }
        }
        assert_eq!(HighlightColor::Yellow.label(), "Yellow");
        assert_eq!(HighlightColor::Green.label(), "Green");
        assert_eq!(HighlightColor::Blue.label(), "Blue");
        assert_eq!(HighlightColor::Pink.label(), "Pink");
    }

    #[test]
    fn sidecar_path_uses_normalized_fnv1a64_hex() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes");
        let pdf = dir.path().join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.4\n").unwrap();

        let p1 = PdfAnnotations::sidecar_path(&notes, &pdf);
        let p2 = PdfAnnotations::sidecar_path(&notes, &dir.path().join(".").join("paper.pdf"));
        assert_eq!(p1, p2);
        let name = p1.file_name().unwrap().to_str().unwrap();
        assert_eq!(name.len(), 16 + ".json".len());
        assert!(name.ends_with(".json"));
        assert!(name[..16].bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn load_missing_or_corrupt_returns_empty_default() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes");
        let pdf = dir.path().join("paper.pdf");

        let missing = PdfAnnotations::load(&notes, &pdf);
        assert_eq!(missing, PdfAnnotations::default());
        assert!(missing.is_empty());

        let sidecar = PdfAnnotations::sidecar_path(&notes, &pdf);
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(&sidecar, b"{not valid json").unwrap();
        let corrupt = PdfAnnotations::load(&notes, &pdf);
        assert_eq!(corrupt, PdfAnnotations::default());
    }

    #[test]
    fn crud_hit_test_and_save_removes_empty_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let notes = dir.path().join("notes");
        let pdf = dir.path().join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.4\n").unwrap();

        let mut ann = PdfAnnotations::default();
        assert!(ann.is_empty());
        // Saving an empty annotation set does not even create a sidecar.
        ann.save(&notes, &pdf).unwrap();
        let sidecar = PdfAnnotations::sidecar_path(&notes, &pdf);
        assert!(!sidecar.exists());

        let id1 = ann.add_highlight(
            0,
            vec![(10.0, 20.0, 100.0, 12.0), (10.0, 34.0, 60.0, 12.0)],
            "Theorem 1".into(),
            HighlightColor::Yellow,
            "Key result".into(),
        );
        let id2 = ann.add_highlight(
            0,
            vec![(50.0, 20.0, 40.0, 12.0)],
            "Corollary".into(),
            HighlightColor::Blue,
            String::new(),
        );
        let id3 = ann.add_highlight(
            2,
            vec![(15.0, 15.0, 80.0, 10.0)],
            "Proof sketch".into(),
            HighlightColor::Green,
            String::new(),
        );
        assert_eq!(id1, 1);
        assert_eq!(id2, 2);
        assert_eq!(id3, 3);
        assert!(!ann.is_empty());

        assert_eq!(ann.highlights_on_page(0).count(), 2);
        assert_eq!(ann.highlights_on_page(1).count(), 0);
        assert_eq!(ann.highlights_on_page(2).count(), 1);

        // Hit-testing: overlapping region picks topmost (most recent) highlight.
        assert_eq!(ann.hit_highlight(0, 20.0, 25.0).map(|h| h.id), Some(id1));
        assert_eq!(ann.hit_highlight(0, 60.0, 25.0).map(|h| h.id), Some(id2));
        assert_eq!(ann.hit_highlight(0, 30.0, 40.0).map(|h| h.id), Some(id1));
        assert_eq!(ann.hit_highlight(0, 5.0, 25.0), None);
        assert_eq!(ann.hit_highlight(1, 20.0, 25.0), None);

        // Update highlight.
        assert!(ann.update_highlight(id1, HighlightColor::Pink, "Updated note".into()));
        assert!(!ann.update_highlight(999, HighlightColor::Green, String::new()));

        ann.add_bookmark(2, 120.0, "Section 3".into());
        ann.add_bookmark(0, 40.0, "Intro".into());
        assert_eq!(ann.bookmarks[0].label, "Intro");
        assert_eq!(ann.bookmarks[1].label, "Section 3");
        ann.notes = "General thoughts".into();

        // Save and reload round-trip.
        ann.save(&notes, &pdf).unwrap();
        assert!(sidecar.is_file());
        let mut loaded = PdfAnnotations::load(&notes, &pdf);
        assert_eq!(loaded.highlights.len(), 3);
        assert_eq!(loaded.highlights[0].color, HighlightColor::Pink);
        assert_eq!(loaded.highlights[0].note, "Updated note");
        assert_eq!(loaded.bookmarks.len(), 2);
        assert_eq!(loaded.notes, "General thoughts");
        assert!(!loaded.path.is_empty());

        // Clear everything and save -> sidecar file is deleted.
        assert!(loaded.remove_highlight(id1));
        assert!(!loaded.remove_highlight(id1));
        assert!(loaded.remove_highlight(id2));
        assert!(loaded.remove_highlight(id3));
        assert!(loaded.remove_bookmark(0));
        assert!(loaded.remove_bookmark(0));
        assert!(!loaded.remove_bookmark(0));
        loaded.notes = "   \n ".into();
        assert!(loaded.is_empty());

        loaded.save(&notes, &pdf).unwrap();
        assert!(!sidecar.exists());
    }
}
