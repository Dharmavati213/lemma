//! Hunk identity and flag inheritance across recomputes.

use super::Meta;
use crate::Hunk;
use crate::text::{line_end_of, line_start_of, overlaps};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Inherited {
    pub occurrence: u64,
    pub user_touched: bool,
    pub edit_reported: Option<u64>,
    pub undo_reported: Option<u64>,
}

pub(super) fn inherit(
    prev: &[Hunk],
    meta: &[Meta],
    cur: &str,
    new: &[(Range<usize>, u64)],
) -> Vec<Inherited> {
    let (mut out, mut occ, mut taken) = (
        vec![Inherited::default(); new.len()],
        vec![None; new.len()],
        HashSet::new(),
    );
    if !prev.is_empty() && !new.is_empty() {
        let (mut used, b) = (vec![false; prev.len()], cur.as_bytes());
        let ls = |i: usize| i == 0 || b[i - 1] == b'\n';
        let lines: Vec<_> = prev
            .iter()
            .map(|h| {
                let (s, e) = (h.cur_bytes.start.min(b.len()), h.cur_bytes.end.min(b.len()));
                line_start_of(b, s)..if ls(e) && (s < e || ls(s)) {
                    e
                } else {
                    line_end_of(b, e)
                }
            })
            .collect();
        let ovs: Vec<Vec<usize>> = new
            .iter()
            .map(|(r, _)| {
                let f = lines.partition_point(|x| x.end < r.start);
                lines[f..]
                    .iter()
                    .take_while(|x| x.start <= r.end)
                    .enumerate()
                    .filter(|(_, x)| overlaps(x, r))
                    .map(|(i, _)| f + i)
                    .collect()
            })
            .collect();
        for (k, &(_, pair)) in new.iter().enumerate() {
            for &p in &ovs[k] {
                let inh = &mut out[k];
                inh.user_touched |= prev[p].user_touched;
                inh.edit_reported = inh.edit_reported.max(meta[p].edit_reported);
                inh.undo_reported = inh.undo_reported.max(meta[p].undo_reported);
                if let Some(pin) = meta[p].reopen
                    && pin.0 == pair
                    && occ[k].is_none()
                    && taken.insert((pair, pin.1))
                {
                    (occ[k], inh.user_touched, used[p]) =
                        (Some(pin.1), inh.user_touched | pin.2, true);
                }
            }
        }
        for (k, &(_, pair)) in new.iter().enumerate() {
            if occ[k].is_none()
                && let Some(&p) = ovs[k].iter().find(|&&p| {
                    !used[p]
                        && meta[p].pair == Some(pair)
                        && taken.insert((pair, meta[p].occurrence))
                })
            {
                (occ[k], used[p]) = (Some(meta[p].occurrence), true);
            }
        }
        let mut by_pair: HashMap<u64, VecDeque<u64>> = HashMap::new();
        for (p, m) in meta.iter().enumerate() {
            if let (false, Some(pair)) = (used[p], m.pair) {
                by_pair.entry(pair).or_default().push_back(m.occurrence);
            }
        }
        for (k, &(_, pair)) in new.iter().enumerate() {
            if occ[k].is_none()
                && let Some(q) = by_pair.get_mut(&pair)
            {
                occ[k] = std::iter::from_fn(|| q.pop_front()).find(|&o| taken.insert((pair, o)));
            }
        }
    }
    let mut cursor: HashMap<u64, u64> = HashMap::new();
    for (k, &(_, pair)) in new.iter().enumerate() {
        out[k].occurrence = occ[k].unwrap_or_else(|| {
            let o = (cursor.get(&pair).copied().unwrap_or(0)..)
                .find(|&o| taken.insert((pair, o)))
                .unwrap_or_default();
            cursor.insert(pair, o.saturating_add(1));
            o
        });
    }
    out
}
