//! Recognizes buffer undo/redo (`Origin::History`) of user edits so they return where they went.

use super::records::{Context, Pieces};
use std::collections::VecDeque;

const MAX_ENTRIES: usize = 1024;
const MAX_BYTES: usize = 4 << 20;

#[derive(Clone, Debug)]
struct Entry(
    usize,
    [String; 2],
    Option<usize>,
    bool,
    [bool; 2],
    u64,
    Context,
    [Pieces; 2],
);
impl Entry {
    fn bytes(&self) -> usize {
        self.1[0].len() + self.1[1].len()
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Part {
    pub at: usize,
    pub len: usize,
    pub text: String,
    pub base: Option<usize>,
    pub placed: bool,
    pub agents: bool,
    pub held: Pieces,
}
#[derive(Clone, Debug)]
pub(super) struct Step {
    count: usize,
    pub redo: bool,
    pub parts: Vec<Part>,
    pub removed: String,
    pub when: u64,
    pub enclosing: Vec<u64>,
}
#[derive(Clone, Debug, Default)]
pub(super) struct UserEdits {
    done: VecDeque<Entry>,
    undone: Vec<Entry>,
    bytes: usize,
}

impl UserEdits {
    pub fn clear(&mut self) {
        *self = Self::default();
    }
    pub fn forget_places(&mut self) {
        self.done
            .iter_mut()
            .chain(&mut self.undone)
            .for_each(|e| e.3 = false);
    }
    pub fn place_last(&mut self, redo: bool, base: Option<usize>) {
        let e = if redo {
            self.done.back_mut()
        } else {
            self.undone.last_mut()
        };
        if let Some(e) = e {
            (e.2, e.3) = (base, true);
        }
    }
    pub fn new_action(&mut self) {
        self.undone.drain(..).for_each(|e| self.bytes -= e.bytes());
    }

    pub fn push(
        &mut self,
        (at, base): (usize, Option<usize>),
        (rem, ins): (String, String),
        when: u64,
        kept: Context,
        (history, agents): (Option<bool>, bool),
        held: Pieces,
    ) {
        let to_done = history.unwrap_or_else(|| {
            self.new_action();
            true
        });
        let (text, held) = if to_done {
            ([rem, ins], [held, vec![]])
        } else {
            ([ins, rem], [vec![], held])
        };
        let e = Entry(
            at,
            text,
            base,
            true,
            [agents && to_done, agents && !to_done],
            when,
            kept,
            held,
        );
        ret_if!(e.bytes() > MAX_BYTES);
        self.bytes += e.bytes();
        if to_done {
            self.done.push_back(e);
        } else {
            self.undone.push(e);
        }
        while self.done.len() + self.undone.len() > MAX_ENTRIES || self.bytes > MAX_BYTES {
            let old = self
                .done
                .pop_front()
                .or_else(|| (!self.undone.is_empty()).then(|| self.undone.remove(0)));
            let Some(old) = old else { break };
            self.bytes -= old.bytes();
        }
    }

    pub fn matching(&self, a: usize, b: usize, text: &str, redo: bool, told: bool) -> Option<Step> {
        self.step(a, b, text, redo)
            .or_else(|| (!told).then(|| self.step(a, b, text, !redo)).flatten())
    }

    pub fn take(&mut self, step: &Step, when: u64, kept: Context) -> Vec<Context> {
        let (mut kept, mut had) = (Some(kept), Vec::with_capacity(step.count));
        for _ in 0..step.count {
            let Some(mut e) = (if step.redo {
                self.undone.pop()
            } else {
                self.done.pop_back()
            }) else {
                break;
            };
            e.5 = when;
            had.push(std::mem::replace(&mut e.6, kept.take().unwrap_or_default()));
            if step.redo {
                self.done.push_back(e);
            } else {
                self.undone.push(e);
            }
        }
        had
    }

    fn step(&self, a: usize, b: usize, text: &str, redo: bool) -> Option<Step> {
        let s = usize::from(redo);
        let piece = |i: usize| {
            let e = if redo {
                self.undone.get(self.undone.len().checked_sub(i + 1)?)?
            } else {
                self.done.get(self.done.len().checked_sub(i + 1)?)?
            };
            Some((e, e.1[1 - s].as_str(), e.1[s].as_str()))
        };
        let (first, gone, came) = piece(0)?;
        let (count, removed) = if first.0 == a && gone.len() == b - a && came == text {
            (1, gone.to_owned())
        } else if a == b && !text.is_empty() {
            let (mut blk, mut c) = (String::new(), 0);
            while blk.len() < text.len() {
                let (e, g, cm) = piece(c)?;
                let k = (g.is_empty() && !cm.is_empty())
                    .then(|| e.0.checked_sub(a))
                    .flatten()?;
                ret_if!(!blk.is_char_boundary(k) => None);
                blk.insert_str(k, cm);
                c += 1;
            }
            (blk == text).then_some((c, String::new()))?
        } else if a < b && text.is_empty() {
            let (mut end, mut c) = (b, 0);
            while end > a {
                let (e, g, cm) = piece(c)?;
                ret_if!(!cm.is_empty() || g.is_empty() || e.0 < a || e.0 + g.len() > end => None);
                (end, c) = (end - g.len(), c + 1);
            }
            let mut blk = String::new();
            for i in (0..c).rev() {
                let (e, g, _) = piece(i)?;
                let k = e.0.checked_sub(a)?;
                ret_if!(!blk.is_char_boundary(k) => None);
                blk.insert_str(k, g);
            }
            (c, blk)
        } else {
            return None;
        };
        let pieces: Vec<_> = (0..count).filter_map(piece).collect();
        let parts = pieces
            .iter()
            .map(|&(e, g, cm)| Part {
                at: e.0,
                len: g.len(),
                text: cm.to_owned(),
                base: e.2,
                placed: e.3,
                agents: e.4[s],
                held: e.7[s].clone(),
            })
            .collect();
        let mut enclosing: Vec<u64> = pieces
            .iter()
            .flat_map(|(e, _, _)| e.6.enclosing.iter().copied())
            .collect();
        enclosing.sort_unstable();
        enclosing.dedup();
        Some(Step {
            count,
            redo,
            parts,
            removed,
            when: first.5,
            enclosing,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{Context, UserEdits};

    fn add(u: &mut UserEdits, at: usize, rem: &str, ins: &str, base: Option<usize>, when: u64) {
        u.push(
            (at, base),
            (rem.into(), ins.into()),
            when,
            Context::default(),
            (None, false),
            vec![],
        );
    }

    #[test]
    fn merged_steps() {
        let mut u = UserEdits::default();
        for (i, c) in ["a", "b", "c"].into_iter().enumerate() {
            add(&mut u, 10 + i, "", c, Some(5 + i), i as u64);
        }
        assert!(u.matching(10, 12, "", false, true).is_none());
        let s = u.matching(10, 13, "", false, true).unwrap();
        assert_eq!((s.count, s.redo, s.removed.as_str()), (3, false, "abc"));
        u.take(&s, 7, Context::default());
        let s = u.matching(10, 10, "abc", false, false).unwrap();
        assert_eq!((s.count, s.redo, s.parts[0].text.as_str()), (3, true, "a"));

        let mut u = UserEdits::default();
        for (i, c) in ["a", "b", "c"].into_iter().enumerate() {
            add(&mut u, 10, c, "", None, i as u64);
        }
        let s = u.matching(10, 10, "abc", false, true).unwrap();
        u.take(&s, 4, Context::default());
        assert_eq!(u.matching(10, 13, "", true, true).unwrap().removed, "abc");

        let mut u = UserEdits::default();
        add(&mut u, 10, "", "a", Some(10), 0);
        add(&mut u, 11, "", "b", None, 1);
        let parts: Vec<_> = u
            .matching(10, 12, "", false, true)
            .unwrap()
            .parts
            .into_iter()
            .map(|p| (p.at, p.base))
            .collect();
        assert_eq!(parts, [(11, None), (10, Some(10))]);
    }
}
