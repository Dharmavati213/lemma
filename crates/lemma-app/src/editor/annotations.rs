//! Inline equation numbers: a dim `(3.2)` at the end of each line
//! holding the `\label` of an equation — the bare number (`3.2`) for a theorem, a figure or
//! anything else, `§4` for a section — from the `.aux` file of the last build. They are short
//! on purpose: the line itself says what it is (`\begin{lemma}…`), and long lines leave
//! little room.
//!
//! **GtkSourceView `Annotations` are used (verified usable in 5.20):** an annotation provider
//! per view, one annotation of style `None` per labelled line. GtkSourceView draws them as
//! small pills right-aligned in the text area on the line's last display row, in the style
//! scheme's colours (dim in light and dark), with no widgets and no drawing code of ours. The
//! pill touches the text area's right edge, so the text ends with an en space to keep it off
//! the edge.
//!
//! **Updates.** [`refresh`] recomputes a view's numbers from the live text (the `\label`s of
//! the scanner's label arguments, so comments and verbatim are skipped) and the project index
//! (the `.aux` numbers and what each label labels); the label tools call it after their
//! checks: after typing stops, after every build (new numbers) and when the project index
//! changes; it reads the text only when the `.aux` numbers or the file's labels in the project
//! index (with their lines) changed, and hashes the `.aux` numbers only when the project index
//! has new ones (told by their `Arc`; 20k numbers take about 4 ms). Between two refreshes the
//! numbers follow the edits: lines inserted or removed above a label move its number with it,
//! without reading anything, before the next frame (the moves of one main-loop iteration, as
//! several changes of a paste, a replacement or Vim's `.` make, add the numbers again once, at
//! `HIGH_IDLE`, which runs before GTK lays out and draws). Nothing is added again when nothing
//! changed. An annotation names a GTK line, and GTK also starts a line after a lone `\r` and
//! after U+2029: while the text has such a break, the numbers below it go that many GTK lines
//! further down, and every change moves them again. Off with `[editor] equation_numbers =
//! false` (read at use time; a configuration reload refreshes every view).
//!
//! Hooks: [`attach`] / [`detach`] per editor tab (the view is held weakly; disconnect in
//! `detach`).

use super::Editor;
use crate::document::ObserverId;
use crate::labels::scan;
use crate::window::WindowState;
use lemma_syntax::{AuxInfo, FileIndex, Label, ProjectIndex};
use sourceview5::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::rc::{Rc, Weak};
use std::sync::Arc;

/// What follows each number: keeps the pill's text off the text area's edge.
const PADDING: &str = "\u{2002}";

/// Extra GTK lines above and below the visible viewport to keep live annotations materialized for.
const VIEWPORT_MARGIN: i32 = 60;

/// The numbers of one view.
struct Numbers {
    view: glib::WeakRef<super::TexView>,
    editor: Weak<Editor>,
    provider: sourceview5::AnnotationProvider,
    /// Full logical state: (0-based line, text), sorted ascending by line.
    shown: RefCell<Vec<(u32, String)>>,
    /// The GTK line of each of `shown`, where its annotation belongs (see [`gtk_lines`]).
    shown_at: RefCell<Vec<i32>>,
    /// Viewport-windowed live `Annotation` GObjects currently registered in `provider`,
    /// sorted ascending by GTK line (`i32`).
    live: RefCell<Vec<(i32, String, sourceview5::Annotation)>>,
    /// The GTK line window `first..=last` currently materialized in `live`.
    live_window: Cell<Option<(i32, i32)>>,
    /// GTK broke lines that are not `\n` lines when the numbers were last shown.
    had_gtk_breaks: Cell<bool>,
    lines_changed: RefCell<Option<ObserverId>>,
    /// Scroll / resize / map signal handlers, disconnected cleanly in [`detach`].
    scroll_handlers: RefCell<Vec<(glib::Object, glib::SignalHandlerId)>>,
    /// Coalesced idle for syncing `live` after scroll / resize / map.
    scroll_idle: RefCell<Option<glib::SourceId>>,
    /// Line changes not followed yet ((first, removed, added), in order), and the idle that
    /// follows them before the next frame.
    moves: RefCell<Vec<(u32, u32, u32)>>,
    moves_idle: RefCell<Option<glib::SourceId>>,
    /// The next [`refresh`] reads the text whatever it was computed from (a new view).
    dirty: Cell<bool>,
    /// What the numbers were computed from — the `.aux` numbers, and the file's labels with
    /// their lines in the project index (which changes when a label is added, removed, renamed
    /// or moves) — so a [`refresh`] with nothing new does not read the text.
    source: Cell<u64>,
    /// How many times the annotations state was updated (tests).
    rebuilds: Cell<u64>,
}

