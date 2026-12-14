//! Bounded MRU per-PDF reading position and view preference memory (`pdf_history.json`).

use crate::workspace::normalize;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

pub const MAX_HISTORY_ENTRIES: usize = 200;
const MAX_BYTES: u64 = 4 << 20;

macro_rules! structs {
    ($($(#[$m:meta])* $vis:vis struct $n:ident { $($fv:vis $f:ident: $t:ty),* $(,)? })*) => {
        $($(#[$m])* $vis struct $n { $($fv $f: $t),* })*
    };
}
macro_rules! body {
    ($($t:tt)*) => {{ $($t)* }};
}

structs! {
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    #[serde(default)]
    pub struct PdfReadPlace { pub page: u32, pub frac: f64, pub x: f64, pub zoom: f64, pub fit: String, pub dark: Option<bool>, pub trim_margins: bool, pub last_opened_unix: u64 }
    #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
    #[serde(default)]
    pub struct PdfHistory { pub entries: Vec<(String, PdfReadPlace)> }
}

impl Default for PdfReadPlace {
    fn default() -> Self {
        body! { Self { page: 0, frac: 0.0, x: 0.0, zoom: 1.0, fit: "width".into(), dark: None, trim_margins: false, last_opened_unix: 0 } }
    }
}

impl PdfHistory {
    pub fn load(path: &Path) -> Self {
        let mut h: Self = super::load_json(path, MAX_BYTES, "PDF history");
        h.entries.truncate(MAX_HISTORY_ENTRIES);
        h
    }
    pub fn save(&self, path: &Path) -> io::Result<()> {
        super::save_json(path, self)
    }
    pub fn get(&self, pdf: &Path) -> Option<&PdfReadPlace> {
        body! {
            let (norm, raw) = (normalize(pdf).to_string_lossy().into_owned(), pdf.to_string_lossy());
            let find = |k: &str| self.entries.iter().find(|(p, _)| p == k).map(|(_, v)| v);
            find(&norm).or_else(|| find(&raw))
        }
    }
    pub fn record(&mut self, pdf: &Path, place: PdfReadPlace) {
        body! {
            let (key, raw) = (normalize(pdf).to_string_lossy().into_owned(), pdf.to_string_lossy());
            self.entries.retain(|(p, _)| *p != key && p.as_str() != raw.as_ref());
            self.entries.insert(0, (key, place));
            self.entries.truncate(MAX_HISTORY_ENTRIES);
        }
    }
    pub fn recent(&self, limit: usize) -> Vec<PathBuf> {
        self.entries
            .iter()
            .take(limit)
            .map(|(p, _)| p.into())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_roundtrip_and_bound() {
        body! {
            let pl = |page| PdfReadPlace { page, frac: 0.25, zoom: 1.5, ..Default::default() };
            let d = tempfile::tempdir().unwrap();
            let (hf, a, b) = (d.path().join("s/h.json"), d.path().join("a.pdf"), d.path().join("b.pdf"));
            assert!(PdfHistory::load(&hf).entries.is_empty());
            std::fs::write(&a, b"").unwrap(); std::fs::write(&b, b"").unwrap();
            let mut h = PdfHistory::default();
            h.record(&a, pl(1)); h.record(&b, pl(2)); h.record(&d.path().join("./a.pdf"), pl(5));
            assert_eq!((h.entries.len(), h.get(&a), h.recent(1)), (2, Some(&pl(5)), vec![normalize(&a)]));
            h.save(&hf).unwrap();
            assert_eq!(PdfHistory::load(&hf), h);
            let mut h2 = PdfHistory::default();
            for i in 0..250 { h2.record(&d.path().join(format!("d{i}.pdf")), pl(i)); }
            assert_eq!((h2.entries.len(), h2.get(&d.path().join("d249.pdf")).map(|p| p.page)), (MAX_HISTORY_ENTRIES, Some(249)));
            assert!(h2.get(&d.path().join("d49.pdf")).is_none());
        }
    }
}
