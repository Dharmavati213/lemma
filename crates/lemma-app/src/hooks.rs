//! Copy-on-write callback lists for shell `connect_*` methods (zero allocation on dispatch).

use std::cell::{Cell, RefCell};
use std::ops::Deref;
use std::rc::Rc;

/// Identifies a connected callback; pass it to the matching `disconnect`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HookId(u64);

impl HookId {
    fn next() -> Self {
        thread_local! { static NEXT: Cell<u64> = const { Cell::new(1) }; }
        NEXT.with(|n| {
            let id = n.get();
            n.set(id + 1);
            Self(id)
        })
    }
}

/// Zero-allocation snapshot of a [`Hooks`] list.
pub struct Snapshot<F: ?Sized>(Rc<[Rc<F>]>);

impl<F: ?Sized> Deref for Snapshot<F> {
    type Target = [Rc<F>];
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

pub struct SnapshotIter<F: ?Sized> {
    items: Rc<[Rc<F>]>,
    idx: usize,
}

impl<F: ?Sized> Iterator for SnapshotIter<F> {
    type Item = Rc<F>;
    fn next(&mut self) -> Option<Self::Item> {
        let item = self.items.get(self.idx)?.clone();
        self.idx += 1;
        Some(item)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = self.items.len() - self.idx;
        (rem, Some(rem))
    }
}

impl<F: ?Sized> ExactSizeIterator for SnapshotIter<F> {}

impl<F: ?Sized> IntoIterator for Snapshot<F> {
    type Item = Rc<F>;
    type IntoIter = SnapshotIter<F>;
    fn into_iter(self) -> Self::IntoIter {
        SnapshotIter {
            items: self.0,
            idx: 0,
        }
    }
}

struct Inner<F: ?Sized> {
    entries: Vec<(HookId, Rc<F>)>,
    cached: Rc<[Rc<F>]>,
}

/// A list of callbacks of type `F` (e.g. `dyn Fn(&Event)`).
pub struct Hooks<F: ?Sized>(RefCell<Inner<F>>);

impl<F: ?Sized> Default for Hooks<F> {
    fn default() -> Self {
        Self(RefCell::new(Inner {
            entries: Vec::new(),
            cached: Rc::from([]),
        }))
    }
}

impl<F: ?Sized> Hooks<F> {
    fn rebuild(inner: &mut Inner<F>) {
        inner.cached = inner
            .entries
            .iter()
            .map(|(_, f)| f.clone())
            .collect::<Vec<_>>()
            .into();
    }

    pub fn add(&self, f: Rc<F>) -> HookId {
        let id = HookId::next();
        let mut inner = self.0.borrow_mut();
        inner.entries.push((id, f));
        Self::rebuild(&mut inner);
        id
    }

    pub fn remove(&self, id: HookId) -> bool {
        let mut inner = self.0.borrow_mut();
        let before = inner.entries.len();
        inner.entries.retain(|(i, _)| *i != id);
        let removed = inner.entries.len() != before;
        if removed {
            Self::rebuild(&mut inner);
        }
        removed
    }

    pub fn snapshot(&self) -> Snapshot<F> {
        Snapshot(self.0.borrow().cached.clone())
    }

    pub fn is_empty(&self) -> bool {
        self.0.borrow().entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_remove_and_snapshot() {
        let hooks: Hooks<dyn Fn(u32) -> u32> = Hooks::default();
        assert!(hooks.is_empty());
        let a = hooks.add(Rc::new(|x| x + 1));
        let b = hooks.add(Rc::new(|x| x * 10));
        assert_ne!(a, b);
        let res: Vec<u32> = hooks.snapshot().iter().map(|f| f(2)).collect();
        assert_eq!(res, [3, 20]);
        assert!(hooks.remove(a) && !hooks.remove(a));
        let res: Vec<u32> = hooks.snapshot().into_iter().map(|f| f(2)).collect();
        assert_eq!(res, [20]);
        assert!(!Hooks::<dyn Fn()>::default().remove(b));
    }
}