thread_local! {
    static VIEWS: RefCell<Vec<Rc<Numbers>>> = const { RefCell::new(Vec::new()) };
    /// The hashes of the `.aux` numbers the project indexes have (one per window), with the
    /// `Arc`s they are in (held weakly, so an address is not reused while it is listed): an
    /// index replaces them only when a build changed them.
    static AUX_HASHES: RefCell<Vec<(std::sync::Weak<AuxInfo>, u64)>> =
        const { RefCell::new(Vec::new()) };
}

/// The hash of `aux`'s numbers, computed once per `.aux` a project index has.
fn aux_hash(aux: &Arc<AuxInfo>) -> u64 {
    AUX_HASHES.with_borrow_mut(|hashes| {
        if let Some((_, hash)) = hashes
            .iter()
            .find(|(hashed, _)| std::ptr::eq(hashed.as_ptr(), Arc::as_ptr(aux)))
        {
            return *hash;
        }
        // Those no index has any more go.
        hashes.retain(|(hashed, _)| hashed.strong_count() > 0);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        aux.labels.hash(&mut hasher);
        let hash = hasher.finish();
        hashes.push((Arc::downgrade(aux), hash));
        hash
    })
}

fn lookup(editor: &Editor) -> Option<Rc<Numbers>> {
    VIEWS.with_borrow(|views| {
        views
            .iter()
            .find(|n| n.view.upgrade().as_ref() == Some(editor.view()))
            .cloned()
    })
}

/// Called for every new editor tab: LaTeX documents get the numbers.
pub fn attach(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    if !super::completion::is_latex(editor.document().path()) || lookup(editor).is_some() {
        return;
    }
    let provider = sourceview5::AnnotationProvider::new();
    let view = editor.view();
    view.annotations().add_provider(&provider);
    let numbers = Rc::new(Numbers {
        view: view.downgrade(),
        editor: Rc::downgrade(editor),
        provider,
        shown: RefCell::new(Vec::new()),
        shown_at: RefCell::new(Vec::new()),
        live: RefCell::new(Vec::new()),
        live_window: Cell::new(None),
        had_gtk_breaks: Cell::new(false),
        lines_changed: RefCell::new(None),
        scroll_handlers: RefCell::new(Vec::new()),
        scroll_idle: RefCell::new(None),
        moves: RefCell::new(Vec::new()),
        moves_idle: RefCell::new(None),
        dirty: Cell::new(true),
        source: Cell::new(0),
        rebuilds: Cell::new(0),
    });
    // Inside the change, nothing is read: the numbers only move, before the next frame.
    let weak = Rc::downgrade(&numbers);
    let id = editor
        .document()
        .connect_lines_changed(move |first, removed, added| {
            if let Some(numbers) = weak.upgrade() {
                follow_soon(&numbers, first, removed, added);
            }
        });
    numbers.lines_changed.replace(Some(id));

    let mut scroll_handlers: Vec<(glib::Object, glib::SignalHandlerId)> = Vec::new();
    if let Some(vadj) = view.vadjustment() {
        let weak = Rc::downgrade(&numbers);
        let id = vadj.connect_value_changed(move |_| {
            if let Some(numbers) = weak.upgrade() {
                queue_scroll_sync(&numbers);
            }
        });
        scroll_handlers.push((vadj.clone().upcast(), id));
        let weak = Rc::downgrade(&numbers);
        let id = vadj.connect_changed(move |_| {
            if let Some(numbers) = weak.upgrade() {
                queue_scroll_sync(&numbers);
            }
        });
        scroll_handlers.push((vadj.upcast(), id));
    }
    let weak = Rc::downgrade(&numbers);
    let id = view.connect_map(move |_| {
        if let Some(numbers) = weak.upgrade() {
            queue_scroll_sync(&numbers);
        }
    });
    scroll_handlers.push((view.clone().upcast(), id));
    numbers.scroll_handlers.replace(scroll_handlers);

    VIEWS.with_borrow_mut(|views| {
        views.retain(|n| n.view.upgrade().is_some());
        views.push(numbers);
    });
    refresh(state, editor);
}

