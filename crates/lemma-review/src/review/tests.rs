//! White-box property and unit tests for `FileReview`'s model, batching, and `diff_dirty` fast-path.

use super::{FileReview, check::check_model, journal::Entry};
use lemma_core::{Origin, TextEdit};
use proptest::prelude::*;
use std::ops::Range;

#[derive(Clone, Debug)]
enum Op {
    Edit(u8, usize, usize, String),
    Recompute,
    Accept(usize),
    Reject(usize),
    Undo,
    Turn,
    SetTurn(u32),
    AcceptTurn(u32),
    RejectTurn(u32),
    AcceptSome(usize),
    RejectSome(usize),
    InBuffer(bool),
    All(u8, &'static str, &'static str),
}
fn op() -> impl Strategy<Value = Op> {
    let txt = prop::sample::select(vec![
        "", "x", "yz", "\n", "a\nb", "é", "\n\n", "∑\n", "\r\n",
    ])
    .prop_map(str::to_owned);
    prop_oneof![
        6 => (0u8..5, any::<usize>(), 0usize..6, txt).prop_map(|(o, a, l, t)| Op::Edit(o, a, l, t)),
        2 => Just(Op::Recompute), 1 => any::<usize>().prop_map(Op::Accept), 1 => any::<usize>().prop_map(Op::Reject),
        1 => Just(Op::Undo), 1 => Just(Op::Turn), 1 => (0u32..3).prop_map(Op::SetTurn),
        1 => (0u32..3).prop_map(Op::AcceptTurn), 1 => (0u32..3).prop_map(Op::RejectTurn),
        1 => (0usize..2).prop_map(Op::AcceptSome), 1 => (0usize..2).prop_map(Op::RejectSome),
        1 => any::<bool>().prop_map(Op::InBuffer),
    ]
}
fn origin_of(n: u8) -> Origin {
    match n {
        0 => Origin::User,
        1 => Origin::History,
        2 => Origin::Review,
        3 => Origin::Reload,
        _ => Origin::Agent { call: 1 },
    }
}
fn apply(r: &mut FileReview, cur: &mut String, e: &TextEdit, o: Origin) {
    r.on_edit(e, o);
    e.apply(cur);
}
fn ed(r: &mut FileReview, cur: &mut String, range: Range<usize>, text: &str, o: Origin) {
    apply(
        r,
        cur,
        &TextEdit {
            range,
            text: text.into(),
        },
        o,
    );
}

fn play(r: &mut FileReview, cur: &mut String, op: &Op) -> Result<(), String> {
    match op {
        Op::Edit(o, at, len, t) => {
            let a = cur.floor_char_boundary(at % (cur.len() + 1));
            ed(
                r,
                cur,
                a..cur.floor_char_boundary(a + len),
                t,
                origin_of(*o),
            );
        }
        Op::All(o, f, t) => {
            for e in crate::str_replace(cur, f, t, true).unwrap_or_default() {
                apply(r, cur, &e, origin_of(*o));
            }
        }
        Op::Recompute => {
            r.recompute(cur);
        }
        Op::Accept(k) if !r.hunks.is_empty() => r
            .accept(r.hunks[k % r.hunks.len()].id, cur)
            .map_err(|e| format!("{e}"))?,
        Op::Reject(k) if !r.hunks.is_empty() => {
            let e = r
                .reject(r.hunks[k % r.hunks.len()].id, cur)
                .map_err(|e| format!("{e}"))?;
            apply(r, cur, &e, Origin::Review);
        }
        Op::Undo => {
            if let Some(crate::UndoAction::Edits(es)) = r.undo_last_review_action(cur) {
                for e in es {
                    apply(r, cur, &e, Origin::Review);
                }
            }
        }
        Op::Turn => r.begin_turn(),
        Op::SetTurn(t) => r.set_turn(*t),
        Op::AcceptTurn(t) => {
            let before = cur.clone();
            r.accept_turn(*t, cur);
            ret_if!(*cur != before || (r.check(cur, 0..r.hunks.len()).is_ok() && r.clusters(*t, cur).iter().any(|c| c.keepable)) => Err(format!("accept_turn({t}) failed")));
        }
        Op::RejectTurn(t) => {
            for e in r.reject_turn(*t, cur) {
                apply(r, cur, &e, Origin::Review);
            }
        }
        Op::AcceptSome(n) => {
            let ids: Vec<_> = r.hunks.iter().skip(*n).step_by(2).map(|h| h.id).collect();
            let k = r.accept_hunks(&ids, cur);
            ret_if!(k != 0 && (k != ids.len() || ids.iter().any(|id| r.hunk(*id).is_some())) => Err("accept_hunks".into()));
        }
        Op::RejectSome(n) => {
            let ids: Vec<_> = r.hunks.iter().skip(*n).step_by(2).map(|h| h.id).collect();
            for e in r.reject_hunks(&ids, cur) {
                apply(r, cur, &e, Origin::Review);
            }
        }
        Op::InBuffer(b) => r.set_in_buffer(*b),
        Op::Accept(_) | Op::Reject(_) => {}
    }
    Ok(())
}

