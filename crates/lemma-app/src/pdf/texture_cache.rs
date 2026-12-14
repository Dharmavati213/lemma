//! Byte-bounded page texture LRU indexed by page for scale/generation fallbacks.

use gtk::gdk;
use lemma_pdf::{ByteLru, PageKey};
use std::collections::{HashMap, HashSet};

pub struct TextureCache {
    lru: ByteLru<PageKey, gdk::Texture>,
    cap: usize,
    by_page: HashMap<u32, Vec<PageKey>>,
    sizes: HashMap<PageKey, usize>,
}

impl Default for TextureCache {
    fn default() -> Self {
        Self::new(super::pdf_view::DEFAULT_CACHE_BYTES)
    }
}

impl TextureCache {
    methods! {
        pub fn new(cap: usize) -> Self = Self { lru: ByteLru::new(cap), cap, by_page: HashMap::new(), sizes: HashMap::new() };
        pub fn fits_without_eviction(&self, key: &PageKey, bytes: usize) -> bool = {
            let old = self.sizes.get(key).copied().unwrap_or(0);
            self.lru.cap() == self.cap && self.lru.used().saturating_sub(old).saturating_add(bytes) <= self.cap
        };
        pub fn contains(&self, key: &PageKey) -> bool = self.sizes.contains_key(key);
        pub fn get(&mut self, key: &PageKey) -> Option<gdk::Texture> = self.lru.get(key).cloned();
        pub fn keys_of_page(&self, page: u32) -> &[PageKey] = self.by_page.get(&page).map_or(&[], Vec::as_slice);
        pub fn used(&self) -> usize = self.lru.used();
        pub fn cap(&self) -> usize = self.cap;
        #[cfg(test)]
        pub fn len(&self) -> usize = self.lru.len();
        pub fn is_empty(&self) -> bool = self.sizes.is_empty();
        pub fn retain(&mut self, mut keep: impl FnMut(&PageKey) -> bool) = {
            self.lru.retain(&mut keep);
            self.by_page.retain(|_, ks| { ks.retain(&mut keep); !ks.is_empty() });
            self.sizes.retain(|k, _| keep(k));
        };
        pub fn set_cap(&mut self, cap: usize) = { self.cap = cap; for gone in self.lru.set_cap(cap) { self.forget(&gone); } };
        fn record(&mut self, key: PageKey, bytes: usize, evicted: Vec<PageKey>) = {
            let ks = self.by_page.entry(key.page).or_default();
            if !ks.contains(&key) { ks.push(key); }
            self.sizes.insert(key, bytes);
            for gone in evicted { self.forget(&gone); }
        };
        fn forget(&mut self, key: &PageKey) = {
            self.sizes.remove(key);
            if let Some(ks) = self.by_page.get_mut(&key.page) {
                ks.retain(|k| k != key);
                if ks.is_empty() { self.by_page.remove(&key.page); }
            }
        };
    }
    /// Inserts `key` as MRU, protecting `keep` entries in O(|keep|) via slab-backed `ByteLru`.
    pub fn insert_keeping(
        &mut self,
        key: PageKey,
        tex: gdk::Texture,
        bytes: usize,
        keep: &[PageKey],
    ) -> bool {
        if self.fits_without_eviction(&key, bytes) {
            let ev = self.lru.insert(key, tex, bytes);
            self.record(key, bytes, ev);
            return true;
        }
        let (mut keep_self, mut needed) = (false, bytes);
        let mut seen = (keep.len() > 8).then(|| HashSet::with_capacity(keep.len()));
        for (i, &k) in keep.iter().enumerate() {
            if k == key {
                keep_self = true;
                continue;
            }
            let dup = seen
                .as_mut()
                .map_or_else(|| keep[..i].contains(&k), |s| !s.insert(k));
            if !dup && let Some(&sz) = self.sizes.get(&k) {
                needed += sz;
                self.lru.get(&k);
            }
        }
        if needed > self.cap && !keep_self {
            return false;
        }
        let mut ev = self.lru.set_cap(self.cap.max(needed));
        ev.extend(self.lru.insert(key, tex, bytes));
        self.record(key, bytes, ev);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(page: u32, scale_q: u16) -> PageKey {
        PageKey {
            generation: 1,
            page,
            scale_q,
            tile: None,
            dark: false,
        }
    }
    fn tex() -> gdk::Texture {
        let b = glib::Bytes::from_owned(vec![255; 4]);
        gdk::MemoryTexture::new(1, 1, gdk::MemoryFormat::B8g8r8a8Premultiplied, &b, 4).into()
    }
    #[test]
    fn page_index_eviction_and_kept_entries() {
        let mut c = TextureCache::new(100);
        for (p, q) in [(0, 8), (0, 16), (1, 8)] {
            c.insert_keeping(key(p, q), tex(), 40, &[]);
        }
        assert!(
            !c.contains(&key(0, 8))
                && c.keys_of_page(0) == [key(0, 16)]
                && c.used() == 80
                && c.get(&key(0, 16)).is_some()
        );
        c.insert_keeping(key(2, 8), tex(), 40, &[]);
        assert!(c.contains(&key(0, 16)) && !c.contains(&key(1, 8)));
        c.retain(|k| k.page != 0);
        assert!(c.keys_of_page(0).is_empty() && c.len() == 1);
        let (mut k, on) = (TextureCache::new(100), [key(0, 16), key(1, 16)]);
        k.insert_keeping(key(5, 8), tex(), 40, &[]);
        assert!(k.insert_keeping(key(0, 16), tex(), 40, &on) && k.get(&key(5, 8)).is_some());
        assert!(k.insert_keeping(key(1, 16), tex(), 40, &on) && !k.contains(&key(5, 8)));
        assert!(
            !k.insert_keeping(key(2, 16), tex(), 30, &on)
                && k.insert_keeping(key(2, 16), tex(), 20, &on)
        );
        assert!(
            k.insert_keeping(key(2, 16), tex(), 40, &[key(0, 16), key(1, 16), key(2, 16)])
                && k.used() == 120
        );
        assert!(k.insert_keeping(key(3, 16), tex(), 10, &[key(3, 16)]) && k.used() <= 100);
        k.set_cap(40);
        assert!(k.used() <= 40);
    }
}
