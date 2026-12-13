//! Scenario tests of `FileReview` through its public API.

mod common;

use common::Session;
use lemma_core::{Origin, TextEdit, apply_all, fnv1a64};
use lemma_review::{
    EditClass, FileReview, HunkId, ReviewError, ReviewEvent, Side, UndoAction, WordSpan,
    str_replace,
};
use std::path::Path;
use std::time::{Duration, Instant};

const DOC: &str = "\\section{Intro}\nLet $x$ be a point.\nThen $f(x)=0$.\n\\end{document}\n";

fn hunk_id(old: &str, new: &str, occurrence: u64) -> HunkId {
    HunkId(fnv1a64(&[
        old.as_bytes(),
        new.as_bytes(),
        &occurrence.to_le_bytes(),
    ]))
}

// ---- hunk shapes -------------------------------------------------------------------------------

#[test]
fn pure_insertion_in_the_middle() {
    let mut s = Session::new(DOC);
    s.agent_replace("Then", "Hence\nThen");
    s.check();
    let [h] = s.hunks() else {
        panic!("{:?}", s.hunks())
    };
    assert_eq!(h.base_lines, 2..2);
    assert_eq!(h.cur_lines, 2..3);
    assert_eq!(h.old_text, "");
    assert_eq!(&s.text[h.cur_bytes.clone()], "Hence\n");
    assert_eq!(h.base_bytes, 36..36);
    assert_eq!(h.id, hunk_id("", "Hence\n", 0));
    assert!(h.words.is_empty());
}

#[test]
fn pure_insertion_at_start_and_eof() {
    let mut s = Session::new("a\nb\n");
    s.agent_write("top\na\nb\nend\n");
    s.check();
    let hs = s.hunks();
    assert_eq!(hs.len(), 2);
    assert_eq!(
        (hs[0].base_lines.clone(), hs[0].cur_lines.clone()),
        (0..0, 0..1)
    );
    assert_eq!(
        (hs[1].base_lines.clone(), hs[1].cur_lines.clone()),
        (2..2, 3..4)
    );
    assert_eq!(hs[1].cur_bytes, 8..12);
}

#[test]
fn pure_deletion_at_start_middle_and_eof() {
    for (old, line) in [("a\n", 0), ("b\n", 1), ("c\n", 2)] {
        let mut s = Session::new("a\nb\nc\n");
        s.agent_replace(old, "");
        s.check();
        let [h] = s.hunks() else {
            panic!("{:?}", s.hunks())
        };
        assert_eq!(h.base_lines, line..line + 1);
        assert_eq!(h.cur_lines, line..line, "anchored at the line after");
        assert!(h.cur_bytes.is_empty());
        assert_eq!(h.old_text, old);
        assert_eq!(s.review.hunk_at_line(line).map(|h| h.id), Some(h.id));
        assert_eq!(s.rejected_text(), "a\nb\nc\n");
    }
}

#[test]
fn file_without_trailing_newline() {
    // Changing the last line.
    let mut s = Session::new("a\nb");
    s.agent_replace("b", "c");
    s.check();
    let [h] = s.hunks() else { panic!() };
    assert_eq!(
        (h.old_text.as_str(), &s.text[h.cur_bytes.clone()]),
        ("b", "c")
    );
    assert_eq!((h.base_lines.clone(), h.cur_lines.clone()), (1..2, 1..2));

    // Appending a line after a last line without newline changes that line too.
    let mut s = Session::new("a\nb");
    s.agent_replace("b", "b\nc");
    s.check();
    let [h] = s.hunks() else { panic!() };
    assert_eq!(
        (h.old_text.as_str(), &s.text[h.cur_bytes.clone()]),
        ("b", "b\nc")
    );
    assert_eq!(h.cur_lines, 1..3);

    // Deleting the last line (and the newline before it).
    let mut s = Session::new("a\nb");
    s.agent_replace("\nb", "");
    s.check();
    let [h] = s.hunks() else { panic!() };
    assert_eq!(
        (h.old_text.as_str(), &s.text[h.cur_bytes.clone()]),
        ("a\nb", "a")
    );
    assert_eq!(s.rejected_text(), "a\nb");

    // Adding the final newline.
    let mut s = Session::new("a\nb");
    s.agent_write("a\nb\n");
    let [h] = s.hunks() else { panic!() };
    assert_eq!(
        (h.old_text.as_str(), &s.text[h.cur_bytes.clone()]),
        ("b", "b\n")
    );
}

#[test]
fn deletion_at_eof_without_trailing_newline_left() {
    let mut s = Session::new("a\nb\nc");
    s.agent_replace("c", "");
    s.check();
    let [h] = s.hunks() else { panic!() };
    assert_eq!(h.old_text, "c");
    assert_eq!(h.cur_lines, 2..2);
    assert_eq!(h.cur_bytes, 4..4);
    assert_eq!(s.review.hunk_at_line(2).map(|h| h.id), Some(h.id));
}

#[test]
fn whole_file_replace() {
    let mut s = Session::new("one\ntwo\n");
    s.agent_write("uno\ndos\ntres\n");
    s.check();
    let [h] = s.hunks() else { panic!() };
    assert_eq!((h.base_lines.clone(), h.cur_lines.clone()), (0..2, 0..3));
    assert_eq!(h.base_bytes, 0..8);
    assert_eq!(h.cur_bytes, 0..s.text.len());
    s.accept(h.id);
    assert!(s.review.is_clean());
    assert_eq!(s.review.baseline(), "uno\ndos\ntres\n");
}

#[test]
fn empty_baseline_new_file() {
    let mut s = Session::new("");
    s.edit(
        &TextEdit::insert(0, "\\documentclass{article}\n"),
        Origin::Agent { call: 7 },
    );
    s.recompute();
    s.check();
    let [h] = s.hunks() else { panic!() };
    assert_eq!((h.base_lines.clone(), h.cur_lines.clone()), (0..0, 0..1));
    assert_eq!(h.base_bytes, 0..0);
    let edits = s.review.reject_all(&s.text);
    assert_eq!(edits, [TextEdit::delete(0..24)]);
}

#[test]
fn adjacent_changes_are_separate_hunks_when_a_line_separates_them() {
    let mut s = Session::new("1\n2\n3\n4\n5\n");
    s.agent_write("1\nB\n3\nD\n5\n");
    s.check();
    assert_eq!(s.hunks().len(), 2);
    s.agent_write("1\nB\nC\nD\n5\n");
    s.check();
    let [h] = s.hunks() else {
        panic!("{:?}", s.hunks())
    };
    assert_eq!(h.base_lines, 1..4);
}

#[test]
fn crlf_is_content() {
    let mut s = Session::new("a\r\nb\r\nc\r\n");
    s.agent_replace("b", "B");
    s.check();
    let [h] = s.hunks() else { panic!() };
    assert_eq!(h.old_text, "b\r\n");
    assert_eq!(h.cur_lines, 1..2);
    assert_eq!(h.cur_bytes, 3..6);
    // A lone '\r' does not end a line.
    let mut s = Session::new("x\ry\nz\n");
    s.agent_replace("y", "Y");
    let [h] = s.hunks() else { panic!() };
    assert_eq!((h.old_text.as_str(), h.cur_lines.clone()), ("x\ry\n", 0..1));
}

#[test]
fn one_word_change_has_word_spans_on_both_sides() {
    let mut s = Session::new(DOC);
    s.agent_replace("a point", "a closed point");
    let [h] = s.hunks() else { panic!() };
    assert_eq!(h.cur_lines, 1..2);
    let new: Vec<&WordSpan> = h.words.iter().filter(|w| w.side == Side::New).collect();
    assert!(!new.is_empty(), "{:?}", h.words);
    let new_line = &s.text[h.cur_bytes.clone()];
    let spans: Vec<&str> = new
        .iter()
        .map(|w| &new_line[w.bytes.start as usize..w.bytes.end as usize])
        .collect();
    assert!(spans.concat().contains("closed"), "{spans:?}");

    let mut s = Session::new("\\section{Intro}\nThen $f(x)=0$ for every point of the curve.\n");
    s.agent_replace("$f(x)=0$", "$g(x)=0$");
    let [h] = s.hunks() else { panic!() };
    let line = |side| h.words.iter().filter(|w| w.side == side).count();
    assert_eq!((line(Side::Old), line(Side::New)), (1, 1), "{:?}", h.words);
    let w = h.words.iter().find(|w| w.side == Side::Old).unwrap();
    assert_eq!(w.line, 0);
    assert_eq!(
        &h.old_text[w.bytes.start as usize..w.bytes.end as usize],
        "$f(x)=0$"
    );
}

