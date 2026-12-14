//! Alt+U journal: the last 100 accepts and rejects, newest last.

use super::records::Taken;
use super::turns::Parked;
use crate::text::{shift_bytes, shift_range, signed};
use std::collections::VecDeque;
use std::ops::Range;

const MAX_ENTRIES: usize = 100;

#[derive(Clone, Debug)]
pub(super) struct Accepted {
    pub cur: Range<usize>,
    pub old_text: String,
    pub new_text: String,
    pub occurrence: u64,
    pub user_touched: bool,
    pub turns: Vec<u32>,
    pub parked: Parked,
    pub valid: bool,
    pub records: Vec<Taken>,
}
#[derive(Clone, Debug)]
pub(super) enum Entry {
    Accept(Vec<Accepted>),
    Reject(Vec<u64>),
}
#[derive(Clone, Debug, Default)]
pub(super) struct Journal(VecDeque<Entry>);

impl Journal {
    pub fn push(&mut self, entry: Entry) {
        if self.0.len() >= MAX_ENTRIES {
            self.0.pop_front();
        }
        self.0.push_back(entry);
    }
    pub fn pop(&mut self) -> Option<Entry> {
        self.0.pop_back()
    }
    pub fn remap(&mut self, f: &mut impl FnMut(u32) -> u32) {
        for r in self.accepted_mut() {
            r.turns.iter_mut().for_each(|t| *t = f(*t));
            r.parked.remap(f);
        }
    }
    pub fn track(&mut self, a: usize, b: usize, len: usize) {
        for r in self.accepted_mut().filter(|r| r.valid) {
            r.valid = shift_range(&mut r.cur, a, b, len);
        }
    }
    pub fn track_all(&mut self, edits: &[(usize, usize, usize)]) {
        let mut below = vec![0; edits.len() + 1];
        for (k, &(a, b, len)) in edits.iter().enumerate().rev() {
            below[k] = below[k + 1] + signed(len) - signed(b - a);
        }
        for r in self.accepted_mut().filter(|r| r.valid) {
            let mut k = edits.partition_point(|&(a, _, _)| a > r.cur.end);
            while let Some(&(a, b, len)) = edits.get(k) {
                if b < r.cur.start {
                    shift_bytes(&mut r.cur, below[k]);
                    break;
                }
                if !shift_range(&mut r.cur, a, b, len) {
                    r.valid = false;
                    break;
                }
                k += 1;
            }
        }
    }
    fn accepted_mut(&mut self) -> impl Iterator<Item = &mut Accepted> {
        self.0.iter_mut().flat_map(|e| match e {
            Entry::Accept(r) => r.as_mut_slice(),
            Entry::Reject(_) => &mut [],
        })
    }
}
