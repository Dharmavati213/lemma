//! Performance tests (ARCHITECTURE §7, §10.7). Run with
//! `cargo test --release -p lemma-review -- --ignored perf`.
//!
//! They read `tests/fixtures/large.tex` (60k lines) and, when `LEMMA_PERF_CORPUS` names a
//! directory, every `.tex` file in it.

use lemma_core::{Origin, TextEdit, apply_all};
use lemma_review::{FileReview, str_replace};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn large() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/large.tex");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn corpus() -> Vec<(PathBuf, String)> {
    let Some(dir) = std::env::var_os("LEMMA_PERF_CORPUS") else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "tex"))
        .filter_map(|p| std::fs::read_to_string(&p).ok().map(|t| (p, t)))
        .collect()
}

/// Median, minimum and maximum of `runs` timings of `f`.
fn measure(runs: usize, mut f: impl FnMut()) -> (Duration, Duration, Duration) {
    let mut times: Vec<Duration> = (0..runs)
        .map(|_| {
            let t = Instant::now();
            f();
            t.elapsed()
        })
        .collect();
    times.sort();
    (times[runs / 2], times[0], times[runs - 1])
}

/// `text` with the middle line changed by the agent: a review with that one hunk.
fn one_hunk_review(text: &str) -> (FileReview, String) {
    let mut review = FileReview::new(text.to_owned());
    let mut current = text.to_owned();
    let middle = text.len() / 2;
    let at = text[..middle].rfind('\n').map_or(0, |i| i + 1);
    let e = TextEdit::insert(at, "% agent was here ");
    review.on_edit(&e, Origin::Agent { call: 1 });
    e.apply(&mut current);
    (review, current)
}

#[test]
#[ignore = "performance test; run in release with --ignored perf"]
fn perf_recompute_one_hunk() {
    let mut inputs = vec![(PathBuf::from("large.tex"), large())];
    inputs.extend(corpus());
    for (path, text) in inputs {
        let (mut review, current) = one_hunk_review(&text);
        let (median, min, max) = measure(25, || {
            review.recompute(&current);
        });
        assert_eq!(review.hunks().len(), 1);
        assert!(!review.hunks()[0].words.is_empty());
        eprintln!(
            "perf_recompute_one_hunk {} ({} lines): median {median:?}, min {min:?}, max {max:?}",
            path.display(),
            text.lines().count()
        );
        assert!(
            median < Duration::from_millis(2),
            "{}: {median:?}",
            path.display()
        );
    }
}

#[test]
#[ignore = "performance test; run in release with --ignored perf"]
fn perf_recompute_281_hunks() {
    // 7023 lines with every 25th line changed, as in the research benchmark.
    let base: String = large().split_inclusive('\n').take(7023).collect();
    let current: String = base
        .split_inclusive('\n')
        .enumerate()
        .map(|(i, line)| {
            if i % 25 == 0 && i / 25 < 281 {
                line.replacen("with", "WITH", 1)
                    .replace('\n', " % edited\n")
            } else {
                line.to_owned()
            }
        })
        .collect();
    let mut review = FileReview::new(base.clone());
    let e = TextEdit {
        range: 0..base.len(),
        text: current.clone(),
    };
    review.on_edit(&e, Origin::Reload);
    let (median, min, max) = measure(15, || {
        review.recompute(&current);
    });
    assert_eq!(
        review.hunks().len(),
        281,
        "the 8 ms timeout coarsened the diff"
    );
    eprintln!("perf_recompute_281_hunks (7023 lines): median {median:?}, min {min:?}, max {max:?}");
    assert!(median < Duration::from_millis(8), "{median:?}");
}

