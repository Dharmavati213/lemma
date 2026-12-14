//! O(1) byte-bounded LRU cache backed by an intrusive index-linked slab.

use std::{collections::HashMap, hash::Hash};

const NONE: usize = usize::MAX;
type Node<K, V> = (K, V, usize, usize, usize); // (key, value, bytes, prev, next)

/// LRU cache bounded by total entry bytes.
#[derive(Debug)]
pub struct ByteLru<K, V> {
    cap: usize,
    used: usize,
    head: usize,
    tail: usize,
    slots: Vec<Option<Node<K, V>>>,
    free: Vec<usize>,
    index: HashMap<K, usize>,
}

macro_rules! lru_get {
    ($($f:ident(&$s:ident) -> $t:ty => $e:expr;)*) => {$(pub fn $f(&$s) -> $t { $e })*};
}

impl<K: Eq + Hash + Clone, V> ByteLru<K, V> {
    pub fn new(cap: usize) -> Self {
        Self {
            cap,
            used: 0,
            head: NONE,
            tail: NONE,
            slots: Vec::new(),
            free: Vec::new(),
            index: HashMap::new(),
        }
    }
    pub fn insert(&mut self, k: K, v: V, bytes: usize) -> Vec<K> {
        if let Some(old) = self.index.remove(&k) {
            self.remove_slot(old);
        }
        let node = (k.clone(), v, bytes, NONE, NONE);
        let idx = if let Some(f) = self.free.pop() {
            self.slots[f] = Some(node);
            f
        } else {
            self.slots.push(Some(node));
            self.slots.len() - 1
        };
        self.push_tail(idx);
        self.index.insert(k, idx);
        self.used += bytes;
        self.evict_to(self.cap)
    }
    pub fn get(&mut self, k: &K) -> Option<&V> {
        let &idx = self.index.get(k)?;
        if idx != self.tail {
            self.unlink(idx);
            self.push_tail(idx);
        }
        self.slots[idx].as_ref().map(|n| &n.1)
    }
    pub fn retain(&mut self, mut f: impl FnMut(&K) -> bool) {
        let mut cur = self.head;
        while cur != NONE {
            let next = self.slots[cur].as_ref().unwrap().4;
            if !f(&self.slots[cur].as_ref().unwrap().0) {
                let k = self.remove_slot(cur);
                self.index.remove(&k);
            }
            cur = next;
        }
    }
    pub fn set_cap(&mut self, cap: usize) -> Vec<K> {
        self.cap = cap;
        self.evict_to(cap)
    }
    lru_get! {
        used(&self) -> usize => self.used;
        cap(&self) -> usize => self.cap;
        len(&self) -> usize => self.index.len();
        is_empty(&self) -> bool => self.index.is_empty();
    }
    fn unlink(&mut self, idx: usize) {
        let n = self.slots[idx].as_mut().unwrap();
        let (prev, next) = (
            std::mem::replace(&mut n.3, NONE),
            std::mem::replace(&mut n.4, NONE),
        );
        if prev != NONE {
            self.slots[prev].as_mut().unwrap().4 = next;
        } else {
            self.head = next;
        }
        if next != NONE {
            self.slots[next].as_mut().unwrap().3 = prev;
        } else {
            self.tail = prev;
        }
    }
    fn push_tail(&mut self, idx: usize) {
        let old = std::mem::replace(&mut self.tail, idx);
        let n = self.slots[idx].as_mut().unwrap();
        (n.3, n.4) = (old, NONE);
        if old != NONE {
            self.slots[old].as_mut().unwrap().4 = idx;
        } else {
            self.head = idx;
        }
    }
    fn remove_slot(&mut self, idx: usize) -> K {
        self.unlink(idx);
        let node = self.slots[idx].take().unwrap();
        self.used -= node.2;
        self.free.push(idx);
        node.0
    }
    fn evict_to(&mut self, cap: usize) -> Vec<K> {
        let mut out = Vec::new();
        while self.used > cap && self.head != NONE {
            let k = self.remove_slot(self.head);
            self.index.remove(&k);
            out.push(k);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn lru_operations_and_mru_short_circuit() {
        let mut lru = ByteLru::new(30);
        for (k, v) in [("a", 1), ("b", 2), ("c", 3)] {
            assert!(lru.insert(k, v, 10).is_empty());
        }
        macro_rules! eq { ($($a:expr => $b:expr;)*) => { $(assert_eq!($a, $b);)* }; }
        eq! {
            (lru.used(), lru.get(&"a").copied()) => (30, Some(1));
            (lru.insert("d", 4, 10), lru.insert("e", 5, 15)) => (vec!["b"], vec!["c", "a"]);
            (lru.used(), lru.len(), lru.get(&"b").copied(), lru.get(&"d").copied()) => (25, 2, None, Some(4));
        }
        let mut r = ByteLru::new(30);
        r.insert(1, "x", 10);
        r.insert(2, "y", 10);
        assert!(r.insert(1, "x2", 15).is_empty() && r.used() == 25);
        eq! {
            (r.insert(3, "z", 10), r.get(&1).copied(), r.set_cap(15)) => (vec![2], Some("x2"), vec![3]);
            (r.cap(), r.used(), r.insert(4, "big", 20)) => (15, 15, vec![1, 4]);
        }
        assert!(r.is_empty() && r.used() == 0);
        let mut m = ByteLru::new(100);
        (0..10).for_each(|k| {
            m.insert(k, k, 10);
        });
        m.retain(|k| k % 2 == 0);
        assert_eq!((m.len(), m.used(), m.get(&0).copied()), (5, 50, Some(0)));
        let tail = m.tail;
        assert_eq!(
            (m.get(&0).copied(), m.tail, m.set_cap(20)),
            (Some(0), tail, vec![2, 4, 6])
        );
        assert!(m.get(&0).is_some() && m.get(&8).is_some() && m.get(&2).is_none());
    }

    proptest! {
        #[test]
        fn matches_model_and_never_exceeds_cap(
            initial_cap in 0usize..100,
            ops in prop::collection::vec((0u8..9, 0u8..16, 0usize..100), 1..200)
        ) {
            let (mut cap, mut lru, mut model) = (initial_cap, ByteLru::new(initial_cap), Vec::<(u8, usize)>::new());
            let drain = |m: &mut Vec<(u8, usize)>, c: usize| {
                let mut e = Vec::new();
                while m.iter().map(|x| x.1).sum::<usize>() > c { e.push(m.remove(0).0); }
                e
            };
            for (kind, k, arg) in ops {
                match kind {
                    0..=3 => { let b = arg % 40; model.retain(|e| e.0 != k); model.push((k, b)); prop_assert_eq!(lru.insert(k, b, b), drain(&mut model, cap)); }
                    4..=6 => { let e = model.iter().position(|x| x.0 == k).map(|p| { let x = model.remove(p); model.push(x); x.1 }); prop_assert_eq!(lru.get(&k).copied(), e); }
                    7 => { let d = 1 + (k % 4); model.retain(|e| e.0 % d != 0); lru.retain(|x| x % d != 0); }
                    _ => { cap = arg; prop_assert_eq!(lru.set_cap(arg), drain(&mut model, cap)); }
                }
                prop_assert!(lru.used() <= cap && lru.used() == model.iter().map(|e| e.1).sum::<usize>() && lru.len() == model.len());
            }
        }
    }
}