const BASES: &[&str] = &[
    "",
    "a\n",
    "a\nb\nc\n",
    "one\ntwo\nthree\nfour\n",
    "x\ny",
    "é\n∑\r\nz",
];
const WORDS: &[&str] = &["alpha", "$x$", "\\beta", "é∑", "", "a\rb", "x x", "$"];
fn cfg() -> ProptestConfig {
    ProptestConfig::with_cases(
        std::env::var("PROPTEST_CASES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2000),
    )
}
fn long_doc() -> impl Strategy<Value = String> {
    prop::collection::vec(
        (prop::sample::select(WORDS), prop::sample::select(WORDS)),
        8..120,
    )
    .prop_map(|ls| {
        ls.iter()
            .enumerate()
            .map(|(i, (a, b))| format!("l{i} {a} {b}\n"))
            .collect()
    })
}
fn edit_text() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => prop::sample::select(vec!["", "x", "yz", "\n", "a\nb", "é", "\\(", "$"]).prop_map(str::to_owned),
        1 => (1usize..80, 0usize..3).prop_map(|(n, k)| match k { 0 => "word ".repeat(n), 1 => "new line\n".repeat(n / 4 + 1), _ => "∑é".repeat(n) }),
    ]
}
fn all_op() -> impl Strategy<Value = Op> {
    (
        0u8..5,
        prop::sample::select(vec!["$", "x", "\n", "é∑", " "]),
        prop::sample::select(vec!["\\(", "", "yy", "\n\n", "$"]),
    )
        .prop_map(|(o, f, t)| Op::All(o, f, t))
}
fn wide_op() -> impl Strategy<Value = Op> {
    prop_oneof![8 => op(), 2 => (0u8..5, any::<usize>(), 0usize..600, edit_text()).prop_map(|(o, a, l, t)| Op::Edit(o, a, l, t)), 1 => all_op()]
}
#[derive(Clone, Debug)]
enum Action {
    Spread(Vec<(usize, usize, String)>),
    All(&'static str, &'static str),
}
fn action() -> impl Strategy<Value = Action> {
    let gap = prop_oneof![0usize..4, 0usize..300, 0usize..1500];
    let len = prop_oneof![0usize..4, 0usize..40, 0usize..700];
    prop_oneof![
        3 => prop::collection::vec((gap, len, edit_text()), 2..24).prop_map(Action::Spread),
        1 => (prop::sample::select(vec!["$", "x", "\n", "l1", " ", "é∑"]), prop::sample::select(vec!["\\(", "", "zz", "\n", "$$"])).prop_map(|(f, t)| Action::All(f, t)),
    ]
}
fn state(r: &FileReview) -> (String, Vec<(u64, u64)>) {
    let mut r = r.clone();
    r.hunks.iter_mut().for_each(|h| h.words.clear());
    r.meta.iter_mut().for_each(|m| m.exact_words = false);
    r.diff_dirty = false;
    let mut hints: Vec<_> = r.free_hints.drain().collect();
    hints.sort_unstable();
    (format!("{r:?}"), hints)
}