#[test]
fn a_mostly_rewritten_line_has_no_word_spans() {
    // Word spans covering most of a line are noise: the whole line is the change.
    let mut s = Session::new("a\nWe prove the main theorem by induction on n.\nz\n");
    s.agent_replace(
        "We prove the main theorem by induction on n.",
        "The proof proceeds by a careful induction argument.",
    );
    let [h] = s.hunks() else { panic!() };
    assert_eq!(h.words, [], "{:?}", h.words);
    // One changed token of a short line still covers most of it.
    let mut s = Session::new(DOC);
    s.agent_replace("$f(x)=0$", "$g(x)=0$");
    let [h] = s.hunks() else { panic!() };
    assert_eq!(h.words, [], "{:?}", h.words);
    // A few changed words in a longer line keep their spans, on both sides.
    let mut s = Session::new(DOC);
    s.agent_replace("be a point", "be a closed point");
    let [h] = s.hunks() else { panic!() };
    assert!(h.words.iter().any(|w| w.side == Side::New), "{:?}", h.words);
}

// ---- ids ---------------------------------------------------------------------------------------

#[test]
fn ids_follow_the_contract_and_number_equal_pairs() {
    let mut s = Session::new("x\na\ny\na\nz\n");
    let edits = lemma_review::str_replace(&s.text, "a", "b", true).unwrap();
    s.edits(&edits, Origin::Agent { call: 1 });
    s.recompute();
    assert_eq!(
        s.ids(),
        [hunk_id("a\n", "b\n", 0), hunk_id("a\n", "b\n", 1)]
    );
    // Accepting the first keeps the second's id.
    let second = s.ids()[1];
    s.accept(s.ids()[0]);
    assert_eq!(s.ids(), [second]);
    // A new equal pair gets a fresh number, not the accepted one's... any unused one.
    s.agent_replace("x\n", "x\na\n");
    s.agent_replace("x\na\n", "x\nb\n");
    let ids = s.ids();
    assert_eq!(ids.len(), 2);
    assert_eq!(ids[1], second);
    assert_ne!(ids[0], second);
}

#[test]
fn recompute_reports_added_removed_changed() {
    let mut s = Session::new("1\n2\n3\n4\n");
    s.agent_replace("2", "two");
    let first = s.ids()[0];
    s.edit(&TextEdit::insert(8, "4b\n"), Origin::Agent { call: 2 });
    let delta = s.recompute();
    assert_eq!(delta.removed, Vec::<HunkId>::new());
    assert_eq!(delta.added.len(), 1);
    // Typing above both shifts them: the shift is already applied by on_edit.
    s.user(TextEdit::insert(0, "0\n"));
    let delta = s.recompute();
    assert!(delta.is_empty(), "{delta:?}");
    assert_eq!(s.ids()[0], first);
    s.accept(first);
    assert_eq!(s.ids().len(), 1);
}

// ---- user and history edits --------------------------------------------------------------------

#[test]
fn user_typing_outside_hunks_goes_to_the_baseline() {
    let mut s = Session::new(DOC);
    s.agent_replace("a point", "a closed point");
    let id = s.ids()[0];
    // Above the hunk, on the line after it, and at the end of the file.
    assert_eq!(
        s.review.on_edit(&TextEdit::insert(1, "S"), Origin::User),
        EditClass::Outside
    );
    s.text.insert(1, 'S');
    let after = s.hunks()[0].cur_bytes.end;
    s.user(TextEdit::insert(after, "So "));
    let end = s.text.len();
    s.user(TextEdit::insert(end, "% done\n"));
    s.recompute();
    s.check();
    assert_eq!(s.ids(), [id]);
    assert!(s.review.baseline().starts_with("\\Ssection"));
    assert!(s.review.baseline().contains("So Then"));
    assert!(s.review.baseline().ends_with("% done\n"));
    assert!(s.review.drain_events().is_empty());
}

#[test]
fn user_typing_inside_a_hunk_becomes_part_of_the_proposal() {
    let mut s = Session::new(DOC);
    s.agent_replace("a point", "a closed point");
    let h = s.hunks()[0].clone();
    let at = h.cur_bytes.start + 4;
    assert_eq!(
        s.review.on_edit(&TextEdit::insert(at, "Z"), Origin::User),
        EditClass::Inside(h.id)
    );
    s.text.insert(at, 'Z');
    s.user(TextEdit::insert(at + 1, "Z"));
    assert_eq!(
        s.review.drain_events(),
        [ReviewEvent::UserEditedInHunk { lines: 1..2 }],
        "one event per hunk per turn"
    );
    s.recompute();
    s.check();
    let [h2] = s.hunks() else { panic!() };
    assert!(h2.user_touched);
    assert_ne!(h2.id, h.id, "the texts changed, so the id did");
    // Still touched after more recomputes; a new turn reports again.
    s.recompute();
    assert!(s.hunks()[0].user_touched);
    s.review.begin_turn();
    s.user(TextEdit::insert(at, "W"));
    assert_eq!(s.review.drain_events().len(), 1);
    // Accept keeps the user's version.
    s.accept(s.ids()[0]);
    assert!(s.review.baseline().contains("Let WZZ$x$"));
}

#[test]
fn deleting_a_selection_across_a_hunk_is_inside() {
    let mut s = Session::new("a\nb\nc\nd\n");
    s.agent_replace("c\n", "C\n");
    // Select from the middle of "b" to the middle of "d" and delete.
    let e = TextEdit::delete(3..7);
    assert!(matches!(
        s.review.on_edit(&e, Origin::User),
        EditClass::Inside(_)
    ));
    e.apply(&mut s.text);
    s.recompute();
    s.check();
    assert_eq!(s.text, "a\nb\n");
    assert_eq!(s.review.baseline(), "a\nb\nc\nd\n");
    assert!(s.hunks()[0].user_touched);
}

#[test]
fn inside_formula_boundaries() {
    let mut s = Session::new("a\nb\nc\n");
    s.agent_replace("b\n", "B\n");
    let [h] = s.hunks() else { panic!() };
    let (id, start, end) = (h.id, h.cur_bytes.start, h.cur_bytes.end);
    let class = |e: TextEdit| s.review.clone().on_edit(&e, Origin::User);
    assert_eq!(class(TextEdit::insert(start, "x")), EditClass::Inside(id));
    assert_eq!(class(TextEdit::insert(end, "x")), EditClass::Outside);
    assert_eq!(
        class(TextEdit::delete(start - 1..start)),
        EditClass::Outside
    );
    assert_eq!(
        class(TextEdit::delete(start - 1..start + 1)),
        EditClass::Inside(id)
    );
    assert_eq!(class(TextEdit::delete(end..end + 1)), EditClass::Outside);
    // A pure deletion: only a deletion around its point is inside.
    let mut s = Session::new("a\nb\nc\n");
    s.agent_replace("b\n", "");
    let [h] = s.hunks() else { panic!() };
    let (id, p) = (h.id, h.cur_bytes.start);
    let class = |e: TextEdit| s.review.clone().on_edit(&e, Origin::User);
    assert_eq!(class(TextEdit::insert(p, "x")), EditClass::Outside);
    assert_eq!(class(TextEdit::delete(p - 1..p + 1)), EditClass::Inside(id));
    assert_eq!(class(TextEdit::delete(p..p + 1)), EditClass::Outside);
}

#[test]
fn typing_at_a_pure_deletion_point_goes_to_the_baseline() {
    let mut s = Session::new("a\nb\nc\n");
    s.agent_replace("b\n", "");
    let p = s.hunks()[0].cur_bytes.start;
    s.user(TextEdit::insert(p, "x"));
    s.recompute();
    s.check();
    assert_eq!(s.review.baseline(), "a\nb\nxc\n");
    assert_eq!(s.pairs(), [("b\n".to_owned(), String::new())]);
}