/// Called when an editor tab closes.
pub fn detach(_state: &Rc<WindowState>, editor: &Rc<Editor>) {
    let Some(numbers) = lookup(editor) else {
        return;
    };
    VIEWS.with_borrow_mut(|views| views.retain(|n| !Rc::ptr_eq(n, &numbers)));
    if let Some(id) = numbers.lines_changed.take() {
        editor.document().disconnect(id);
    }
    if let Some(idle) = numbers.moves_idle.take() {
        idle.remove();
    }
    if let Some(idle) = numbers.scroll_idle.take() {
        idle.remove();
    }
    for (object, id) in numbers.scroll_handlers.borrow_mut().drain(..) {
        object.disconnect(id);
    }
    numbers.live.borrow_mut().clear();
    numbers.live_window.set(None);
    numbers.provider.remove_all();
    editor
        .view()
        .annotations()
        .remove_provider(&numbers.provider);
}

/// Lines `first..first + removed` were replaced by `added` lines (inside the buffer's change):
/// the numbers move at `HIGH_IDLE`, before the next frame, with the other changes made until
/// then.
fn follow_soon(numbers: &Rc<Numbers>, first: u32, removed: u32, added: u32) {
    // While GTK breaks lines that are not `\n` lines, the change may have added or removed one.
    if removed == added && !numbers.had_gtk_breaks.get() && !gtk_breaks(numbers) {
        return;
    }
    let mut moves = numbers.moves.borrow_mut();
    // Nothing shown moves unless a change before reaches it (the last number is the lowest).
    if moves.is_empty()
        && numbers
            .shown
            .borrow()
            .last()
            .is_none_or(|(line, _)| *line < first)
    {
        return;
    }
    moves.push((first, removed, added));
    if numbers.moves_idle.borrow().is_some() {
        return;
    }
    let weak = Rc::downgrade(numbers);
    let idle = glib::idle_add_local_full(glib::Priority::HIGH_IDLE, move || {
        if let Some(numbers) = weak.upgrade() {
            numbers.moves_idle.take();
            follow(&numbers);
        }
        glib::ControlFlow::Break
    });
    numbers.moves_idle.replace(Some(idle));
}

/// Moves the numbers in place with the line changes made since the last time, in order: each
/// `(first, removed, added)` replaced lines `first..first + removed` by `added` lines.
/// Updates `shown` and `shown_at` without cloning strings, then syncs only the viewport window.
fn follow(numbers: &Numbers) {
    let moves = numbers.moves.take();
    if moves.is_empty() {
        return;
    }
    let has_breaks = numbers.had_gtk_breaks.get() || gtk_breaks(numbers);
    if !has_breaks {
        let mut changed = false;
        {
            let mut shown = numbers.shown.borrow_mut();
            let mut shown_at = numbers.shown_at.borrow_mut();
            debug_assert_eq!(shown.len(), shown_at.len());
            for (first, removed, added) in moves {
                let start_idx = shown.partition_point(|(line, _)| *line < first);
                let mut write = start_idx;
                for read in start_idx..shown.len() {
                    let line = shown[read].0;
                    let next = if line < first + removed {
                        // A changed line keeps its number while it still exists.
                        (line - first < added).then_some(line)
                    } else {
                        Some(line + added - removed)
                    };
                    if let Some(new_line) = next {
                        if new_line != line {
                            changed = true;
                        }
                        if write != read {
                            shown.swap(write, read);
                            shown_at[write] = shown_at[read];
                        }
                        shown[write].0 = new_line;
                        shown_at[write] = i32::try_from(new_line).unwrap_or(-1);
                        write += 1;
                    } else {
                        changed = true;
                    }
                }
                shown.truncate(write);
                shown_at.truncate(write);
            }
        }
        if changed {
            numbers.rebuilds.set(numbers.rebuilds.get() + 1);
            sync_live(numbers);
        }
        return;
    }

    // Rare path: lone `\r` or U+2029 breaks exist (or existed before this edit).
    let mut changed = false;
    {
        let mut shown = numbers.shown.borrow_mut();
        for (first, removed, added) in moves {
            shown.retain_mut(|(line, _)| {
                if *line < first {
                    true
                } else if *line < first + removed {
                    let keep = *line - first < added;
                    if !keep {
                        changed = true;
                    }
                    keep
                } else {
                    let new_line = *line + added - removed;
                    if new_line != *line {
                        changed = true;
                        *line = new_line;
                    }
                    true
                }
            });
        }
    }
    let at = gtk_lines(numbers, &numbers.shown.borrow());
    if changed || *numbers.shown_at.borrow() != at {
        numbers.shown_at.replace(at);
        numbers.rebuilds.set(numbers.rebuilds.get() + 1);
        sync_live(numbers);
    }
}