#[test]
#[ignore = "performance test; run in release with --ignored perf"]
fn perf_on_edit_keystroke() {
    // Typing outside the hunk folds into the 2.2 MB baseline; inside it grows the hunk.
    let text = large();
    let (mut review, mut current) = one_hunk_review(&text);
    review.recompute(&current);
    let hunk = review.hunks()[0].cur_bytes.clone();
    let mut times = Vec::new();
    for i in 0..2000 {
        let at = if i % 2 == 0 {
            100 + i
        } else {
            hunk.start + 2 + i
        };
        let e = TextEdit::insert(at, "x");
        let t = Instant::now();
        review.on_edit(&e, Origin::User);
        times.push(t.elapsed());
        e.apply(&mut current);
    }
    times.sort();
    let (median, p99) = (times[times.len() / 2], times[times.len() * 99 / 100]);
    eprintln!("perf_on_edit_keystroke (large.tex): median {median:?}, p99 {p99:?}");
    let t = Instant::now();
    review.recompute(&current);
    eprintln!("  recompute after typing: {:?}", t.elapsed());
    assert_eq!(review.hunks().len(), 1);
    assert!(p99 < Duration::from_millis(2), "{p99:?}");
}

/// `lines` lines with four `$` each, between lines without one (so that each changed line is a
/// hunk of its own).
fn dollars(lines: usize) -> String {
    (0..lines)
        .map(|i| format!("Line {i}: let $x_{i}$ and $y$ be given.\nPlain {i}.\n"))
        .collect()
}

/// Feeds `edits` (one replace_all) to `review` at once and applies them to `text`; returns how
/// long the review took.
fn feed(review: &mut FileReview, text: &mut String, edits: &[TextEdit]) -> Duration {
    let t = Instant::now();
    review.on_edits(edits, Origin::Agent { call: 1 });
    let took = t.elapsed();
    apply_all(text, edits);
    took
}

/// A review holding the hunks of a replace_all of `$` over `lines` lines, recomputed.
fn replaced_once(lines: usize) -> (FileReview, String) {
    let mut text = dollars(lines);
    let mut review = FileReview::new(text.clone());
    review.set_turn(1);
    let edits = str_replace(&text, "$", "\\(", true).unwrap();
    feed(&mut review, &mut text, &edits);
    review.recompute(&text);
    (review, text)
}

#[test]
#[ignore = "performance test; run in release with --ignored perf"]
fn perf_on_edits_replace_all() {
    // A fresh review, 10k and 20k matches: linear.
    let mut took = Vec::new();
    for lines in [2500, 5000] {
        let mut text = dollars(lines);
        let mut review = FileReview::new(text.clone());
        review.set_turn(1);
        let edits = str_replace(&text, "$", "\\(", true).unwrap();
        let t = feed(&mut review, &mut text, &edits);
        eprintln!("perf_on_edits_replace_all: {} matches: {t:?}", edits.len());
        took.push(t);
    }
    assert!(took[1] < Duration::from_millis(500), "{:?}", took[1]);
    assert!(took[1] < took[0] * 6, "not linear: {took:?}");

    // Over the 5000 hunks of a first replace_all (the growth of the hunks below an edit).
    let (mut review, mut text) = replaced_once(5000);
    let edits = str_replace(&text, "Line", "Row", true).unwrap();
    let t = feed(&mut review, &mut text, &edits);
    eprintln!(
        "  {} matches over {} hunks: {t:?}",
        edits.len(),
        review.hunks().len()
    );
    assert!(t < Duration::from_millis(500), "{t:?}");

    // After Accept all of 5000 hunks (a journal entry of 5000 regions).
    let (mut review, mut text) = replaced_once(5000);
    review.accept_all(&text);
    review.recompute(&text);
    let edits = str_replace(&text, "\\(", "$", true).unwrap();
    let t = feed(&mut review, &mut text, &edits);
    eprintln!(
        "  {} matches after accepting 5000 hunks: {t:?}",
        edits.len()
    );
    assert!(t < Duration::from_millis(500), "{t:?}");

    // After Reject all of 5000 hunks the records keep every reject of that decision; each edit
    // meets only those next to it (it went through all of them: 1.06 s).
    let (mut review, mut text) = replaced_once(5000);
    let rejects = review.reject_all(&text);
    review.on_edits(&rejects, Origin::Review);
    apply_all(&mut text, &rejects);
    review.recompute(&text);
    let edits = str_replace(&text, "$", "\\[", true).unwrap();
    let t = feed(&mut review, &mut text, &edits);
    eprintln!(
        "  {} matches after rejecting 5000 hunks: {t:?}",
        edits.len()
    );
    assert!(t < Duration::from_millis(500), "{t:?}");
}