#[test]
fn ctrl_z_of_an_agent_edit_removes_its_hunk() {
    for (old, new) in [("b\n", ""), ("b", "B"), ("b\n", "X\nY\n"), ("", "")] {
        let mut s = Session::new("a\nb\nc\n");
        let edits = if old.is_empty() {
            // A pure insertion.
            let e = vec![TextEdit::insert(2, "new\n")];
            s.edits(&e, Origin::Agent { call: 1 });
            s.recompute();
            e
        } else {
            s.agent_replace(old, new)
        };
        let replaced: Vec<String> = edits
            .iter()
            .map(|e| "a\nb\nc\n"[e.range.clone()].to_owned())
            .collect();
        assert_eq!(s.hunks().len(), 1);
        s.undo_action(&edits, &replaced);
        s.recompute();
        s.check();
        assert_eq!(s.text, "a\nb\nc\n");
        assert!(s.review.is_clean(), "{old:?}: {:?}", s.hunks());
        assert_eq!(s.review.baseline(), "a\nb\nc\n");
        let events = s.review.drain_events();
        assert!(
            matches!(events[..], [ReviewEvent::UndoneByUser { .. }]),
            "{old:?}: {events:?}"
        );
    }
}

#[test]
fn ctrl_z_of_an_agent_deletion_next_to_an_equal_line() {
    // The diff may anchor the deletion at either blank line; undo must still restore cleanly.
    let mut s = Session::new("a\n\n\nb\n");
    let edits = s.agent_replace("\n\nb", "\nb");
    s.undo_action(&edits, &["\n".to_owned()]);
    s.recompute();
    assert_eq!(s.text, "a\n\n\nb\n");
    assert!(s.review.is_clean(), "{:?}", s.hunks());
}

#[test]
fn ctrl_z_of_user_typing_outside_goes_to_the_baseline_too() {
    let mut s = Session::new("a\nb\nc\n");
    s.agent_replace("b", "B");
    let end = s.hunks()[0].cur_bytes.end;
    s.user(TextEdit::insert(end, "typed"));
    s.edit(&TextEdit::delete(end..end + 5), Origin::History);
    s.recompute();
    s.check();
    assert_eq!(s.review.baseline(), "a\nb\nc\n");
    assert_eq!(s.pairs(), [("b\n".to_owned(), "B\n".to_owned())]);
}

/// `dd` on the last of the agent's new lines, or on the whole of its replacement, then `u`: the
/// deletion was part of the proposal (inside the hunk), so its undo is too, although the line
/// goes back at the end of the hunk, or at the pure deletion the hunk became, where the Inside
/// rule alone puts it into the baseline. It used to: the agent's line became the user's text,
/// and Reject left it in (beside the restored line, for a replacement). With and without the
/// debounced recompute in between, and Ctrl+Shift+Z after it.
#[test]
fn ctrl_z_of_deleting_the_end_of_a_hunk_goes_back_into_the_proposal() {
    let base = "a\nb\nc\n";
    for (new, line) in [("b\nX\nY\n", "Y\n"), ("B\n", "B\n")] {
        for recompute in [false, true] {
            let mut s = Session::new(base);
            s.agent_replace("b\n", new);
            let proposed = s.text.clone();
            let ids = s.ids();
            let end = s.hunks()[0].cur_bytes.end;
            let line = end - line.len()..end;
            let removed = s.text[line.clone()].to_owned();
            s.user(TextEdit::delete(line.clone()));
            if recompute {
                s.recompute();
            }
            s.edit(&TextEdit::insert(line.start, &removed), Origin::History);
            s.recompute();
            s.check();
            assert_eq!(s.text, proposed);
            assert_eq!(s.review.baseline(), base, "{new:?} {recompute}");
            assert_eq!(s.ids(), ids, "{new:?} {recompute}");
            // Ctrl+Shift+Z, Ctrl+Z.
            s.edit(&TextEdit::delete(line.clone()), Origin::History);
            s.recompute();
            s.edit(&TextEdit::insert(line.start, &removed), Origin::History);
            s.recompute();
            assert_eq!(s.review.baseline(), base, "{new:?} {recompute}");
            s.reject(ids[0]);
            assert_eq!(s.text, base, "{new:?} {recompute}");
        }
    }
}

#[test]
fn redo_of_an_agent_edit_brings_the_hunk_back() {
    let mut s = Session::new("a\nb\nc\n");
    let edits = s.agent_replace("b\n", "");
    let id = s.ids()[0];
    s.undo_action(&edits, &["b\n".to_owned()]);
    s.recompute();
    assert!(s.review.is_clean());
    // Redo: GTK replays the deletion.
    s.edit(&edits[0], Origin::History);
    s.recompute();
    assert_eq!(s.ids(), [id]);
    assert_eq!(s.review.baseline(), "a\nb\nc\n");
}

/// Two agent insertions of one text, the second right after the first (`\beta` added to the end
/// of a line twice): undone, both leave an empty record at the same place. The buffer redoes the
/// first edit first, so its record must claim that redo, not the newest one: then the second
/// redo found no record and went into the baseline (property 9 found it).
#[test]
fn redo_of_equal_insertions_at_one_place_brings_both_back() {
    let base = "a\nm\nb\n";
    let mut s = Session::new(base);
    let first = [TextEdit::insert(3, "\\beta")];
    s.edits(&first, Origin::Agent { call: 1 });
    let second = [TextEdit::insert(8, "\\beta")];
    s.edits(&second, Origin::Agent { call: 2 });
    s.recompute();
    let (ids, proposal) = (s.ids(), s.text.clone());
    s.undo_action(&second, &[String::new()]);
    s.undo_action(&first, &[String::new()]);
    s.recompute();
    assert_eq!(s.text, base);
    assert!(s.review.is_clean(), "{:?}", s.hunks());
    s.edits(&first, Origin::History);
    s.edits(&second, Origin::History);
    s.recompute();
    assert_eq!(s.text, proposal);
    assert_eq!(s.review.baseline(), base, "a redo went into the baseline");
    assert_eq!(s.ids(), ids);
}

/// Ctrl+Z then Ctrl+Shift+Z of one agent action with more changes than the records' cap of 512
/// (a replace_all of 600 matches): the undo is recognized change by change (the agent hears
/// `UndoneByUser`, not that the user edited its change), and the redo brings every hunk back,
/// with its id and turn. Only the records of the last 472 changes were kept: undoing the first
/// 128 looked like the user editing them, and redoing them put them into the baseline.
#[test]
fn undo_and_redo_of_an_agent_action_beyond_the_record_cap() {
    let base: String = (0..600)
        .map(|i| format!("Line {i} uses \\R here.\nPlain line {i}.\n"))
        .collect();
    let mut s = Session::new(&base);
    s.review.set_turn(1);
    let edits = str_replace(&s.text, "\\R", "\\mathbb{R}", true).unwrap();
    let replaced: Vec<String> = edits
        .iter()
        .map(|e| s.text[e.range.clone()].to_owned())
        .collect();
    s.edits(&edits, Origin::Agent { call: 1 });
    s.recompute();
    let (ids, proposal) = (s.ids(), s.text.clone());
    assert_eq!(ids.len(), 600);
    s.review.drain_events();

    s.undo_action(&edits, &replaced);
    s.recompute();
    assert_eq!(s.text, base);
    assert!(s.review.is_clean(), "{} hunks left", s.hunks().len());
    let events = s.review.drain_events();
    let undone = events
        .iter()
        .filter(|e| matches!(e, ReviewEvent::UndoneByUser { .. }))
        .count();
    assert_eq!(
        (undone, events.len()),
        (600, 600),
        "{:?}",
        events
            .iter()
            .find(|e| !matches!(e, ReviewEvent::UndoneByUser { .. }))
    );

    // Redo: GTK replays the action's changes in order.
    s.edits(&edits, Origin::History);
    s.recompute();
    assert_eq!(s.text, proposal);
    assert_eq!(s.review.baseline(), base, "changes went into the baseline");
    assert_eq!(s.ids(), ids);
    assert!(s.hunks().iter().all(|h| h.turns == [1]));
}

// ---- accept, reject, undo ----------------------------------------------------------------------