/// Replaces the logical annotations with `wanted` (nothing happens when they are already shown),
/// then syncs only the viewport window to `provider`.
fn show(numbers: &Numbers, wanted: Vec<(u32, String)>) {
    let at = gtk_lines(numbers, &wanted);
    if *numbers.shown.borrow() == wanted && *numbers.shown_at.borrow() == at {
        return;
    }
    numbers.shown.replace(wanted);
    numbers.shown_at.replace(at);
    numbers.rebuilds.set(numbers.rebuilds.get() + 1);
    sync_live(numbers);
}

/// The GTK line range `first..=last` (inclusive) to materialize live annotations for.
/// Returns `None` if the view is gone.
fn viewport_window(numbers: &Numbers) -> Option<(i32, i32)> {
    let view = numbers.view.upgrade()?;
    let rect = view.visible_rect();
    if rect.height() <= 0 || rect.width() <= 0 {
        // Not laid out yet: materialize around the cursor so the first frame already has pills.
        let cursor = numbers
            .editor
            .upgrade()
            .map(|e| {
                let buf = e.buffer();
                buf.iter_at_mark(&buf.get_insert()).line()
            })
            .unwrap_or(0);
        let first = cursor.saturating_sub(VIEWPORT_MARGIN).max(0);
        let last = cursor.saturating_add(VIEWPORT_MARGIN + 80);
        return Some((first, last));
    }
    let (top, _) = view.line_at_y(rect.y());
    let (bottom, _) = view.line_at_y(rect.y() + rect.height() - 1);
    let top_line = top.line().max(0);
    // Guard against unmeasured lines collapsing into `visible_rect` right after a huge insert.
    let max_span = (rect.height() / 6).max(120);
    let bottom_line = bottom
        .line()
        .max(top_line)
        .min(top_line.saturating_add(max_span));
    let first = top_line.saturating_sub(VIEWPORT_MARGIN).max(0);
    let last = bottom_line.saturating_add(VIEWPORT_MARGIN);
    Some((first, last))
}

/// Coalesces scroll / resize / map updates to run before the next frame.
fn queue_scroll_sync(numbers: &Rc<Numbers>) {
    if numbers.shown.borrow().is_empty() && numbers.live.borrow().is_empty() {
        return;
    }
    if numbers.scroll_idle.borrow().is_some() {
        return;
    }
    let weak = Rc::downgrade(numbers);
    let idle = glib::idle_add_local_full(glib::Priority::HIGH_IDLE, move || {
        if let Some(numbers) = weak.upgrade() {
            numbers.scroll_idle.take();
            if let Some(window) = viewport_window(&numbers)
                && numbers.live_window.get() != Some(window)
            {
                sync_live(&numbers);
            }
        }
        glib::ControlFlow::Break
    });
    numbers.scroll_idle.replace(Some(idle));
}