/// The buffer's undo of a replace_all of 5000 matches, as an open buffer reports it (a deletion
/// and an insertion each: 10 000 changes, each recognized by its record), and its redo, each with
/// its recompute: ≤ 1 s each, and every hunk back after the redo (with the records of the last
/// 512 changes only, the redo put most of them into the baseline). The changes reach the review
/// one by one, as the buffer's do, each moving the hunks, segments and attribution after it:
/// twice the matches take about four times as long.
#[test]
#[ignore = "performance test; run in release with --ignored perf"]
fn perf_undo_and_redo_of_a_replace_all() {
    let mut text = dollars(1250);
    let base = text.clone();
    let mut review = FileReview::new(text.clone());
    review.set_turn(1);
    let changes: Vec<TextEdit> = str_replace(&text, "$", "\\(", true)
        .unwrap()
        .iter()
        .flat_map(|e| {
            [
                TextEdit::delete(e.range.clone()),
                TextEdit::insert(e.range.start, &e.text),
            ]
        })
        .collect();
    let removed: Vec<String> = changes
        .iter()
        .map(|e| text[e.range.clone()].to_owned())
        .collect();
    feed(&mut review, &mut text, &changes);
    review.recompute(&text);
    let hunks = review.hunks().len();

    // Undo: the inverse of each change, the last one first.
    let t = Instant::now();
    for (e, removed) in changes.iter().zip(&removed).rev() {
        let inverse = TextEdit {
            range: e.range.start..e.range.start + e.text.len(),
            text: removed.clone(),
        };
        review.on_edit(&inverse, Origin::History);
        inverse.apply(&mut text);
    }
    review.recompute(&text);
    let undo = t.elapsed();
    assert_eq!(text, base);
    assert!(review.hunks().is_empty());

    let t = Instant::now();
    for e in &changes {
        review.on_edit(e, Origin::History);
        e.apply(&mut text);
    }
    review.recompute(&text);
    let redo = t.elapsed();
    assert_eq!(review.baseline(), base);
    assert_eq!(review.hunks().len(), hunks);
    eprintln!(
        "perf_undo_and_redo_of_a_replace_all: {} changes over {hunks} hunks: undo {undo:?}, redo {redo:?}",
        changes.len()
    );
    assert!(undo < Duration::from_secs(1), "{undo:?}");
    assert!(redo < Duration::from_secs(1), "{redo:?}");
}

/// 10 000 lines with three formulas on every `every`-th line, between plain ones: each such
/// line is a hunk of its own after a replace_all of `$` (every other line), or they all make one.
fn formulas(every: usize) -> String {
    (0..10_000)
        .map(|i| {
            if i % every == 0 {
                format!("line {i} has $a$ and $b$ and $c$ in it\n")
            } else {
                format!("plain line {i}\n")
            }
        })
        .collect()
}

/// Where line `k` of `text` ends (before its newline).
fn line_end(text: &str, k: usize) -> usize {
    text.match_indices('\n')
        .nth(k)
        .map_or(text.len(), |(i, _)| i)
}