#[test]
fn accept_moves_the_hunk_into_the_baseline() {
    let mut s = Session::new(DOC);
    s.agent_replace("a point", "a closed point");
    s.agent_replace("\\end{document}", "\\end{document}\n% eof");
    assert_eq!(s.hunks().len(), 2);
    let [first, second] = [s.ids()[0], s.ids()[1]];
    s.accept(first);
    s.check();
    assert_eq!(s.ids(), [second]);
    assert!(s.review.baseline().contains("closed"));
    assert_eq!(
        s.review.drain_events(),
        [ReviewEvent::Accepted { lines: 1..2 }]
    );
    assert_eq!(
        s.review.accept(first, &s.text),
        Err(ReviewError::NoSuchHunk(first))
    );
}

#[test]
fn reject_restores_the_baseline_text() {
    let mut s = Session::new(DOC);
    s.agent_replace("a point", "a closed point");
    let id = s.ids()[0];
    let (edit, replaced) = s.reject(id);
    // Trimmed to the inserted word: "Let $x$ be a |closed |point."
    assert_eq!(edit, TextEdit::delete(29..36));
    assert_eq!(replaced, "closed ");
    assert_eq!(s.text, DOC);
    assert!(s.review.is_clean());
    assert_eq!(
        s.review.drain_events(),
        [ReviewEvent::Rejected {
            lines: 1..2,
            proposed: "Let $x$ be a closed point.\n".into(),
            kept: "Let $x$ be a point.\n".into(),
        }]
    );
}

#[test]
fn reject_then_ctrl_z_reopens_the_same_hunk() {
    let mut s = Session::new(DOC);
    s.agent_replace("f(x)", "g(x)");
    s.agent_replace("Intro", "Introduction");
    assert_eq!(s.hunks().len(), 2);
    let ids = s.ids();
    let (edit, replaced) = s.reject(ids[1]);
    assert_eq!(s.ids(), [ids[0]]);
    s.undo_replace(&edit, &replaced);
    s.recompute();
    s.check();
    assert_eq!(s.ids(), ids);
    // Redo of the reject removes it again, without counting as a user edit.
    s.edit(&edit, Origin::History);
    s.recompute();
    assert_eq!(s.ids(), [ids[0]]);
    assert!(!s.hunks()[0].user_touched);
}

#[test]
fn reject_of_a_touched_hunk_then_ctrl_z_keeps_it_touched() {
    let mut s = Session::new("a\nb\nc\n");
    s.agent_replace("b", "B");
    s.user(TextEdit::insert(3, "!"));
    s.recompute();
    let id = s.ids()[0];
    assert!(s.hunks()[0].user_touched);
    let (edit, replaced) = s.reject(id);
    s.undo_replace(&edit, &replaced);
    s.recompute();
    assert_eq!(s.ids(), [id]);
    assert!(s.hunks()[0].user_touched);
}

/// The buffer's undo and redo of `edits`, an action of descending edits that replaced `replaced`,
/// as an open buffer reports them (a deletion and an insertion each).
fn ctrl_z(s: &mut Session, edits: &[TextEdit], replaced: &[&str]) {
    s.review.begin_history_step(false);
    for (e, r) in edits.iter().zip(replaced).rev() {
        let start = e.range.start;
        if !e.text.is_empty() {
            s.edit(
                &TextEdit::delete(start..start + e.text.len()),
                Origin::History,
            );
        }
        if !r.is_empty() {
            s.edit(&TextEdit::insert(start, *r), Origin::History);
        }
    }
    s.recompute();
}

fn ctrl_shift_z(s: &mut Session, edits: &[TextEdit]) {
    s.review.begin_history_step(true);
    for e in edits {
        if !e.range.is_empty() {
            s.edit(&TextEdit::delete(e.range.clone()), Origin::History);
        }
        if !e.text.is_empty() {
            s.edit(&TextEdit::insert(e.range.start, &e.text), Origin::History);
        }
    }
    s.recompute();
}

/// Reject, Ctrl+Z, Ctrl+Shift+Z: the redo takes the agent's text out again, which is also what
/// undoing the agent's edit does. Told which way the buffer steps, the review takes it for the
/// reject's redo, so that after another change Ctrl+Z still reopens the hunk. Taken for an undo
/// of the agent's edit (the way the user went last), the records of both looked undone and the
/// next change dropped them; the reject's undo then put the agent's text into the baseline.
#[test]
fn ctrl_shift_z_of_a_reject_is_its_redo() {
    let base = "a\nb\n";
    let mut s = Session::new(base);
    s.agent_replace("a\n", "a\nnew\n");
    let proposal = s.text.clone();
    let id = s.ids()[0];
    let (reject, replaced) = s.reject(id);
    ctrl_z(&mut s, std::slice::from_ref(&reject), &[&replaced]);
    assert_eq!(s.ids(), [id]);
    ctrl_shift_z(&mut s, std::slice::from_ref(&reject));
    assert_eq!(s.text, base);
    assert!(s.hunks().is_empty());
    // Another change, then Ctrl+Z of it and of the reject.
    let other = s.agent_replace("b", "B");
    ctrl_z(&mut s, &other, &["b"]);
    ctrl_z(&mut s, std::slice::from_ref(&reject), &[&replaced]);
    s.check();
    assert_eq!(s.text, proposal);
    assert_eq!(s.review.baseline(), base);
    assert_eq!(s.ids(), [id]);
}

/// Alt+U of a reject is an action of the buffer's own: after another change, Ctrl+Z takes back
/// that change, then Alt+U (rejecting again), then the reject. Alt+U's step was taken for the
/// buffer's undo, so the other change dropped its record, and Ctrl+Z of Alt+U then put the
/// rejected text into the baseline a second time. The agent's two edits make a hunk that
/// neither explains alone, so that their own records do not stand in.
#[test]
fn ctrl_z_of_alt_u_after_another_change() {
    let base = "x\ny";
    let mut s = Session::new(base);
    s.edits(&[TextEdit::delete(2..3)], Origin::Agent { call: 1 });
    s.edits(&[TextEdit::delete(1..2)], Origin::Agent { call: 2 });
    s.recompute();
    let id = s.ids()[0];
    let (reject, replaced) = s.reject(id);
    assert_eq!(reject, TextEdit::insert(1, "\ny"));
    let Some(UndoAction::Edits(alt_u)) = s.undo_review() else {
        panic!()
    };
    assert_eq!(s.ids(), [id]);
    s.user(TextEdit::insert(0, "z"));
    s.recompute();
    for begin in [false, true] {
        let mut s = Session {
            review: s.review.clone(),
            text: s.text.clone(),
        };
        // Without being told which way the buffer steps, too.
        let undo = |s: &mut Session, edits: &[TextEdit], replaced: &[&str]| {
            if begin {
                ctrl_z(s, edits, replaced);
            } else {
                for (e, r) in edits.iter().zip(replaced).rev() {
                    s.undo_replace(e, r);
                }
                s.recompute();
            }
        };
        undo(&mut s, &[TextEdit::insert(0, "z")], &[""]);
        undo(&mut s, &alt_u, &["\ny"]);
        s.check();
        assert_eq!(s.text, base);
        assert_eq!(s.review.baseline(), base);
        assert!(s.hunks().is_empty());
        undo(&mut s, std::slice::from_ref(&reject), &[&replaced]);
        assert_eq!(s.text, "x");
        assert_eq!(s.review.baseline(), base);
        assert_eq!(s.ids(), [id]);
    }
}