/// Syncs `numbers.provider` and `numbers.live` to the slice of `shown` / `shown_at` within
/// `[first - margin, last + margin]` using a two-pointer merge-diff, with a `remove_all()` fast
/// path whenever 0 existing live annotations survive.
fn sync_live(numbers: &Numbers) {
    if let Some(idle) = numbers.scroll_idle.take() {
        idle.remove();
    }
    let Some((win_first, win_last)) = viewport_window(numbers) else {
        return;
    };
    let shown = numbers.shown.borrow();
    let shown_at = numbers.shown_at.borrow();
    let valid_len = shown_at.iter().rposition(|&l| l >= 0).map_or(0, |i| i + 1);
    let valid_at = &shown_at[..valid_len];
    let lo = valid_at.partition_point(|&l| l < win_first);
    let hi = valid_at.partition_point(|&l| l <= win_last);

    let mut live = numbers.live.borrow_mut();
    if lo == hi {
        if !live.is_empty() {
            numbers.provider.remove_all();
            live.clear();
        }
        numbers.live_window.set(Some((win_first, win_last)));
        return;
    }

    // Check whether any existing live entry survives verbatim (same GTK line and same text).
    let any_survives = if live.is_empty() {
        false
    } else {
        let mut i = 0usize;
        let mut k = lo;
        let mut found = false;
        while i < live.len() && k < hi {
            match live[i].0.cmp(&shown_at[k]) {
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => k += 1,
                std::cmp::Ordering::Equal => {
                    if live[i].1 == shown[k].1 {
                        found = true;
                        break;
                    }
                    i += 1;
                    k += 1;
                }
            }
        }
        found
    };

    if !any_survives {
        if !live.is_empty() {
            numbers.provider.remove_all();
            live.clear();
        }
        live.reserve(hi - lo);
        for k in lo..hi {
            let line = shown_at[k];
            let text = &shown[k].1;
            let ann = sourceview5::Annotation::new(
                Some(&format!("{text}{PADDING}")),
                None::<gio::Icon>,
                line,
                sourceview5::AnnotationStyle::None,
            );
            numbers.provider.add_annotation(&ann);
            live.push((line, text.clone(), ann));
        }
        numbers.live_window.set(Some((win_first, win_last)));
        return;
    }

    // Two-pointer merge-diff: preserve surviving annotations, remove stale ones, add new ones.
    let old_live = std::mem::take(&mut *live);
    let mut old_iter = old_live.into_iter().peekable();
    let mut next_live = Vec::with_capacity(hi - lo);
    for k in lo..hi {
        let want_line = shown_at[k];
        let want_text = &shown[k].1;
        while old_iter
            .peek()
            .is_some_and(|(old_line, _, _)| *old_line < want_line)
        {
            let (_, _, ann) = old_iter.next().unwrap();
            numbers.provider.remove_annotation(&ann);
        }
        if old_iter
            .peek()
            .is_some_and(|(old_line, old_text, _)| *old_line == want_line && old_text == want_text)
        {
            next_live.push(old_iter.next().unwrap());
            continue;
        }
        if old_iter
            .peek()
            .is_some_and(|(old_line, _, _)| *old_line == want_line)
        {
            let (_, _, ann) = old_iter.next().unwrap();
            numbers.provider.remove_annotation(&ann);
        }
        let ann = sourceview5::Annotation::new(
            Some(&format!("{want_text}{PADDING}")),
            None::<gio::Icon>,
            want_line,
            sourceview5::AnnotationStyle::None,
        );
        numbers.provider.add_annotation(&ann);
        next_live.push((want_line, want_text.clone(), ann));
    }
    for (_, _, ann) in old_iter {
        numbers.provider.remove_annotation(&ann);
    }
    *live = next_live;
    numbers.live_window.set(Some((win_first, win_last)));
}

/// True when GTK numbers the lines of `numbers`' buffer otherwise than `LineIndex`: GTK also
/// ends a line after a lone `\r` and after U+2029.
fn gtk_breaks(numbers: &Numbers) -> bool {
    numbers
        .editor
        .upgrade()
        .is_some_and(|editor| !editor.document().gtk_lines_match())
}

/// The GTK lines of the (`\n`) lines of `wanted`, where their annotations go (-1 for a line
/// GTK cannot number): each lone `\r` or U+2029 before a line moves it down a GTK line. They are
/// found in one copy of the text while there are any ([`Numbers::had_gtk_breaks`]).
fn gtk_lines(numbers: &Numbers, wanted: &[(u32, String)]) -> Vec<i32> {
    let breaks = gtk_breaks(numbers);
    numbers.had_gtk_breaks.set(breaks);
    let editor = numbers
        .editor
        .upgrade()
        .filter(|_| breaks && !wanted.is_empty());
    let Some(editor) = editor else {
        return wanted
            .iter()
            .map(|(line, _)| i32::try_from(*line).unwrap_or(-1))
            .collect();
    };
    let text = crate::document::buffer_text(editor.buffer());
    let bytes = text.as_bytes();
    let at: Vec<usize> = text
        .match_indices(['\r', '\u{2029}'])
        .map(|(i, _)| i)
        .filter(|&i| bytes[i] != b'\r' || bytes.get(i + 1) != Some(&b'\n'))
        .collect();
    let index = editor.document().line_index();
    wanted
        .iter()
        .map(|(line, _)| {
            let start = if *line < index.line_count() {
                index.line_start(*line)
            } else {
                index.text_len()
            };
            let extra = at.partition_point(|&i| i < start);
            usize::try_from(*line)
                .ok()
                .and_then(|line| i32::try_from(line + extra).ok())
                .unwrap_or(-1)
        })
        .collect()
}

