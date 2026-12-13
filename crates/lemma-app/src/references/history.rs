//! Per-PDF reading position and view preference memory.
//!
//! Stored as a bounded MRU/LRU list (most recently opened first, capped at
//! [`MAX_HISTORY_ENTRIES`]) in JSON at `pdf_history_file`.

use crate::fsutil::{read_regular_bounded, write_atomic_private};
use crate::workspace::normalize;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

/// Maximum number of PDFs remembered in [`PdfHistory`].
pub const MAX_HISTORY_ENTRIES: usize = 200;

/// Maximum history file size read from disk (4 MiB).
const MAX_HISTORY_BYTES: u64 = 4 << 20;

/// Last reading position and view preferences for a single PDF.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PdfReadPlace {
    /// 0-based page index at the top of the view.
    pub page: u32,
    /// Fraction of `page` scrolled past the top of the view (`0.0..=1.0`).
    pub frac: f64,
    /// Horizontal scroll offset in logical pixels.
    pub x: f64,
    /// Zoom factor (`1.0` = 100%).
    pub zoom: f64,
    /// Fit mode name (e.g. `"width"`, `"page"`, `"none"`).
    pub fit: String,
    /// Per-PDF dark-mode override (`None` follows the global/theme setting).
    pub dark: Option<bool>,
    /// Whether margin trimming is enabled for this PDF.
    pub trim_margins: bool,
    /// Unix timestamp (seconds) when the PDF was last opened or updated.
    pub last_opened_unix: u64,
}

impl Default for PdfReadPlace {
    fn default() -> Self {
        Self {
            page: 0,
            frac: 0.0,
            x: 0.0,
            zoom: 1.0,
            fit: "width".into(),
            dark: None,
            trim_margins: false,
            last_opened_unix: 0,
        }
    }
}

/// Bounded MRU list of recently opened PDFs and their last reading positions.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PdfHistory {
    /// `(normalized_path, place)` ordered from most recently opened to least recently opened.
    pub entries: Vec<(String, PdfReadPlace)>,
}

impl PdfHistory {
    /// Loads history from `path`, returning an empty history if the file is missing or corrupt.
    pub fn load(path: &Path) -> Self {
        let Some(text) = read_regular_bounded(path, MAX_HISTORY_BYTES) else {
            return Self::default();
        };
        match serde_json::from_str::<Self>(&text) {
            Ok(mut history) => {
                history.entries.truncate(MAX_HISTORY_ENTRIES);
                history
            }
            Err(e) => {
                tracing::warn!("ignoring corrupt PDF history {}: {e}", path.display());
                Self::default()
            }
        }
    }

    /// Writes history atomically to `path`, creating parent directories if needed.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        write_atomic_private(path, &bytes)
    }

    /// Looks up the remembered reading position for `pdf`.
    pub fn get(&self, pdf: &Path) -> Option<&PdfReadPlace> {
        let norm = normalize(pdf).to_string_lossy().into_owned();
        if let Some((_, place)) = self.entries.iter().find(|(p, _)| *p == norm) {
            return Some(place);
        }
        let raw = pdf.to_string_lossy();
        self.entries
            .iter()
            .find(|(p, _)| p.as_str() == raw.as_ref())
            .map(|(_, place)| place)
    }

    /// Records `place` for `pdf`, moving it to the front and evicting entries past
    /// [`MAX_HISTORY_ENTRIES`].
    pub fn record(&mut self, pdf: &Path, place: PdfReadPlace) {
        let key = normalize(pdf).to_string_lossy().into_owned();
        let raw = pdf.to_string_lossy();
        self.entries
            .retain(|(p, _)| *p != key && p.as_str() != raw.as_ref());
        self.entries.insert(0, (key, place));
        self.entries.truncate(MAX_HISTORY_ENTRIES);
    }

    /// Up to `limit` most recently opened PDF paths, newest first.
    pub fn recent(&self, limit: usize) -> Vec<PathBuf> {
        self.entries
            .iter()
            .take(limit)
            .map(|(p, _)| PathBuf::from(p))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(page: u32, ts: u64) -> PdfReadPlace {
        PdfReadPlace {
            page,
            frac: 0.25,
            x: 12.0,
            zoom: 1.5,
            fit: "none".into(),
            dark: Some(true),
            trim_margins: true,
            last_opened_unix: ts,
        }
    }

    #[test]
    fn load_missing_or_corrupt_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pdf_history.json");
        assert!(PdfHistory::load(&file).entries.is_empty());

        std::fs::write(&file, b"not json").unwrap();
        assert!(PdfHistory::load(&file).entries.is_empty());
    }

    #[test]
    fn record_moves_to_front_dedups_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let hist_file = dir.path().join("state").join("pdf_history.json");
        let a = dir.path().join("a.pdf");
        let b = dir.path().join("b.pdf");
        std::fs::write(&a, b"").unwrap();
        std::fs::write(&b, b"").unwrap();

        let mut h = PdfHistory::default();
        h.record(&a, place(1, 100));
        h.record(&b, place(2, 200));
        // Re-recording `a` through a non-normalized path deduplicates and moves to front.
        h.record(&dir.path().join(".").join("a.pdf"), place(5, 300));

        assert_eq!(h.entries.len(), 2);
        assert_eq!(h.get(&a), Some(&place(5, 300)));
        assert_eq!(h.get(&b), Some(&place(2, 200)));
        assert_eq!(h.recent(1), vec![normalize(&a)]);
        assert_eq!(h.recent(10), vec![normalize(&a), normalize(&b)]);

        h.save(&hist_file).unwrap();
        let loaded = PdfHistory::load(&hist_file);
        assert_eq!(loaded, h);
    }

    #[test]
    fn history_is_bounded_to_200_entries() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = PdfHistory::default();
        for i in 0..250u32 {
            let p = dir.path().join(format!("doc_{i}.pdf"));
            h.record(&p, place(i, u64::from(i)));
        }
        assert_eq!(h.entries.len(), MAX_HISTORY_ENTRIES);
        // Most recent (249) is first; oldest retained is 50; 0..50 were evicted.
        assert_eq!(
            h.get(&dir.path().join("doc_249.pdf")).map(|p| p.page),
            Some(249)
        );
        assert_eq!(
            h.get(&dir.path().join("doc_50.pdf")).map(|p| p.page),
            Some(50)
        );
        assert_eq!(h.get(&dir.path().join("doc_49.pdf")), None);
        assert_eq!(
            h.recent(1),
            vec![normalize(&dir.path().join("doc_249.pdf"))]
        );
    }
}