/// A keystroke far from the edit before, with the newest turn's last 32 768 records
/// (`MAX_TURN_RECORDS`) held: those of a replace_all of `$` in a 10 000-line file, fed as an
/// open buffer reports it (a deletion and an insertion per match). With a hunk per changed
/// line (30 000 matches) and with all of them in one hunk (60 000): `on_edit` ≤ 2 ms median,
/// and what the records add to it (against the same review without them) ≤ 0.2 ms. Measured
/// 45–60 µs and 0.33–0.5 ms, the records' part within the noise; 10–12 ms and 11–14 ms while
/// each such keystroke converted the ends of the records between it and the edit before, one
/// by one.
#[test]
#[ignore = "performance test; run in release with --ignored perf"]
fn perf_keystroke_after_a_jump_with_turn_records() {
    for (layout, every) in [("a hunk per line", 2), ("one hunk", 1)] {
        let mut text = formulas(every);
        let mut review = FileReview::new(text.clone());
        review.set_turn(1);
        let changes: Vec<TextEdit> = str_replace(&text, "$", "\\(", true)
            .unwrap()
            .iter()
            .flat_map(|e| {
                [
                    TextEdit::delete(e.range.clone()),
                    TextEdit::insert(e.range.start, &e.text),
                ]
            })
            .collect();
        feed(&mut review, &mut text, &changes);
        review.recompute(&text);
        assert_eq!(review.held_records().0, 1 << 15, "{layout}");
        let hunks = review.hunks().len();
        let mut bare = review.clone();
        bare.set_in_buffer(false);
        assert_eq!(bare.held_records().0, 0);
        // The last line, below the records (the agent's last change is at the top), the
        // second, above all of them, and the middle one, among them. Each key goes to both
        // reviews in turn, so that the load on the machine weighs on both alike, and to each
        // first every other time (the second finds the caches warmer).
        let (mut with, mut without) = (Vec::new(), Vec::new());
        for (i, line) in [9_999, 1, 5_001].repeat(8).into_iter().enumerate() {
            let e = TextEdit::insert(line_end(&text, line), "x");
            let mut both = [(&mut review, &mut with), (&mut bare, &mut without)];
            if i % 2 == 1 {
                both.reverse();
            }
            for (review, times) in both {
                let t = Instant::now();
                review.on_edit(&e, Origin::User);
                times.push(t.elapsed());
            }
            e.apply(&mut text);
        }
        with.sort();
        without.sort();
        let (median, max) = (with[with.len() / 2], with[with.len() - 1]);
        let bare_median = without[without.len() / 2];
        let records = median.saturating_sub(bare_median);
        eprintln!(
            "perf_keystroke_after_a_jump_with_turn_records ({layout}, {} changes, {hunks} hunks): \
             median {median:?}, max {max:?}; without the records median {bare_median:?}",
            changes.len(),
        );
        assert!(median < Duration::from_millis(2), "{layout}: {median:?}");
        assert!(
            records < Duration::from_micros(200),
            "{layout}: the records add {records:?}"
        );
    }
}

/// Alt+U of an Accept all of 5000 hunks puts them back at once: ≤ 100 ms (one by one, each
/// went in front of those put back before it, 0.27 s; 20 000 hunks took seconds).
#[test]
#[ignore = "performance test; run in release with --ignored perf"]
fn perf_unaccept_accept_all() {
    let (mut review, text) = replaced_once(5000);
    let hunks = review.hunks().len();
    review.accept_all(&text);
    review.recompute(&text);
    let t = Instant::now();
    let undone = review.undo_last_review_action(&text);
    let took = t.elapsed();
    assert!(matches!(undone, Some(lemma_review::UndoAction::Unaccepted)));
    assert_eq!(review.hunks().len(), hunks);
    eprintln!("perf_unaccept_accept_all: {hunks} hunks: {took:?}");
    assert!(took < Duration::from_millis(100), "{took:?}");
}

/// `large.tex` with the first of every `every` lines changed by the agent of turn 1, not
/// recomputed yet: a hunk for each (5001 with `every` 12, 20 001 with 3).
fn large_with_hunks(every: usize) -> (FileReview, String) {
    let mut text = large();
    let mut starts = vec![0];
    starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
    starts.retain(|&s| s < text.len());
    let edits: Vec<TextEdit> = starts
        .iter()
        .step_by(every)
        .rev()
        .map(|&s| TextEdit::insert(s, "% x "))
        .collect();
    let mut review = FileReview::new(text.clone());
    review.set_turn(1);
    feed(&mut review, &mut text, &edits);
    (review, text)
}

/// The median and maximum of five runs of `decide` on copies of `review`, the copies not counted.
fn decision_times(review: &FileReview, decide: impl Fn(&mut FileReview)) -> (Duration, Duration) {
    let mut times: Vec<Duration> = (0..5)
        .map(|_| {
            let mut copy = review.clone();
            let t = Instant::now();
            decide(&mut copy);
            t.elapsed()
        })
        .collect();
    times.sort();
    (times[2], times[4])
}