/// Select from inside the agent's text to the end of its hunk or past it, into the user's own
/// text, type over it, then Ctrl+Z: the text, the baseline and the hunks are what they were
/// before the typing, and Ctrl+Shift+Z gives the typing back. The deletion went into the
/// proposal and the typing into the baseline, at the end of what was left of the hunk. Once the
/// debounced recompute had widened the hunk over that line, the undo of the typing fell inside
/// it, and the typed text stayed in the baseline (a phantom change); before it, the undo's
/// insertion was taken for the undo of its own deletion, and the agent's text went into the
/// baseline. With more keys typed after the first, which the buffer undoes with it or as a step
/// of their own.
#[test]
fn ctrl_z_of_typing_over_the_end_of_a_hunk_gives_everything_back() {
    let base = "a\nb\nc\n";
    // The agent's "B\n" is at 2..4: from inside it to its end, all of it, or past it.
    for selection in [3..4, 2..4, 3..5, 3..6] {
        for recompute in [false, true] {
            for (keys, merged) in [
                (&["X"][..], true),
                (&["X", "Y"], true),
                (&["X", "Y"], false),
            ] {
                let case = format!("{selection:?} {recompute} {keys:?} {merged}");
                let mut s = Session::new(base);
                s.agent_replace("b\n", "B\n");
                let (text, ids, pairs) = (s.text.clone(), s.ids(), s.pairs());
                let removed = s.text[selection.clone()].to_owned();
                s.user(TextEdit::delete(selection.clone()));
                let mut at = selection.start;
                for key in keys {
                    s.user(TextEdit::insert(at, *key));
                    at += key.len();
                }
                if recompute {
                    s.recompute();
                }
                let (typed, typed_baseline) = (s.text.clone(), s.review.baseline().to_owned());
                // The buffer's actions: the selection's deletion with the first key, then the
                // other keys, merged with it or not.
                let first = TextEdit {
                    range: selection.clone(),
                    text: keys[0].to_owned(),
                };
                let rest = TextEdit::insert(selection.start + 1, keys[1..].concat());
                let all = TextEdit {
                    range: selection.clone(),
                    text: keys.concat(),
                };
                let undo = |s: &mut Session| {
                    if merged {
                        ctrl_z(s, std::slice::from_ref(&all), &[&removed]);
                    } else {
                        ctrl_z(s, std::slice::from_ref(&rest), &[""]);
                        ctrl_z(s, std::slice::from_ref(&first), &[&removed]);
                    }
                };
                undo(&mut s);
                s.check();
                assert_eq!(s.text, text, "{case}");
                assert_eq!(s.review.baseline(), base, "{case}");
                assert_eq!(s.ids(), ids, "{case}");
                assert_eq!(s.pairs(), pairs, "{case}");
                if merged {
                    ctrl_shift_z(&mut s, std::slice::from_ref(&all));
                } else {
                    ctrl_shift_z(&mut s, std::slice::from_ref(&first));
                    ctrl_shift_z(&mut s, std::slice::from_ref(&rest));
                }
                assert_eq!(s.text, typed, "{case}");
                assert_eq!(s.review.baseline(), typed_baseline, "{case}");
                undo(&mut s);
                assert_eq!(s.review.baseline(), base, "{case}");
                assert_eq!(s.pairs(), pairs, "{case}");
            }
        }
    }
}

#[test]
fn undo_review_action_after_accept() {
    let mut s = Session::new(DOC);
    s.agent_replace("be a point", "be a closed point");
    s.agent_replace("\\end{document}", "\\end{document}%");
    assert_eq!(s.hunks().len(), 2);
    let ids = s.ids();
    s.accept(ids[0]);
    assert_eq!(s.undo_review(), Some(UndoAction::Unaccepted));
    s.check();
    assert_eq!(s.ids(), ids);
    assert_eq!(s.review.baseline(), DOC);
    assert!(!s.hunks()[0].words.is_empty());
    assert_eq!(s.undo_review(), None);
}

#[test]
fn undo_review_action_after_reject() {
    let mut s = Session::new(DOC);
    s.agent_replace("a point", "a closed point");
    let id = s.ids()[0];
    let proposal = s.text.clone();
    s.reject(id);
    let Some(UndoAction::Edits(edits)) = s.undo_review() else {
        panic!()
    };
    assert_eq!(edits, [TextEdit::insert(29, "closed ")]);
    s.check();
    assert_eq!(s.text, proposal);
    assert_eq!(s.ids(), [id]);
    assert_eq!(s.undo_review(), None);
}

#[test]
fn undo_review_action_after_accept_all_and_reject_all() {
    let mut s = Session::new(DOC);
    s.agent_replace("f(x)", "g(x)");
    s.agent_replace("Intro", "Introduction");
    assert_eq!(s.hunks().len(), 2);
    let ids = s.ids();
    s.accept_all();
    assert!(s.review.is_clean());
    assert_eq!(s.undo_review(), Some(UndoAction::Unaccepted));
    assert_eq!(s.ids(), ids);
    let proposal = s.text.clone();
    s.reject_all();
    assert_eq!(s.text, DOC);
    let Some(UndoAction::Edits(edits)) = s.undo_review() else {
        panic!()
    };
    assert_eq!(edits.len(), 2);
    assert!(edits[0].range.start > edits[1].range.start, "descending");
    assert_eq!(s.text, proposal);
    assert_eq!(s.ids(), ids);
}

/// A review whose text is in no buffer (a closed document) keeps no record of agent edits, which
/// no buffer undo can reach: a replace_all of 600 matches leaves none. Its rejects are recorded,
/// and Alt+U takes back a Reject all and a Reject Turn, every hunk with its id; a reject's record
/// goes once Alt+U undid it.
#[test]
fn a_review_in_no_buffer_records_only_rejects() {
    let base: String = (0..600)
        .map(|i| format!("Line {i} uses \\R here.\nPlain line {i}.\n"))
        .collect();
    let mut s = Session::new(&base);
    s.review.set_in_buffer(false);
    s.review.set_turn(1);
    let edits = str_replace(&s.text, "\\R", "\\mathbb{R}", true).unwrap();
    s.edits(&edits, Origin::Agent { call: 1 });
    s.recompute();
    let (ids, proposal) = (s.ids(), s.text.clone());
    assert_eq!(ids.len(), 600);
    assert_eq!(s.review.held_records(), (0, 0));

    s.reject_all();
    assert_eq!(s.text, base);
    assert_eq!(s.review.held_records().0, 600, "the rejects' records");
    let Some(UndoAction::Edits(restored)) = s.undo_review() else {
        panic!("Alt+U of the Reject all")
    };
    assert_eq!(restored.len(), 600);
    assert_eq!(s.text, proposal);
    assert_eq!(s.ids(), ids);
    assert_eq!(
        s.review.held_records(),
        (0, 0),
        "undone, nothing can redo them"
    );

    let rejected = s.review.reject_turn(1, &s.text);
    assert_eq!(rejected.len(), 600);
    s.edits(&rejected, Origin::Review);
    s.recompute();
    assert_eq!(s.text, base);
    assert!(matches!(s.undo_review(), Some(UndoAction::Edits(_))));
    assert_eq!(s.text, proposal);
    assert_eq!(s.ids(), ids);
    assert!(s.hunks().iter().all(|h| h.turns == [1]));
}

/// A document that closes drops the records only its buffer's undo and redo used: those of the
/// agent's edits (also those the rejects cut) and of a reject undone by Ctrl+Z. The record of a
/// reject still done stays, so Alt+U takes it back after the document closed, and again after
/// it opened in a new buffer, with its turn.
#[test]
fn closing_keeps_the_records_alt_u_takes_up() {
    let mut s = Session::new(DOC);
    s.review.set_turn(4);
    s.agent_replace("a point", "a closed point");
    s.agent_replace("\\end{document}", "\\end{document}\n% eof");
    let ids = s.ids();
    assert_eq!(ids.len(), 2);
    assert!(s.hunks().iter().all(|h| h.turns == [4]));
    let proposal = s.text.clone();
    let (kept, _) = s.review.held_records();
    assert!(kept >= 2, "the agent edits' records: {kept}");
    s.reject(ids[0]);
    let (edit, replaced) = s.reject(ids[1]);
    s.undo_replace(&edit, &replaced);
    s.recompute();
    assert_eq!(s.ids(), [ids[1]], "Ctrl+Z took the second reject back");

    s.review.set_in_buffer(false);
    assert_eq!(s.review.held_records().0, 1, "the first reject's record");
    s.review.set_in_buffer(true);
    assert_eq!(s.review.held_records().0, 1);
    // The newest journal entry (the second reject, already undone by Ctrl+Z) is dropped first;
    // the next Alt+U takes back the first reject.
    assert_eq!(s.undo_review(), None);
    assert!(matches!(s.undo_review(), Some(UndoAction::Edits(_))));
    assert_eq!(s.text, proposal);
    assert_eq!(s.ids(), ids);
    assert!(s.hunks().iter().all(|h| h.turns == [4]));
}