/// Recomputes `editor`'s numbers from its live text and the project index when either changed
/// in a way that matters (see the module docs).
pub fn refresh(state: &WindowState, editor: &Editor) {
    let Some(numbers) = lookup(editor) else {
        return;
    };
    if numbers.editor.upgrade().is_none() {
        return;
    }
    if !state.config.editor.equation_numbers {
        numbers.moves.borrow_mut().clear();
        show(&numbers, Vec::new());
        numbers.source.set(0);
        return;
    }
    let doc = editor.document();
    if !doc.has_line_states() {
        return;
    }
    let index = state.workspace.index.borrow();
    if index.aux.labels.is_empty() {
        numbers.moves.borrow_mut().clear();
        show(&numbers, Vec::new());
        numbers.source.set(0);
        return;
    }
    // Nothing new since the last time: the numbers follow the edits already.
    let path = doc.path();
    let file = index
        .files
        .get(path)
        .or_else(|| index.files.get(&crate::workspace::normalize(path)))
        .cloned();
    let source = {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        aux_hash(&index.aux).hash(&mut hasher);
        if let Some(file) = &file {
            for label in &file.labels {
                (&label.name, &label.env, label.line).hash(&mut hasher);
            }
        }
        hasher.finish().max(1)
    };
    if !numbers.dirty.get() && numbers.source.get() == source {
        return;
    }
    numbers.dirty.set(false);
    numbers.source.set(source);
    // The live text has the line changes not followed yet.
    numbers.moves.borrow_mut().clear();
    // The labels of the live text, by line. When the file is indexed and GTK line numbers match
    // `\n` lines, read only the lines of `file.labels` via `doc.line_text(line)` instead of
    // copying the full buffer; fall back to scanning the whole text if the file is not yet
    // indexed, GTK line numbers diverge, or a label moved lines since the last index pass.
    let labels: Vec<(u32, String)> = {
        let fast = file
            .as_deref()
            .filter(|_| doc.gtk_lines_match())
            .and_then(|file| {
                let states = doc.line_states.borrow();
                let states = states.as_ref()?;
                let mut tokens = Vec::new();
                let mut out = Vec::new();
                let mut last_line = None;
                for label in &file.labels {
                    if last_line == Some(label.line) {
                        continue;
                    }
                    last_line = Some(label.line);
                    let line_text = doc.line_text(label.line)?;
                    tokens.clear();
                    states.tokens(label.line, &line_text, &mut tokens);
                    for token in tokens
                        .iter()
                        .filter(|t| t.kind == lemma_syntax::TokenKind::LabelArg)
                    {
                        for (_, name) in scan::token_items(&line_text, token) {
                            out.push((label.line, name.to_owned()));
                        }
                    }
                }
                (out.len() >= file.labels.len()).then_some(out)
            });
        fast.unwrap_or_else(|| {
            doc.with_text(|text| {
                let states = doc.line_states.borrow();
                let Some(states) = states.as_ref() else {
                    return Vec::new();
                };
                let line_index = doc.line_index();
                let mut tokens = Vec::new();
                let mut out = Vec::new();
                let mut last_line = None;
                for (at, _) in text.match_indices("\\label") {
                    let line = line_index.line_of(at);
                    if last_line == Some(line) {
                        continue;
                    }
                    last_line = Some(line);
                    let range = line_index.line_range(line);
                    let line_text = &text[range];
                    tokens.clear();
                    states.tokens(line, line_text, &mut tokens);
                    for token in tokens
                        .iter()
                        .filter(|t| t.kind == lemma_syntax::TokenKind::LabelArg)
                    {
                        for (_, name) in scan::token_items(line_text, token) {
                            out.push((line, name.to_owned()));
                        }
                    }
                }
                out
            })
        })
    };
    let wanted = numbers_for(&index, file.as_deref(), labels);
    drop(index);
    show(&numbers, wanted);
}

