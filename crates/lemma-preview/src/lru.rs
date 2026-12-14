//! Entry- and byte-bounded LRU cache.
use std::{collections::HashMap, hash::Hash};

#[derive(Debug)]
pub struct Lru<K, V> {
    map: HashMap<K, (V, usize, u64)>,
    max: (usize, usize),
    bytes: usize,
    clock: u64,
}
impl<K: Eq + Hash + Clone, V> Lru<K, V> {
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            map: HashMap::new(),
            max: (max_entries, max_bytes),
            bytes: 0,
            clock: 0,
        }
    }
    crate::getters! {
        len(&self) -> usize => self.map.len();
        is_empty(&self) -> bool => self.map.is_empty();
        bytes(&self) -> usize => self.bytes;
        max_entries(&self) -> usize => self.max.0;
        max_bytes(&self) -> usize => self.max.1;
        contains(&self, key: &K) -> bool => self.map.contains_key(key);
    }
    pub fn clear(&mut self) {
        self.map.clear();
        self.bytes = 0;
    }
    pub fn set_bounds(&mut self, e: usize, b: usize) -> usize {
        self.max = (e, b);
        self.shrink()
    }
    pub fn get(&mut self, key: &K) -> Option<&V> {
        self.clock += 1;
        let s = self.map.get_mut(key)?;
        s.2 = self.clock;
        Some(&s.0)
    }
    pub fn insert(&mut self, key: K, value: V, bytes: usize) -> usize {
        self.remove(&key);
        if self.max.0 == 0 || bytes > self.max.1 {
            return 0;
        }
        (self.clock, self.bytes) = (self.clock + 1, self.bytes + bytes);
        self.map.insert(key, (value, bytes, self.clock));
        self.shrink()
    }
    pub fn remove(&mut self, key: &K) -> Option<V> {
        let (v, b, _) = self.map.remove(key)?;
        self.bytes -= b;
        Some(v)
    }
    pub fn retain(&mut self, mut keep: impl FnMut(&K, &V) -> bool) {
        self.map.retain(|k, s| {
            let ok = keep(k, &s.0);
            self.bytes -= usize::from(!ok) * s.1;
            ok
        });
    }
    fn shrink(&mut self) -> usize {
        let mut n = 0;
        while self.map.len() > self.max.0 || self.bytes > self.max.1 {
            let Some(k) = self.map.iter().min_by_key(|x| x.1.2).map(|x| x.0.clone()) else {
                break;
            };
            self.remove(&k);
            n += 1;
        }
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn eviction_bytes_bounds_and_retain() {
        let mut l = Lru::new(3, 100);
        for (k, v) in [(1, "a"), (2, "b"), (3, "c")] {
            l.insert(k, v, 30);
        }
        assert!(l.get(&1) == Some(&"a") && l.insert(4, "d", 30) == 1);
        assert!(!l.contains(&2) && l.contains(&1) && (l.len(), l.bytes()) == (3, 90));
        assert!(l.insert(5, "big", 101) == 0 && !l.contains(&5));
        assert!(l.insert(3, "c2", 10) == 0 && l.bytes() == 70 && l.get(&3) == Some(&"c2"));
        assert!(l.set_bounds(2, 100) == 1 && l.len() == 2);
        l.retain(|k, _| *k == 3);
        assert_eq!((l.len(), l.bytes()), (1, 10));
        l.set_bounds(0, 100);
        l.insert(9, "z", 1);
        assert!(l.is_empty());
        l.set_bounds(5, 1000);
        l.clear();
        assert_eq!((l.max_entries(), l.max_bytes(), l.bytes()), (5, 1000, 0));
    }
    proptest::proptest! {
        #[test]
        fn the_bounds_always_hold(ops in proptest::collection::vec((0u8..20, 0usize..50), 1..200), e in 0usize..8, mb in 0usize..120) {
            let mut lru = Lru::new(e, mb);
            for (k, sz) in ops { lru.insert(k, (), sz); proptest::prop_assert!(lru.len() <= e && lru.bytes() <= mb); }
        }
    }
}