proptest! {
    #![proptest_config(cfg())]

    #[test]
    fn model_stays_exact(base in prop::sample::select(BASES), ops in prop::collection::vec(op(), 1..40)) {
        let (mut r, mut cur) = (FileReview::new(base.to_owned()), base.to_owned());
        for o in &ops {
            play(&mut r, &mut cur, o).map_err(TestCaseError::fail)?;
            check_model(&r, &cur).map_err(TestCaseError::fail)?;
        }
        r.recompute(&cur);
        check_model(&r, &cur).map_err(TestCaseError::fail)?;
        let (mut rej, mut copy) = (cur.clone(), r.clone());
        lemma_core::apply_all(&mut rej, &copy.reject_all(&cur));
        prop_assert_eq!(rej, r.baseline.as_str());
        r.accept_all(&cur);
        prop_assert!(r.baseline.as_str() == cur && r.is_clean());
    }

    #[test]
    fn on_edits_is_on_edit(base in long_doc(), hist in prop::collection::vec(wide_op(), 0..16), act in action(), o in 0u8..5) {
        let (mut r, mut cur) = (FileReview::new(base.clone()), base);
        for op in &hist { play(&mut r, &mut cur, op).map_err(TestCaseError::fail)?; }
        let edits = match &act {
            Action::Spread(sp) => {
                let (mut pos, mut es) = (cur.len(), vec![]);
                for (g, l, t) in sp {
                    let b = cur.floor_char_boundary(pos.saturating_sub(*g));
                    let a = cur.floor_char_boundary(b.saturating_sub(*l));
                    es.push(TextEdit { range: a..b, text: t.clone() });
                    pos = a;
                }
                es
            }
            Action::All(f, t) => crate::str_replace(&cur, f, t, true).unwrap_or_default(),
        };
        let (orig, mut one) = (origin_of(o), r.clone());
        edits.iter().for_each(|e| { one.on_edit(e, orig); });
        r.on_edits(&edits, orig);
        prop_assert!(r.batch.is_none() && state(&r) == state(&one));
        lemma_core::apply_all(&mut cur, &edits);
        check_model(&r, &cur).map_err(TestCaseError::fail)?;
    }

    #[test]
    fn unaccept_batch_is_each(
        base in long_doc(), hist in prop::collection::vec(wide_op(), 0..16), some in prop::option::of(0usize..2),
        later in prop::collection::vec(prop_oneof![4 => (0u8..5, any::<usize>(), prop_oneof![0usize..6, 0usize..600], edit_text()).prop_map(|(o, a, l, t)| Op::Edit(o, a, l, t)), 1 => all_op(), 1 => Just(Op::Recompute)], 0..4),
    ) {
        let (mut r, mut cur) = (FileReview::new(base.clone()), base);
        hist.iter().for_each(|o| { let _ = play(&mut r, &mut cur, o); });
        r.recompute(&cur);
        match some { Some(n) => { let _ = play(&mut r, &mut cur, &Op::AcceptSome(n)); } None => r.accept_all(&cur) }
        later.iter().for_each(|o| { let _ = play(&mut r, &mut cur, o); });
        let Some(Entry::Accept(regs)) = r.journal.pop() else { return Ok(()) };
        let mut sorted = regs.clone();
        sorted.sort_by_key(|x| std::cmp::Reverse(x.cur.start));
        let mut one = r.clone();
        prop_assert_eq!(r.unaccept(regs, &cur), one.unaccept_each(sorted, &cur));
        prop_assert!(r.batch.is_none() && state(&r) == state(&one));
        check_model(&r, &cur).map_err(TestCaseError::fail)?;
        r.recompute(&cur);
        one.recompute(&cur);
        prop_assert_eq!(state(&r), state(&one));
    }

    #[test]
    fn accept_many_is_each(base in long_doc(), hist in prop::collection::vec(wide_op(), 0..16), rec in any::<bool>(), dec in 0usize..4, turn in any::<prop::sample::Index>()) {
        let (mut r, mut cur) = (FileReview::new(base.clone()), base);
        hist.iter().for_each(|o| { let _ = play(&mut r, &mut cur, o); });
        if rec { r.recompute(&cur); }
        if r.check(&cur, 0..r.hunks.len()).is_err() { return Ok(()); }
        let picked: Vec<usize> = match dec {
            0 => (0..r.hunks.len()).collect(),
            1 | 2 => (dec - 1..r.hunks.len()).step_by(2).collect(),
            _ => {
                let mut ts: Vec<u32> = r.hunks.iter().filter(|h| h.turns.len() == 1).map(|h| h.turns[0]).collect();
                ts.sort_unstable();
                ts.dedup();
                let Some(&t) = ts.get(turn.index(ts.len().max(1))) else { return Ok(()) };
                let mut p: Vec<usize> = r.clusters(t, &cur).into_iter().filter(|c| c.keepable).flat_map(|c| c.hunks).collect();
                p.sort_unstable();
                p
            }
        };
        if picked.is_empty() { return Ok(()); }
        let mut one = r.clone();
        r.accept_many(&picked, &cur);
        let (mut regs, mut evs) = (vec![], vec![]);
        for &k in picked.iter().rev() { let (rg, ev) = one.accept_at(k); regs.push(rg); evs.push(ev); }
        evs.reverse();
        one.events.extend(evs);
        one.journal.push(Entry::Accept(regs));
        prop_assert_eq!(state(&r), state(&one));
        check_model(&r, &cur).map_err(TestCaseError::fail)?;
        r.recompute(&cur);
        one.recompute(&cur);
        prop_assert_eq!(state(&r), state(&one));
        prop_assert_eq!(r.undo_last_review_action(&cur), one.undo_last_review_action(&cur));
        prop_assert_eq!(state(&r), state(&one));
        check_model(&r, &cur).map_err(TestCaseError::fail)?;
    }
}