/// The numbers shown for `labels`, the `\label`s of a file's live text ((0-based line, name) in
/// line order), with `file` its entry in the project index: the annotation of each label that
/// the `.aux` numbers, from what it labels (from `file`, else from wherever the project has it),
/// those of one line joined with " · ". Each lookup goes through maps built once, so a file
/// with thousands of labels costs no more per label than one with a few.
pub fn numbers_for(
    index: &ProjectIndex,
    file: Option<&FileIndex>,
    labels: Vec<(u32, String)>,
) -> Vec<(u32, String)> {
    // The file's labels by name (the first of a name, as a search finds it); the project's only
    // for a label that is not in the file.
    let mut own: HashMap<&str, &Label> = HashMap::new();
    for label in file.iter().flat_map(|f| &f.labels) {
        own.entry(label.name.as_str()).or_insert(label);
    }
    let mut project = None;
    let namer = scan::LabelNamer::new(index);
    let mut wanted: Vec<(u32, String)> = Vec::new();
    for (line, name) in labels {
        if !index.aux.labels.contains_key(&name) {
            continue;
        }
        let found = match (file, own.get(name.as_str())) {
            (Some(file), Some(label)) => Some((file, *label)),
            _ => project
                .get_or_insert_with(|| scan::labels_by_name(index))
                .get(name.as_str())
                .map(|&(_, file, label)| (file, label)),
        };
        let Some((file_index, label)) = found else {
            continue;
        };
        let Some(text) = namer.info(file_index, label).annotation() else {
            continue;
        };
        match wanted.last_mut() {
            Some((last, shown)) if *last == line => {
                shown.push_str(" · ");
                shown.push_str(&text);
            }
            _ => wanted.push((line, text)),
        }
    }
    wanted
}

/// The numbers `editor` shows: (0-based line, text) by line (tests).
pub fn shown(editor: &Editor) -> Vec<(u32, String)> {
    lookup(editor).map_or_else(Vec::new, |n| n.shown.borrow().clone())
}

/// The GTK lines `editor`'s numbers are drawn on, in the order of [`shown`] (tests).
pub fn shown_gtk_lines(editor: &Editor) -> Vec<i32> {
    lookup(editor).map_or_else(Vec::new, |n| n.shown_at.borrow().clone())
}

/// How many times `editor`'s numbers were added again (tests).
pub fn rebuilds(editor: &Editor) -> u64 {
    lookup(editor).map_or(0, |n| n.rebuilds.get())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemma_syntax::index_file;
    use std::path::PathBuf;
    use std::sync::Arc;

    #[test]
    fn numbers_of_labels_by_line() {
        let main = "\\documentclass{article}\n\\newtheorem{theorem}{Theorem}[section]\n\
                    \\begin{document}\n\\section{Intro}\\label{sec:intro}\n\
                    \\begin{theorem}\\label{thm:main}\nT\n\\end{theorem}\n\
                    \\begin{align}\na \\label{eq:a}\\\\ b \\label{eq:b}\n\\end{align}\n\
                    \\label{none}\n\\input{ch}\n\\end{document}\n";
        let mut index = ProjectIndex::default();
        index.update_file(PathBuf::from("/p/main.tex"), Arc::new(index_file(main)));
        index.update_file(
            PathBuf::from("/p/ch.tex"),
            Arc::new(index_file("\\section{Chapter}\\label{sec:ch}\n")),
        );
        index.aux = Arc::new(lemma_syntax::parse_aux(
            "\\newlabel{sec:intro}{{1}{1}}\n\\newlabel{thm:main}{{1.1}{1}}\n\
             \\newlabel{eq:a}{{1}{1}}\n\\newlabel{eq:b}{{2}{1}}\n\\newlabel{sec:ch}{{2}{2}}\n",
        ));
        let file = index.files[&PathBuf::from("/p/main.tex")].clone();
        // The live text: the labels of the index plus one only the project knows (`sec:ch`
        // moved here since the last indexing) and one the build did not number.
        let labels = vec![
            (3, "sec:intro".to_owned()),
            (4, "thm:main".to_owned()),
            (8, "eq:a".to_owned()),
            (8, "eq:b".to_owned()),
            (10, "none".to_owned()),
            (11, "sec:ch".to_owned()),
        ];
        assert_eq!(
            numbers_for(&index, Some(&file), labels.clone()),
            vec![
                (3, "§1".to_owned()),
                (4, "1.1".to_owned()),
                (8, "(1) · (2)".to_owned()),
                (11, "§2".to_owned()),
            ]
        );
        // Without the file's entry, everything comes from the project.
        assert_eq!(numbers_for(&index, None, labels).len(), 4);
    }
}