/// Accept all, and Keep Turn of the turn that made every hunk, build the new baseline in one
/// pass: with 5001 hunks in `large.tex` ≤ 50 ms, with 20 001 ≤ 200 ms (measured 7–21 and
/// 35–54 ms, about what Reject all takes; 0.12–0.19 s and 0.50–0.67 s while each accept moved
/// the baseline after it). An accept of every other hunk is printed: taking each out of the hunk
/// list still moves those left after it.
#[test]
#[ignore = "performance test; run in release with --ignored perf"]
fn perf_accept_all_large_tex() {
    for (every, budget) in [(12, 50), (3, 200)] {
        let (mut review, text) = large_with_hunks(every);
        review.recompute(&text);
        let hunks = review.hunks().len();
        let (all, all_max) = decision_times(&review, |r| r.accept_all(&text));
        let (turn, turn_max) = decision_times(&review, |r| {
            r.accept_turn(1, &text);
        });
        let (reject, reject_max) = decision_times(&review, |r| {
            r.reject_all(&text);
        });
        let half: Vec<_> = review.hunks().iter().step_by(2).map(|h| h.id).collect();
        let (some, some_max) = decision_times(&review, |r| {
            r.accept_hunks(&half, &text);
        });
        let mut accepted = review.clone();
        accepted.accept_all(&text);
        assert_eq!(accepted.baseline(), text);
        eprintln!(
            "perf_accept_all_large_tex ({hunks} hunks): accept_all median {all:?} (max \
             {all_max:?}), accept_turn {turn:?} (max {turn_max:?}); reject_all {reject:?} (max \
             {reject_max:?}); accept_hunks of every other one {some:?} (max {some_max:?})"
        );
        let budget = Duration::from_millis(budget);
        assert!(all < budget, "accept_all of {hunks} hunks: {all:?}");
        assert!(turn < budget, "accept_turn of {hunks} hunks: {turn:?}");
    }
}

/// The recompute after a keystroke outside the hunks of `large.tex`, with 5001 and 20 001 hunks:
/// their texts are unchanged, so they keep their word spans, and it takes at most 80% of a
/// recompute that refines them all (a new review of the same edits, timed in turn with it) and
/// ≤ 0.25 s. Measured 18–31 ms and 55–88 ms; 37–52 ms and 115–171 ms while every recompute
/// refined every hunk's spans.
#[test]
#[ignore = "performance test; run in release with --ignored perf"]
fn perf_recompute_keeps_word_spans_large_tex() {
    for every in [12, 3] {
        let (mut review, mut text) = large_with_hunks(every);
        // Until every hunk's spans were refined in time.
        for _ in 0..3 {
            review.recompute(&text);
        }
        let hunks = review.hunks().len();
        let words: usize = review.hunks().iter().map(|h| h.words.len()).sum();
        let (mut kept, mut refined) = (Vec::new(), Vec::new());
        for i in 0..5 {
            let (mut fresh, fresh_text) = large_with_hunks(every);
            let t = Instant::now();
            fresh.recompute(&fresh_text);
            refined.push(t.elapsed());
            // At the end of the second line, between the first two hunks.
            let e = TextEdit::insert(line_end(&text, 1), ["y", "z"][i % 2]);
            review.on_edit(&e, Origin::User);
            e.apply(&mut text);
            let t = Instant::now();
            review.recompute(&text);
            kept.push(t.elapsed());
            assert_eq!(review.hunks().len(), hunks);
        }
        assert_eq!(
            review.hunks().iter().map(|h| h.words.len()).sum::<usize>(),
            words
        );
        kept.sort();
        refined.sort();
        let (median, max, all) = (kept[2], kept[4], refined[2]);
        eprintln!(
            "perf_recompute_keeps_word_spans_large_tex ({hunks} hunks, {words} word spans): \
             median {median:?} (max {max:?}); refining every hunk's spans {all:?}"
        );
        assert!(median < all.mul_f64(0.8), "{median:?} against {all:?}");
        assert!(median < Duration::from_millis(250), "{median:?}");
    }
}