#[test]
fn typing_next_to_restored_text_keeps_the_reject_revertible() {
    let mut s = Session::new("a\nbcde\n");
    s.agent_replace("bcde", "b12e");
    let id = s.ids()[0];
    s.reject(id);
    // Typed right before and right after "cd": the restored text itself is unchanged.
    s.user(TextEdit::insert(3, "<"));
    s.user(TextEdit::insert(6, ">"));
    s.recompute();
    let Some(UndoAction::Edits(edits)) = s.undo_review() else {
        panic!()
    };
    assert_eq!(
        edits,
        [TextEdit {
            range: 4..6,
            text: "12".into()
        }]
    );
    assert_eq!(s.text, "a\nb<12>e\n");
    // The line's texts now include the typing, so the hunk has a new id.
    assert_ne!(s.ids(), [id]);
    assert_eq!(s.pairs(), [("b<cd>e\n".to_owned(), "b<12>e\n".to_owned())]);
}

#[test]
fn undo_review_journal_is_bounded() {
    let mut s = Session::new("x\n");
    for i in 0..105 {
        s.agent_replace("x\n", &format!("x\n{i}\n"));
        s.accept(s.ids()[0]);
    }
    let mut n = 0;
    while s.undo_review().is_some() {
        n += 1;
    }
    assert_eq!(n, 100);
}

#[test]
fn stale_text_is_refused() {
    let mut s = Session::new("a\nb\n");
    s.agent_replace("b", "B");
    let id = s.ids()[0];
    assert_eq!(s.review.accept(id, "a\nB\n!"), Err(ReviewError::Stale));
    assert_eq!(s.review.reject(id, "a\nC\n"), Err(ReviewError::Stale));
    assert_eq!(
        s.review.accept(HunkId(1), &s.text),
        Err(ReviewError::NoSuchHunk(HunkId(1)))
    );
}

#[test]
fn hunk_at_line() {
    let mut s = Session::new("0\n1\n2\n3\n4\n5\n");
    s.agent_write("0\nX\nY\n2\n3\n5\n");
    let ids = s.ids();
    assert_eq!(s.hunks().len(), 2);
    assert_eq!(s.review.hunk_at_line(0), None);
    assert_eq!(s.review.hunk_at_line(1).map(|h| h.id), Some(ids[0]));
    assert_eq!(s.review.hunk_at_line(2).map(|h| h.id), Some(ids[0]));
    assert_eq!(s.review.hunk_at_line(3), None);
    // "4" was deleted: anchored at line 5 of current ("5").
    assert_eq!(s.review.hunk_at_line(5).map(|h| h.id), Some(ids[1]));
    assert_eq!(s.review.hunk_at_line(6), None);
}

// ---- persistence -------------------------------------------------------------------------------

#[test]
fn persistence_round_trip() {
    let mut s = Session::new(DOC);
    s.agent_replace("a point", "a closed point");
    let p = s.review.to_persisted("main.tex".into(), &s.text);
    let json = serde_json::to_string(&p).unwrap();
    let back: lemma_review::PersistedReview = serde_json::from_str(&json).unwrap();
    assert_eq!(back, p);
    let restored = FileReview::from_persisted(&back, &s.text).unwrap();
    assert_eq!(restored.hunks(), s.hunks());
    assert_eq!(restored.baseline(), s.review.baseline());
    assert!(FileReview::from_persisted(&back, DOC).is_none());
}

#[test]
fn delta_reports_hunks_made_by_on_edit_as_added() {
    let mut s = Session::new("a\nb\nc\n");
    s.edit(
        &TextEdit {
            range: 2..3,
            text: "B".into(),
        },
        Origin::Agent { call: 1 },
    );
    let provisional = s.ids();
    let delta = s.recompute();
    assert_eq!(delta.added, s.ids());
    assert!(delta.removed.is_empty() && delta.changed.is_empty());
    assert_eq!(provisional.len(), 1);
    // Accepting removes it from the list right away; the next recompute reports it removed.
    let id = s.ids()[0];
    s.review.accept(id, &s.text).unwrap();
    assert!(s.hunks().is_empty());
    assert_eq!(s.recompute().removed, [id]);
}

#[test]
fn is_clean_before_recompute() {
    let mut s = Session::new("a\nb\n");
    s.edit(&TextEdit::insert(2, "x"), Origin::Agent { call: 1 });
    assert!(!s.review.is_clean());
    s.edit(&TextEdit::delete(2..3), Origin::Agent { call: 1 });
    assert!(s.review.is_clean(), "the agent took its edit back");
    s.recompute();
    assert!(s.hunks().is_empty());
}

#[test]
fn decisions_on_stale_text() {
    // A change that bypassed on_edit: accept_all still accepts what the buffer shows, and
    // reject_all still restores the baseline.
    let mut s = Session::new("a\nb\nc\n");
    s.agent_replace("b", "B");
    let stale = format!("{}!", s.text);
    let mut copy = s.review.clone();
    let mut rejected = stale.clone();
    lemma_core::apply_all(&mut rejected, &copy.reject_all(&stale));
    assert_eq!(rejected, "a\nb\nc\n");
    assert_eq!(copy.drain_events().len(), 1);
    s.review.accept_all(&stale);
    assert_eq!(s.review.baseline(), stale);
    assert!(s.review.hunks().is_empty());
    assert_eq!(s.review.undo_last_review_action(&stale), None);
}

// ---- M1 regression tests (formerly tests/regress_m1.rs) ----------------------------------------

fn large() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/large.tex");
    std::fs::read_to_string(path).expect("tests/fixtures/large.tex")
}

/// `dd` on the blank line right after a hunk, then `u`: both are the user's own edits outside the
/// hunk (§10.3 Inside rule), so the baseline must get the blank line back, no `UndoneByUser` may
/// be queued, and rejecting the hunk must keep the restored line.
#[test]
fn regress_user_undo_after_hunk_end_blank_line() {
    let base = "Intro.\nOld claim.\n\nNext paragraph.\n";
    let mut s = Session::new(base);
    s.agent_replace("Old claim.", "New claim.");
    let end = s.hunks()[0].cur_bytes.end;
    assert_eq!(
        &s.text[end..end + 1],
        "\n",
        "the blank line follows the hunk"
    );
    // dd on the blank line (outside the hunk), then the debounced recompute.
    s.user(TextEdit::delete(end..end + 1));
    s.recompute();
    // u: GTK's undo re-inserts the blank line (History).
    s.edit(&TextEdit::insert(end, "\n"), Origin::History);
    s.recompute();
    s.check();
    let events = s.review.drain_events();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ReviewEvent::UndoneByUser { .. })),
        "the agent is told the user undid its change: {events:?}"
    );
    assert_eq!(
        s.review.baseline(),
        base,
        "the user's undo of their own edit must reach the baseline"
    );
    let [h] = s.hunks() else {
        panic!("{:?}", s.hunks())
    };
    assert_eq!(
        h.old_text, "Old claim.\n",
        "the hunk grew over the user's line"
    );
    let id = h.id;
    s.reject(id);
    assert_eq!(
        s.text, base,
        "Reject deleted the blank line the user had restored"
    );
}

/// `x` on the first character of the line after a hunk, then `u`: the restored character must not
/// become part of the agent's proposal.
#[test]
fn regress_user_undo_after_hunk_end_one_char() {
    let base = "\\section{A}\nold text\nthe end\n";
    let mut s = Session::new(base);
    s.agent_replace("old text", "new text");
    let end = s.hunks()[0].cur_bytes.end;
    assert_eq!(&s.text[end..end + 1], "t");
    s.user(TextEdit::delete(end..end + 1));
    s.recompute();
    s.edit(&TextEdit::insert(end, "t"), Origin::History);
    s.recompute();
    s.check();
    assert_eq!(s.review.baseline(), base);
    let id = s.hunks()[0].id;
    s.reject(id);
    assert_eq!(s.text, base, "Reject removed the user's restored character");
}