#[test]
fn unit_regressions_and_diff_dirty() {
    const A: Origin = Origin::Agent { call: 1 };
    const U: Origin = Origin::User;
    const H: Origin = Origin::History;
    let new = |s: &str| (FileReview::new(s.into()), s.to_owned());

    let (mut r, mut cur) = new("a\nb\nc\nd\n");
    ed(&mut r, &mut cur, 4..4, "X\n", A);
    ed(&mut r, &mut cur, 0..0, "0\n", U);
    assert_eq!(
        (&r.hunks[0].cur_lines, &r.hunks[0].base_lines),
        (&(3..4), &(3..3))
    );
    ed(&mut r, &mut cur, 7..7, "Y", U);
    check_model(&r, &cur).unwrap();
    assert!(r.hunks[0].user_touched);

    for pad in 0..4 {
        let base = format!("{}{}abc\n", "é".repeat(200), "a".repeat(pad));
        let (mut r, mut cur) = new(&base);
        let end = cur.len() - 1;
        ed(&mut r, &mut cur, end..end, "X", A);
        ed(&mut r, &mut cur, end - 3..end - 2, "", A);
        r.recompute(&cur);
        check_model(&r, &cur).unwrap();
        assert_eq!(r.hunks.len(), 1);
    }

    let mk = || {
        let (mut r, mut cur) = new("a\nb\nc\nd\n");
        for (a, t) in [(0, "A"), (2, "Z"), (6, "C")] {
            ed(&mut r, &mut cur, a..a, t, A);
        }
        r.recompute(&cur);
        let at = r.hunks[1].cur_bytes.start;
        r.unknown.add(0, at..at);
        (r, cur)
    };
    let (mut r, cur) = mk();
    r.accept_turn(0, &cur);
    assert!(r.hunks.len() == 1 && r.clusters(0, &cur).iter().all(|c| !c.keepable));
    let (mut r, mut cur) = mk();
    let e = r.reject(r.hunks[0].id, &cur).unwrap();
    let prop = cur[e.range.clone()].to_owned();
    apply(&mut r, &mut cur, &e, Origin::Review);
    r.recompute(&cur);
    ed(
        &mut r,
        &mut cur,
        e.range.start..e.range.start + e.text.len(),
        "",
        H,
    );
    ed(&mut r, &mut cur, e.range.start..e.range.start, &prop, H);
    r.recompute(&cur);
    assert_eq!(r.hunks.len(), 2);
    apply(&mut r, &mut cur, &e, H);
    r.recompute(&cur);
    assert!(r.hunks.len() == 1 && r.clusters(0, &cur).iter().all(|c| !c.keepable));

    let (mut r, mut cur) =
        new("a\nlet x = alpha + 1;\nb\nlet y = gamma + 2;\nc\nlet z = delta + 3;\nd\n");
    for (f, t) in [("delta", "omega"), ("gamma", "theta"), ("alpha", "beta")] {
        let at = cur.find(f).unwrap();
        ed(&mut r, &mut cur, at..at + f.len(), t, A);
    }
    r.recompute(&cur);
    let refined: Vec<_> = r.hunks.iter().map(|h| h.words.clone()).collect();
    let mk_w = vec![crate::WordSpan {
        side: crate::Side::New,
        line: 0,
        bytes: 0..1,
    }];
    r.hunks.iter_mut().for_each(|h| h.words = mk_w.clone());
    r.meta[1].exact_words = false;
    ed(&mut r, &mut cur, 0..0, "typed ", U);
    let at = cur.find("omega").unwrap();
    ed(&mut r, &mut cur, at..at, "big ", A);
    r.recompute(&cur);
    assert!(r.hunks[0].words == mk_w && r.hunks[1].words == refined[1] && r.hunks[2].words != mk_w);

    let (mut r, mut cur) = new("a\nb\nc\nd");
    ed(&mut r, &mut cur, 2..3, "B", A);
    assert!(r.needs_recompute());
    r.recompute(&cur);
    assert!(!r.needs_recompute());
    ed(&mut r, &mut cur, 6..6, "x", U);
    assert!(!r.needs_recompute() && r.recompute(&cur).is_empty());
    check_model(&r, &cur).unwrap();

    let (mut r, mut cur) = new("a\nb");
    ed(&mut r, &mut cur, 2..3, "X", A);
    r.recompute(&cur);
    ed(&mut r, &mut cur, 3..3, "z", U);
    assert!(r.needs_recompute());
    r.recompute(&cur);
    assert_eq!(r.hunks[0].old_text, "bz");
    check_model(&r, &cur).unwrap();
}