/// `dd` on the line just above a hunk, then `u`: GTK puts the line back at the hunk's start,
/// which the Inside rule alone would make part of the agent's proposal (and Reject would then
/// delete it). The user's own undo goes back into the baseline.
#[test]
fn regress_user_undo_before_hunk_start() {
    let base = "Intro.\nKeep me.\nOld claim.\nEnd.\n";
    let mut s = Session::new(base);
    s.agent_replace("Old claim.", "New claim.");
    let start = s.hunks()[0].cur_bytes.start;
    let line = start - "Keep me.\n".len()..start;
    s.user(TextEdit::delete(line.clone()));
    s.recompute();
    s.edit(&TextEdit::insert(line.start, "Keep me.\n"), Origin::History);
    s.recompute();
    s.check();
    assert_eq!(s.review.baseline(), base);
    let [h] = s.hunks() else {
        panic!("{:?}", s.hunks())
    };
    assert!(
        !h.user_touched,
        "the user's undo counted as editing the hunk"
    );
    assert_eq!(h.old_text, "Old claim.\n");
    let id = h.id;
    s.reject(id);
    assert_eq!(
        s.text, base,
        "Reject deleted the line the user had restored"
    );
}

/// Ctrl+Z of an agent deletion too large to be recorded (over 256 KiB) still removes its hunk:
/// GTK re-inserts exactly the deleted text at the deletion point.
#[test]
fn regress_undo_of_unrecorded_agent_deletion_resolves_the_hunk() {
    let block: String = (0..14_000)
        .map(|i| format!("line {i} of the block\n"))
        .collect();
    assert!(block.len() > 256 * 1024);
    let base = format!("intro\n{block}outro\n");
    let mut s = Session::new(&base);
    s.edit(
        &TextEdit::delete(6..6 + block.len()),
        Origin::Agent { call: 1 },
    );
    s.recompute();
    assert_eq!(s.hunks().len(), 1);
    s.edit(&TextEdit::insert(6, block.clone()), Origin::History);
    s.recompute();
    s.check();
    assert_eq!(s.hunks(), [], "the undone deletion left a hunk");
    assert_eq!(
        s.review.baseline(),
        base,
        "the baseline took the text twice"
    );
    let events = s.review.drain_events();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ReviewEvent::UndoneByUser { .. })),
        "{events:?}"
    );
}

/// `dd` + `u` right at an agent's pure deletion, of a line equal to the deleted one: the user
/// undoes their own deletion, which must reach the baseline (not count as undoing the agent's).
#[test]
fn regress_user_undo_at_a_pure_deletion_of_the_same_text() {
    let base = "A\nX\nX\nD\n";
    let mut s = Session::new(base);
    // The agent deletes one "X" line: a pure deletion right after the other one.
    s.edit(&TextEdit::delete(2..4), Origin::Agent { call: 1 });
    s.recompute();
    let point = s.hunks()[0].cur_bytes.clone();
    assert!(point.is_empty());
    let line = point.start - 2..point.start;
    assert_eq!(&s.text[line.clone()], "X\n");
    // dd on the remaining "X" line, which ends at the deletion point; then u.
    s.user(TextEdit::delete(line.clone()));
    s.recompute();
    s.edit(&TextEdit::insert(line.start, "X\n"), Origin::History);
    s.recompute();
    s.check();
    assert_eq!(s.review.baseline(), base);
    let events = s.review.drain_events();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ReviewEvent::UndoneByUser { .. })),
        "{events:?}"
    );
    let id = s.hunks()[0].id;
    s.reject(id);
    assert_eq!(s.text, base, "Reject lost the line the user restored");
}

/// Two agent edits far apart in `large.tex` (60k lines) are two hunks of one line each, not one
/// hunk spanning the 48k lines between them.
#[test]
fn regress_distant_edits_in_large_file_stay_separate_hunks() {
    let text = large();
    let mut s = Session::new(&text);
    s.agent_replace("\\label{sec:250}", "\\label{sec:250-agent}");
    s.agent_replace("\\label{sec:2250}", "\\label{sec:2250-agent}");
    s.check();
    let shape: Vec<(std::ops::Range<u32>, usize)> = s
        .hunks()
        .iter()
        .map(|h| (h.cur_lines.clone(), h.old_text.len()))
        .collect();
    assert_eq!(
        shape.len(),
        2,
        "the diff deadline merged both edits into one hunk: {shape:?}"
    );
    assert!(shape.iter().all(|(lines, _)| lines.len() == 1), "{shape:?}");
}

/// The same texts must give the same hunks whatever the machine load: a user edit far from both
/// agent edits stays outside every hunk, so rejecting the agent's changes keeps it.
#[test]
fn regress_user_text_between_distant_hunks_survives_reject() {
    let text = large();
    let mut s = Session::new(&text);
    s.agent_replace("\\label{sec:250}", "\\label{sec:250-agent}");
    s.agent_replace("\\label{sec:2250}", "\\label{sec:2250-agent}");
    // The user types a sentence at line 30000, far from both changes.
    let at = s.text.match_indices('\n').nth(29_999).unwrap().0 + 1;
    let class = s
        .review
        .on_edit(&TextEdit::insert(at, "My own sentence.\n"), Origin::User);
    TextEdit::insert(at, "My own sentence.\n").apply(&mut s.text);
    s.recompute();
    assert_eq!(
        class,
        EditClass::Outside,
        "typing 24k lines away from any agent change counts as inside a hunk"
    );
    s.reject_all();
    assert!(
        s.text.contains("My own sentence.\n"),
        "rejecting the agent's changes discarded the user's sentence"
    );
}

/// Feeds `n` identical one-byte insertions (a replace_all, descending as `str_replace` returns
/// them) through `on_edit` and returns the time it took.
fn replace_all_cost(n: usize) -> Duration {
    let text: String = (0..n)
        .map(|i| format!("Line {i} with math $x$ and text.\n"))
        .collect();
    let edits = str_replace(&text, "with math", "with maths", true).unwrap();
    assert_eq!(edits.len(), n);
    let mut review = FileReview::new(text);
    let started = Instant::now();
    for e in &edits {
        review.on_edit(e, Origin::Agent { call: 1 });
    }
    started.elapsed()
}

/// A replace_all with 2000 matches (a macro rename across a thesis) must not block the main
/// thread: `on_edit` for all of them stays far below a second even in a debug build.
#[test]
fn regress_replace_all_on_edit_is_not_cubic() {
    // Warm up (allocator, page faults).
    replace_all_cost(100);
    let small = replace_all_cost(1000);
    let big = replace_all_cost(2000);
    eprintln!("replace_all on_edit: 1000 matches {small:?}, 2000 matches {big:?}");
    assert!(
        big < Duration::from_millis(500),
        "on_edit for 2000 replace_all matches took {big:?} (1000 took {small:?})"
    );
}

// ---- M2 regression tests (formerly tests/regress2_d.rs) ----------------------------------------

/// The turns of every hunk, in order.
fn turns(s: &Session) -> Vec<Vec<u32>> {
    s.hunks().iter().map(|h| h.turns.clone()).collect()
}

/// The text `reject_turn(turn)` leaves (applied to a copy).
fn rejected_turn(s: &Session, turn: u32) -> String {
    let mut review = s.review.clone();
    let mut text = s.text.clone();
    apply_all(&mut text, &review.reject_turn(turn, &s.text));
    text
}

/// Turn 1 removes a doubled blank line; turn 2 adds a paragraph two lines above it. The two edits
/// never touch, yet the line diff pairs them through the shared blank lines into hunks labelled
/// with one turn each, and rejecting turn 2 duplicates a paragraph instead of giving back the
/// text after turn 1 (the contract: "`reject_turn(2)` restores exactly the text after turn
/// 1 wherever turn 2 did not touch turn-1 hunks").
#[test]
fn regress2_reject_turn_duplicates_paragraph() {
    let mut s = Session::new("\\section{Intro}\n\nWe prove the theorem.\n\n\n\\section{Proof}\n");
    s.review.set_turn(1);
    s.agent_replace(
        "theorem.\n\n\n\\section{Proof}",
        "theorem.\n\n\\section{Proof}",
    );
    let t1 = s.text.clone();
    s.review.begin_turn();
    s.review.set_turn(2);
    s.agent_replace(
        "\\section{Intro}\n\n",
        "\\section{Intro}\n\nMotivation first.\n\n",
    );
    s.check();
    eprintln!("hunks {:?} turns {:?}", s.pairs(), turns(&s));
    let rejected = rejected_turn(&s, 2);
    assert_eq!(
        rejected, t1,
        "Reject Turn 2 did not give back the text after turn 1"
    );
}

/// Turn 1 deletes the last paragraph; turn 2 appends a new one after the paragraph before it.
/// The line diff makes one hunk "old remark → future work" labelled turn 2 alone, so rejecting
/// turn 2 brings back the remark turn 1 deleted.
#[test]
fn regress2_reject_turn_restores_other_turns_deletion() {
    let mut s =
        Session::new("\\section{Conclusion}\n\nWe showed X.\n\nThis old remark is wrong.\n");
    s.review.set_turn(1);
    s.agent_replace(
        "We showed X.\n\nThis old remark is wrong.\n",
        "We showed X.\n",
    );
    let t1 = s.text.clone();
    s.review.begin_turn();
    s.review.set_turn(2);
    s.agent_replace("We showed X.\n", "We showed X.\n\nFuture work: Y.\n");
    eprintln!("hunks {:?} turns {:?}", s.pairs(), turns(&s));
    let rejected = rejected_turn(&s, 2);
    assert!(
        !rejected.contains("This old remark is wrong."),
        "Reject Turn 2 brought back the paragraph turn 1 deleted: {rejected:?}"
    );
    assert_eq!(rejected, t1);
}

/// `n` separate lines, each changed by one replace_all of the agent: `n` hunks.
fn many_changed(n: usize) -> Session {
    let base: String = (0..n)
        .map(|i| format!("Line {i} uses \\R here.\nPlain line {i}.\n"))
        .collect();
    let mut s = Session::new(&base);
    s.review.set_turn(1);
    let edits = str_replace(&s.text, "\\R", "\\mathbb{R}", true).unwrap();
    assert_eq!(edits.len(), n);
    s.edits(&edits, Origin::Agent { call: 1 });
    s.recompute();
    assert_eq!(s.hunks().len(), n);
    s
}

/// Reject all, applied as one `Origin::Review` action and recomputed: the reject edits and the
/// texts they replaced.
fn reject_everything(s: &mut Session) -> (Vec<TextEdit>, Vec<String>) {
    let rejects = s.review.reject_all(&s.text);
    let replaced: Vec<String> = rejects
        .iter()
        .map(|e| s.text[e.range.clone()].to_owned())
        .collect();
    s.edits(&rejects, Origin::Review);
    s.recompute();
    (rejects, replaced)
}

/// `n` separate lines, each changed by one replace_all of the agent, then Reject all.
fn many_rejected(n: usize) -> (Session, String, Vec<TextEdit>, Vec<String>) {
    let mut s = many_changed(n);
    let (base, agent_text) = (s.review.baseline().to_owned(), s.text.clone());
    let (rejects, replaced) = reject_everything(&mut s);
    assert_eq!((s.text.as_str(), s.review.baseline()), (&*base, &*base));
    assert!(s.hunks().is_empty());
    (s, agent_text, rejects, replaced)
}

/// One Reject all of 600 hunks is one decision: Alt+U must bring every hunk back.
#[test]
fn regress2_alt_u_of_large_reject_restores_every_hunk() {
    let (mut s, agent_text, _, _) = many_rejected(600);
    let action = s.undo_review();
    let restored = match &action {
        Some(UndoAction::Edits(edits)) => edits.len(),
        _ => 0,
    };
    assert_eq!(
        (restored, s.hunks().len()),
        (600, 600),
        "Alt+U of one 600-hunk Reject all restored {restored} edits, {} hunks",
        s.hunks().len()
    );
    assert_eq!(s.text, agent_text);
}

/// Ctrl+Z of a 600-hunk Reject all puts the agent's text back; every change must show as a hunk
/// again (§4.4: undoing a reject re-opens the hunk), none may be folded into the baseline.
#[test]
fn regress2_ctrl_z_of_large_reject_reopens_every_hunk() {
    let (mut s, agent_text, rejects, replaced) = many_rejected(600);
    s.undo_action(&rejects, &replaced);
    s.recompute();
    assert_eq!(s.text, agent_text);
    let folded = s.review.baseline().matches("\\mathbb{R}").count();
    assert_eq!(
        (s.hunks().len(), folded),
        (600, 0),
        "after Ctrl+Z: {} hunks of 600; {folded} agent changes folded into the baseline",
        s.hunks().len()
    );
}

/// Turn 1 changes line 3; outside the turn another program changes line 4 and the watcher reloads
/// it (Origin::Reload). The line diff merges both into one hunk labelled turn 1 alone, so Reject
/// Turn 1 silently reverts the other program's change too.
#[test]
fn regress2_reject_turn_keeps_reloaded_change() {
    let base: String = (0..10).map(|i| format!("l{i}\n")).collect();
    let mut s = Session::new(&base);
    s.review.set_turn(1);
    s.agent_replace("l3\n", "L3 by the agent\n");
    s.review.set_turn(0);
    let at = s.text.find("l4\n").unwrap();
    s.edit(&TextEdit::insert(at + 2, " edited in nvim"), Origin::Reload);
    s.recompute();
    eprintln!("hunks {:?} turns {:?}", s.pairs(), turns(&s));
    let rejected = rejected_turn(&s, 1);
    assert!(
        rejected.contains("l4 edited in nvim\n"),
        "Reject Turn 1 reverted the reloaded change: {rejected:?}"
    );
}

/// Feeds a replace_all of `$` → `\(` (four matches per line, descending as `str_replace` returns
/// them) over `lines` lines to a review at once (`on_edits`, as `Document::apply_edits` does).
fn dollar_replace_all(lines: usize) -> (usize, Duration) {
    let text: String = (0..lines)
        .map(|i| format!("Line {i}: let $x_{i}$ and $y$ be given.\n"))
        .collect();
    let edits = str_replace(&text, "$", "\\(", true).unwrap();
    let mut review = FileReview::new(text);
    review.set_turn(1);
    let started = Instant::now();
    review.on_edits(&edits, Origin::Agent { call: 1 });
    (edits.len(), started.elapsed())
}

/// A replace_all with 20k matches (every `$` of a 5000-line chapter, e.g. `$` → `\(`) must not
/// freeze the main thread for seconds. Release build: `-- --ignored regress2_replace_all`.
#[test]
#[ignore = "release timing test (D-5, fixed); run in release with --ignored regress2_replace_all"]
fn regress2_replace_all_20k_matches_is_fast() {
    dollar_replace_all(200);
    let (n, took) = dollar_replace_all(5000);
    eprintln!("replace_all of $: {n} edits, on_edits {took:?}");
    assert_eq!(n, 20_000);
    assert!(
        took < Duration::from_secs(1),
        "on_edits for {n} replace_all matches took {took:?}"
    );
}

/// A copy of the session, to take several ways from one state.
fn fork(s: &Session) -> Session {
    Session {
        review: s.review.clone(),
        text: s.text.clone(),
    }
}

/// Reject all of 5000 hunks (the D-10 case at scale), and its Ctrl+Z and Alt+U, each with its
/// recompute, must not freeze the window. Release build: `-- --ignored perf_reject`.
#[test]
#[ignore = "release timing test; run in release with --ignored perf_reject"]
fn perf_reject_all_of_5000_hunks_and_its_undo() {
    let n = 5000;
    let mut s = many_changed(n);
    let agent_text = s.text.clone();
    let t = Instant::now();
    let (rejects, replaced) = reject_everything(&mut s);
    let reject = t.elapsed();
    assert!(s.hunks().is_empty());

    let mut undone = fork(&s);
    let t = Instant::now();
    undone.undo_action(&rejects, &replaced);
    undone.recompute();
    let ctrl_z = t.elapsed();
    assert_eq!(undone.text, agent_text);
    assert_eq!(undone.hunks().len(), n);
    assert_eq!(undone.review.baseline(), s.review.baseline());

    let mut reverted = fork(&s);
    let t = Instant::now();
    let action = reverted.undo_review();
    let alt_u = t.elapsed();
    assert!(matches!(action, Some(UndoAction::Edits(e)) if e.len() == n));
    assert_eq!(reverted.text, agent_text);
    assert_eq!(reverted.hunks().len(), n);

    eprintln!("{n} hunks: Reject all {reject:?}, its Ctrl+Z {ctrl_z:?}, its Alt+U {alt_u:?}");
    for (what, took) in [("Reject all", reject), ("Ctrl+Z", ctrl_z), ("Alt+U", alt_u)] {
        assert!(
            took < Duration::from_millis(500),
            "{what} of {n} hunks took {took:?}"
        );
    }
}
