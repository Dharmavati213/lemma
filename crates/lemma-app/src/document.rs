//! Document text (open GtkSourceView buffer or closed shadow String), line index, scanner states,
//! edit pipeline, and observer hooks.

use crate::hooks::{HookId, Hooks};
use crate::saver::{self, DiskState, SaveError, Saver};
use crate::ui::SignalGroup;
use gtk::prelude::*;
use lemma_core::{LineIndex, Origin, TextEdit};
use lemma_review::FileReview;
use lemma_syntax::{Context, LineStates, Lines, ScanConfig, StrLines};
use sourceview5::prelude::*;
use std::borrow::Cow;
use std::cell::{Cell, OnceCell, Ref, RefCell};
use std::fmt;
use std::future::Future;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

macro_rules! compact { ($($it:tt)*) => { $($it)* }; }

pub const ASYNC_SCAN_LINES: u32 = 10_000;
pub type DocRef = Rc<Document>;

enum DocKind {
    Open { buffer: sourceview5::Buffer },
    Closed { shadow: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ObserverId(HookId);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditError {
    InvalidRange(TextEdit),
    NotDescending,
    NulCharacter,
    Conflict(TextEdit),
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRange(e) => write!(f, "edit range {:?} does not fit the text", e.range),
            Self::NotDescending => f.write_str("edits must be descending and non-overlapping"),
            Self::NulCharacter => f.write_str("the text contains a NUL character (U+0000)"),
            Self::Conflict(e) => write!(
                f,
                "the text at {:?} changed before the edit could be applied",
                e.range
            ),
        }
    }
}
impl std::error::Error for EditError {}

type EditObs = dyn Fn(&Document, &TextEdit, Origin);
type ApplyObs = dyn Fn(&Document, &[TextEdit], Origin);
type EditRun = (Origin, Vec<TextEdit>);
type Delta = (u32, u32, u32);

#[derive(Default)]
struct Observers {
    edit: Hooks<EditObs>,
    lines: Hooks<dyn Fn(u32, u32, u32)>,
    hunks: Hooks<dyn Fn()>,
    retag: Hooks<dyn Fn(Range<u32>)>,
    changed: Hooks<EditObs>,
    apply: Hooks<ApplyObs>,
}

#[derive(Default)]
struct DocMeta {
    pending_scan: RefCell<Option<(u64, Option<Delta>)>>,
    scan_gen: Cell<u64>,
    origin_before_history: Cell<Option<Origin>>,
    review_edits: RefCell<Option<Vec<EditRun>>>,
    version: Cell<u64>,
    pending: RefCell<Option<(TextEdit, Delta)>>,
    user_action_open: Cell<bool>,
    closing_changes: RefCell<Option<Vec<TextEdit>>>,
    saved_in_action: Cell<Option<u64>>,
    handlers: RefCell<SignalGroup>,
}

pub struct Document {
    path: PathBuf,
    kind: RefCell<DocKind>,
    line_index: RefCell<LineIndex>,
    pub line_states: RefCell<Option<LineStates>>,
    scan_config: RefCell<Arc<ScanConfig>>,
    origin: Cell<Origin>,
    pub review: RefCell<Option<FileReview>>,
    pub(crate) saver: Saver,
    saved_version: Cell<Option<u64>>,
    meta: DocMeta,
    obs: Observers,
}

macro_rules! connect_hook {
    ($($fn_name:ident => $field:ident : Fn($($arg:ty),*);)*) => {
        $(pub fn $fn_name(&self, f: impl Fn($($arg),*) + 'static) -> ObserverId { ObserverId(self.obs.$field.add(Rc::new(f))) })*
    };
}

impl Document {
    compact! {
        pub fn new_open(path: PathBuf, buffer: sourceview5::Buffer, _f: sourceview5::File) -> DocRef { Self::new_open_with_scan(path, buffer, Arc::new(ScanConfig::default())) }
        pub fn new_open_with_scan(path: PathBuf, buffer: sourceview5::Buffer, scan: Arc<ScanConfig>) -> DocRef { Self::new_open_with_scan_text(path, buffer, scan, None) }
        pub fn new_closed(path: PathBuf, text: String) -> DocRef { let i = LineIndex::new(&text); Rc::new(Self::new(path, DocKind::Closed { shadow: text }, i)) }
        pub fn path(&self) -> &Path { &self.path }
        pub fn display_name(&self) -> String { crate::fsutil::display_name(&self.path) }
        pub fn is_open(&self) -> bool { matches!(&*self.kind.borrow(), DocKind::Open { .. }) }
        pub fn version(&self) -> u64 { self.meta.version.get() }
        pub fn text(&self) -> String { self.with_text(str::to_owned) }
        pub fn line_index(&self) -> Ref<'_, LineIndex> { self.line_index.borrow() }
        pub fn len_bytes(&self) -> usize { self.line_index.borrow().text_len() }
        pub fn origin(&self) -> Origin { self.origin.get() }
        pub fn is_own_write(&self, hash: u64) -> bool { self.saver.is_own_write(hash) }
        pub fn charset(&self) -> Option<String> { self.saver.charset() }
        pub fn convert_to_utf8(&self) { self.saver.write_as_utf8(); }
        pub fn scan_config(&self) -> Arc<ScanConfig> { self.scan_config.borrow().clone() }
        pub fn has_line_states(&self) -> bool { self.line_states.borrow().is_some() }
        pub fn context_at(&self, iter: &gtk::TextIter) -> Context { self.context_at_byte(self.byte_offset(iter)) }
        pub fn buffer(&self) -> Option<sourceview5::Buffer> { match &*self.kind.borrow() { DocKind::Open { buffer } => Some(buffer.clone()), DocKind::Closed { .. } => None } }
        pub fn is_dirty(&self) -> bool { match &*self.kind.borrow() { DocKind::Open { buffer } => buffer.is_modified(), DocKind::Closed { .. } => self.saved_version.get() != Some(self.version()) } }
        pub fn with_text<R>(&self, f: impl FnOnce(&str) -> R) -> R { let b = match &*self.kind.borrow() { DocKind::Closed { shadow } => return f(shadow), DocKind::Open { buffer } => buffer.clone() }; f(&buffer_text(&b)) }
        pub(crate) fn gtk_lines_match(&self) -> bool { match &*self.kind.borrow() { DocKind::Open { buffer } => gtk_lines_match(buffer, &self.line_index.borrow()), DocKind::Closed { .. } => true } }
        pub fn with_origin<R>(&self, origin: Origin, f: impl FnOnce() -> R) -> R { let p = self.origin.replace(origin); let _g = Guard::new(|| self.origin.set(p)); f() }
        pub fn save(self: &Rc<Self>) -> impl Future<Output = Result<(), SaveError>> + use<> { self.saver.request(self, false) }
        pub fn save_overwriting(self: &Rc<Self>) -> impl Future<Output = Result<(), SaveError>> + use<> { self.saver.request(self, true) }
        pub fn unwritable_chars(&self) -> Vec<char> { self.charset().map_or_else(Vec::new, |cs| self.with_text(|t| saver::unwritable(t, &cs))) }
        pub fn settle_user_action(&self) { if self.meta.user_action_open.get() && let Some(b) = self.buffer() { b.end_user_action(); b.begin_user_action(); } }
        pub fn notify_hunks_changed(&self) { for f in self.obs.hunks.snapshot() { f(); } }
        pub fn disconnect(&self, id: ObserverId) { let _ = self.obs.edit.remove(id.0) || self.obs.lines.remove(id.0) || self.obs.hunks.remove(id.0) || self.obs.retag.remove(id.0) || self.obs.changed.remove(id.0) || self.obs.apply.remove(id.0); }
        pub fn context_at_byte(&self, offset: usize) -> Context { if self.line_states.borrow().is_none() { return Context::Text; } let (l, c) = self.line_index.borrow().position(offset); self.line_text(l).map_or(Context::Text, |t| self.context_at_line_col(l, &t, c)) }
        pub fn context_at_line_col(&self, line: u32, line_text: &str, col: u32) -> Context { self.line_states.borrow().as_ref().map_or(Context::Text, |s| s.context_at(line, line_text, col)) }
        fn scan_str(&self, cfg: Arc<ScanConfig>, text: &str) -> LineStates { let mut st = LineStates::new(cfg); st.rebuild(&StrLines { text, index: &self.line_index.borrow() }); st }
        fn notify_retag(&self, lines: Range<u32>) { for f in self.obs.retag.snapshot() { f(lines.clone()); } }
    }

    connect_hook! {
        connect_edit => edit : Fn(&Document, &TextEdit, Origin);
        connect_lines_changed => lines : Fn(u32, u32, u32);
        connect_hunks_changed => hunks : Fn();
        connect_changed => changed : Fn(&Document, &TextEdit, Origin);
        connect_retag => retag : Fn(Range<u32>);
        connect_before_apply => apply : Fn(&Document, &[TextEdit], Origin);
    }

    /// Reuses `initial_text` when known (zero GTK copy-back); else copies `buffer_text` once for
    /// both `LineIndex::new` and `LineStates::rebuild`.
    pub(crate) fn new_open_with_scan_text(
        path: PathBuf,
        buffer: sourceview5::Buffer,
        scan: Arc<ScanConfig>,
        initial_text: Option<&str>,
    ) -> DocRef {
        compact! {
            let owned;
            let text = match initial_text { Some(t) => t, None => { owned = buffer_text(&buffer); owned.as_str() } };
            let doc = Rc::new(Self::new(path, DocKind::Open { buffer: buffer.clone() }, LineIndex::new(text)));
            doc.scan_config.replace(scan);
            doc.connect_buffer(&buffer);
            doc.start_line_states_with(Some(text));
            doc
        }
    }

    fn new(path: PathBuf, kind: DocKind, index: LineIndex) -> Self {
        Self {
            path,
            kind: RefCell::new(kind),
            line_index: RefCell::new(index),
            line_states: RefCell::new(None),
            scan_config: RefCell::new(Arc::new(ScanConfig::default())),
            origin: Cell::new(Origin::User),
            review: RefCell::new(None),
            saver: Saver::new(),
            saved_version: Cell::new(Some(0)),
            meta: DocMeta::default(),
            obs: Observers::default(),
        }
    }

    pub fn byte_offset(&self, iter: &gtk::TextIter) -> usize {
        compact! {
            let (buf, idx) = (iter.buffer(), self.line_index.borrow());
            if gtk_lines_match(&buf, &idx) {
                idx.offset(u32::try_from(iter.line()).unwrap_or(0), u32::try_from(iter.line_index()).unwrap_or(0))
            } else {
                buf.slice(&buf.start_iter(), iter, true).len()
            }
        }
    }

    pub fn iter_at_byte(&self, byte: usize) -> Option<gtk::TextIter> {
        compact! {
            let buf = self.buffer()?;
            let idx = self.line_index.borrow();
            let len = idx.text_len();
            if byte > len { return None; }
            if byte == 0 { return Some(buf.start_iter()); }
            if byte == len { return Some(buf.end_iter()); }
            if !gtk_lines_match(&buf, &idx) {
                drop(idx);
                let chars = buffer_text(&buf).get(..byte)?.chars().count();
                return Some(buf.iter_at_offset(i32::try_from(chars).ok()?));
            }
            let (line, col) = idx.position(byte);
            let (start, slice) = line_slice(&buf, &idx, line)?;
            drop(idx);
            if col == 0 { return Some(start); }
            let (col_u, col_i, line_i) = (col as usize, i32::try_from(col).ok()?, i32::try_from(line).ok()?);
            if let Some(t) = &slice && !t.is_char_boundary(col_u) { return None; }
            buf.iter_at_line_index(line_i, col_i).or_else(|| {
                let mut it = start;
                let chars = match &slice { None => col_i, Some(t) => i32::try_from(t[..col_u].chars().count()).ok()? };
                it.forward_chars(chars);
                Some(it)
            })
        }
    }

    pub fn apply_edits(&self, edits: &[TextEdit], origin: Origin) -> Result<(), EditError> {
        compact! {
            if !edits.windows(2).all(|w| w[1].range.end <= w[0].range.start) { return Err(EditError::NotDescending); }
            self.check_edits(edits)?;
            if edits.is_empty() { return Ok(()); }
            let buf = self.buffer();
            let closed = buf.as_ref().filter(|_| origin != Origin::User && self.meta.user_action_open.get()).map(|b| self.close_user_action(b));
            let moved;
            let edits = match &closed {
                Some((_, ch)) if !ch.is_empty() => {
                    moved = move_past(edits, ch).map_err(EditError::Conflict)?;
                    self.check_edits(&moved)?;
                    &moved[..]
                }
                _ => edits,
            };
            for f in self.obs.apply.snapshot() { f(self, edits, origin); }
            self.with_origin(origin, || {
                let rev = self.review.borrow().is_some() && self.meta.review_edits.borrow().is_none();
                if rev { self.meta.review_edits.replace(Some(Vec::new())); }
                let _clear = Guard::new(|| if rev { self.meta.review_edits.replace(None); });
                match &buf {
                    Some(b) => {
                        b.begin_user_action();
                        let _end = Guard::new(|| b.end_user_action());
                        for e in edits {
                            if !e.range.is_empty() && let (Some(mut s), Some(mut end)) = (self.iter_at_byte(e.range.start), self.iter_at_byte(e.range.end)) {
                                b.delete(&mut s, &mut end);
                            }
                            if !e.text.is_empty() && let Some(mut at) = self.iter_at_byte(e.range.start) {
                                b.insert(&mut at, &e.text);
                            }
                        }
                    }
                    None => self.apply_to_shadow(edits),
                }
                if rev {
                    for (orig, run) in self.meta.review_edits.take().unwrap_or_default() {
                        crate::review_ui::before_edits(self, &run, orig);
                    }
                }
            });
            Ok(())
        }
    }

    fn close_user_action(&self, buf: &sourceview5::Buffer) -> (impl Drop + use<>, Vec<TextEdit>) {
        compact! {
            let outer = self.meta.closing_changes.replace(Some(Vec::new()));
            buf.end_user_action();
            let b = buf.clone();
            let reopen = Guard::new(move || b.begin_user_action());
            let ch = self.meta.closing_changes.replace(outer).unwrap_or_default();
            if let Some(o) = self.meta.closing_changes.borrow_mut().as_mut() { o.extend_from_slice(&ch); }
            (reopen, ch)
        }
    }

    fn apply_to_shadow(&self, edits: &[TextEdit]) {
        compact! {
            let edits: Vec<_> = edits.iter().filter(|e| !(e.range.is_empty() && e.text.is_empty())).collect();
            let deltas: Vec<_> = { let idx = self.line_index.borrow(); edits.iter().map(|e| idx.line_delta(e)).collect() };
            if let DocKind::Closed { shadow } = &mut *self.kind.borrow_mut() {
                let added: usize = edits.iter().map(|e| e.text.len()).sum();
                let (mut text, mut pos) = (String::with_capacity(shadow.len() + added), 0);
                for e in edits.iter().rev() {
                    text.push_str(&shadow[pos..e.range.start]);
                    text.push_str(&e.text);
                    pos = e.range.end;
                }
                text.push_str(&shadow[pos..]);
                self.line_index.replace(LineIndex::new(&text));
                *shadow = text;
            }
            for (edit, delta) in edits.into_iter().zip(deltas) { self.report_before(edit); self.report_after(edit, delta); }
        }
    }

    fn check_edits(&self, edits: &[TextEdit]) -> Result<(), EditError> {
        compact! {
            if edits.iter().any(|e| e.text.contains('\0')) { return Err(EditError::NulCharacter); }
            if edits.is_empty() { return Ok(()); }
            let buf = match &*self.kind.borrow() {
                DocKind::Closed { shadow } => {
                    for e in edits {
                        let r = &e.range;
                        if r.start > r.end || r.end > shadow.len() || !shadow.is_char_boundary(r.start) || !shadow.is_char_boundary(r.end) {
                            return Err(EditError::InvalidRange(e.clone()));
                        }
                    }
                    return Ok(());
                }
                DocKind::Open { buffer } => buffer.clone(),
            };
            let len = self.len_bytes();
            for e in edits {
                if e.range.start > e.range.end || e.range.end > len { return Err(EditError::InvalidRange(e.clone())); }
            }
            let idx = self.line_index.borrow();
            if !gtk_lines_match(&buf, &idx) {
                drop(idx);
                let t = buffer_text(&buf);
                for e in edits {
                    if !t.is_char_boundary(e.range.start) || !t.is_char_boundary(e.range.end) { return Err(EditError::InvalidRange(e.clone())); }
                }
                return Ok(());
            }
            let mut cache: Option<(u32, Option<glib::GString>)> = None;
            let mut ok_at = |off: usize| -> bool {
                if off == 0 || off == len { return true; }
                let (line, col) = idx.position(off);
                if col == 0 { return true; }
                let col = col as usize;
                if cache.as_ref().is_none_or(|(l, _)| *l != line) {
                    let Some((_, slice)) = line_slice(&buf, &idx, line) else { return false };
                    cache = Some((line, slice));
                }
                match &cache.as_ref().unwrap().1 { None => col <= line_byte_len(&idx, line), Some(t) => t.is_char_boundary(col) }
            };
            for e in edits {
                if !ok_at(e.range.start) || !ok_at(e.range.end) { return Err(EditError::InvalidRange(e.clone())); }
            }
            Ok(())
        }
    }

    pub fn reload(self: &Rc<Self>) -> impl Future<Output = Result<(), String>> + use<> {
        let doc = self.clone();
        async move {
            compact! {
                let name = doc.display_name();
                let (bytes, etag) = crate::workspace::load_file(doc.path()).await.map_err(|e| format!("cannot read {name}: {}", e.message()))?;
                let dec = saver::decode(&bytes, doc.charset().as_deref()).map_err(|e| format!("cannot read {name}: {e}"))?;
                let hash = lemma_core::fnv1a64(&[&bytes[..]]);
                if doc.is_own_write(hash) || doc.saver.disk_hash() == Some(hash) { doc.redo_to(&dec.text); }
                let edits = doc.with_text(|t| lemma_review::minimal_edits(t, &dec.text));
                doc.apply_edits(&edits, Origin::User).map_err(|e| format!("cannot reload {name}: {e}"))?;
                doc.saver.set_loaded(dec.charset, DiskState::of(&bytes, etag));
                doc.mark_saved(doc.version());
                Ok(())
            }
        }
    }

    fn redo_to(&self, text: &str) -> bool {
        compact! {
            let Some(buf) = self.buffer() else { return false };
            let mut steps = 0;
            while !self.with_text(|t| t == text) && buf.can_redo() && steps < 1000 { buf.redo(); steps += 1; }
            if self.with_text(|t| t == text) { return true; }
            for _ in 0..steps { buf.undo(); }
            false
        }
    }

    compact! {
        pub fn set_scan_config(self: &Rc<Self>, config: Arc<ScanConfig>) { if **self.scan_config.borrow() != *config { self.scan_config.replace(config); if self.is_open() { self.start_line_states_with(None); } } }
        pub fn line_text(&self, line: u32) -> Option<String> { let idx = self.line_index.borrow(); (line < idx.line_count()).then(|| match &*self.kind.borrow() { DocKind::Closed { shadow } => shadow[idx.line_range(line)].to_owned(), DocKind::Open { buffer } => BufferLines::new(buffer, &idx).line(line).into_owned() }) }
    }

    fn start_line_states_with(self: &Rc<Self>, known: Option<&str>) {
        compact! {
            let scan_id = self.meta.scan_gen.get() + 1;
            self.meta.scan_gen.set(scan_id);
            self.meta.pending_scan.replace(None);
            let Some(buf) = self.buffer() else { self.line_states.replace(None); return; };
            let (cfg, lines) = (self.scan_config(), self.line_index.borrow().line_count());
            if lines < ASYNC_SCAN_LINES {
                let owned;
                let text = match known { Some(t) => t, None => { owned = buffer_text(&buf); owned.as_str() } };
                self.line_states.replace(Some(self.scan_str(cfg, text)));
                self.notify_retag(0..lines);
                return;
            }
            self.line_states.replace(None);
            self.meta.pending_scan.replace(Some((scan_id, None)));
            let (text, weak) = (known.map_or_else(|| self.text(), str::to_owned), Rc::downgrade(self));
            glib::spawn_future_local(async move {
                let built = gio::spawn_blocking(move || {
                    let idx = LineIndex::new(&text);
                    let mut st = LineStates::new(cfg);
                    st.rebuild(&StrLines { text: &text, index: &idx });
                    st
                }).await;
                if let Some(doc) = weak.upgrade() { doc.finish_line_states(scan_id, built.ok()); }
            });
        }
    }

    fn finish_line_states(self: &Rc<Self>, scan_id: u64, built: Option<LineStates>) {
        compact! {
            let delta = match *self.meta.pending_scan.borrow() { Some((g, d)) if g == scan_id => d, _ => return };
            self.meta.pending_scan.replace(None);
            let Some(buf) = self.buffer() else { return };
            let Some(mut states) = built else {
                tracing::warn!("scanning {} on the jobs thread failed", self.path.display());
                self.line_states.replace(Some(self.scan_str(self.scan_config(), &buffer_text(&buf))));
                self.notify_retag(0..self.line_index.borrow().line_count());
                return;
            };
            if let Some((f, r, a)) = delta { states.apply_edit(&BufferLines::new(&buf, &self.line_index.borrow()), f, r, a); }
            self.line_states.replace(Some(states));
            self.notify_retag(0..self.line_index.borrow().line_count());
        }
    }

    pub fn open_in_buffer(self: &Rc<Self>, buffer: &sourceview5::Buffer) {
        compact! {
            let dirty = self.is_dirty();
            {
                let kind = self.kind.borrow();
                let DocKind::Closed { shadow } = &*kind else { return };
                if shadow.contains('\0') { return; }
                buffer.begin_irreversible_action();
                buffer.set_text(shadow);
                buffer.end_irreversible_action();
            }
            let DocKind::Closed { shadow } = self.kind.replace(DocKind::Open { buffer: buffer.clone() }) else { unreachable!() };
            buffer.set_modified(dirty);
            buffer.place_cursor(&buffer.start_iter());
            self.connect_buffer(buffer);
            self.start_line_states_with(Some(&shadow));
            if let Some(r) = self.review.borrow_mut().as_mut() { r.set_in_buffer(true); }
        }
    }

    pub fn close_buffer(&self) {
        compact! {
            let Some(buf) = self.buffer() else { return };
            self.meta.handlers.borrow_mut().clear();
            self.meta.user_action_open.set(false);
            let saved_act = self.meta.saved_in_action.take() == Some(self.version());
            self.meta.scan_gen.set(self.meta.scan_gen.get() + 1);
            self.meta.pending_scan.replace(None);
            self.line_states.replace(None);
            let shadow = buffer_text(&buf).into();
            self.saved_version.set((!buf.is_modified() || saved_act).then_some(self.version()));
            self.kind.replace(DocKind::Closed { shadow });
            if let Some(r) = self.review.borrow_mut().as_mut() { r.set_in_buffer(false); }
        }
    }

    pub(crate) fn mark_saved(&self, version: u64) {
        compact! {
            let buf = match &*self.kind.borrow() { DocKind::Open { buffer } => buffer.clone(), DocKind::Closed { .. } => return self.saved_version.set(Some(version)) };
            if self.meta.user_action_open.get() { self.meta.saved_in_action.set(Some(version)); } else if self.version() == version { buf.set_modified(false); }
        }
    }

    fn connect_buffer(self: &Rc<Self>, buf: &sourceview5::Buffer) {
        compact! {
            let mut g = self.meta.handlers.borrow_mut();
            macro_rules! on { ($id:expr) => { g.push(buf, $id); }; }
            on!(buf.connect_insert_text(crate::weak_cb!(self, |d, _b, it, t| d.before_change(TextEdit::insert(d.byte_offset(it), t)))));
            on!(buf.connect_delete_range(crate::weak_cb!(self, |d, _b, s, e| { let (a, b) = (d.byte_offset(s), d.byte_offset(e)); d.before_change(TextEdit::delete(a.min(b)..a.max(b))); })));
            on!(buf.connect_insert_paintable(crate::weak_cb!(self, |d, _b, it, _p| d.before_change(TextEdit::insert(d.byte_offset(it), "\u{FFFC}")))));
            on!(buf.connect_insert_child_anchor(crate::weak_cb!(self, |d, _b, it, _a| d.before_change(TextEdit::insert(d.byte_offset(it), "\u{FFFC}")))));
            on!(buf.connect_begin_user_action(crate::weak_cb!(self, |d, _b| d.meta.user_action_open.set(true))));
            on!(buf.connect_end_user_action(crate::weak_cb!(self, |d, _b| {
                d.meta.user_action_open.set(false);
                if let Some(v) = d.meta.saved_in_action.take() { glib::idle_add_local_once(crate::weak_cb!(&d, |d| d.mark_saved(v))); }
            })));
            for sig in ["insert-text", "delete-range", "insert-paintable", "insert-child-anchor"] {
                let w = Rc::downgrade(self);
                on!(buf.connect_local(sig, true, move |_| {
                    if let Some(d) = w.upgrade() && let Some((e, delta)) = d.meta.pending.take() { d.report_after(&e, delta); }
                    None
                }));
            }
            for sig in ["undo", "redo"] {
                let (w1, w2, redo) = (Rc::downgrade(self), Rc::downgrade(self), sig == "redo");
                on!(buf.connect_local(sig, false, move |_| {
                    if let Some(d) = w1.upgrade() {
                        d.meta.origin_before_history.set(Some(d.origin.replace(Origin::History)));
                        if let Ok(mut r) = d.review.try_borrow_mut() && let Some(r) = r.as_mut() { r.begin_history_step(redo); }
                    }
                    None
                }));
                on!(buf.connect_local(sig, true, move |_| {
                    if let Some(d) = w2.upgrade() && let Some(p) = d.meta.origin_before_history.take() { d.origin.set(p); }
                    None
                }));
            }
        }
    }

    fn before_change(&self, edit: TextEdit) {
        compact! {
            if edit.range.is_empty() && edit.text.is_empty() { return; }
            if let Some(ch) = self.meta.closing_changes.borrow_mut().as_mut() { ch.push(edit.clone()); }
            self.report_before(&edit);
            let mut idx = self.line_index.borrow_mut();
            let delta = idx.line_delta(&edit);
            idx.apply(&edit);
            drop(idx);
            debug_assert!(self.meta.pending.borrow().is_none(), "nested buffer change");
            self.meta.pending.replace(Some((edit, delta)));
        }
    }

    fn report_before(&self, edit: &TextEdit) {
        compact! {
            let origin = self.origin.get();
            if self.review.borrow().is_some() {
                let mut r = self.meta.review_edits.borrow_mut();
                if let Some(runs) = r.as_mut() {
                    match runs.last_mut() { Some((o, es)) if *o == origin => es.push(edit.clone()), _ => runs.push((origin, vec![edit.clone()])) }
                } else {
                    drop(r);
                    crate::review_ui::before_edit(self, edit, origin);
                }
            }
            for f in self.obs.edit.snapshot() { f(self, edit, origin); }
        }
    }

    fn report_after(&self, edit: &TextEdit, delta: Delta) {
        compact! {
            self.meta.version.set(self.version() + 1);
            let origin = self.origin.get();
            if self.review.borrow().is_some() { crate::review_ui::after_edit(self, origin); }
            let retag = if let Some(p) = self.meta.pending_scan.borrow_mut().as_mut() {
                p.1 = Some(compose_line_deltas(p.1, delta));
                None
            } else if let Some(buf) = self.buffer() {
                self.line_states.borrow_mut().as_mut().map(|st| st.apply_edit(&BufferLines::new(&buf, &self.line_index.borrow()), delta.0, delta.1, delta.2))
            } else {
                None
            };
            if let Some(lines) = retag { self.notify_retag(lines); }
            for f in self.obs.lines.snapshot() { f(delta.0, delta.1, delta.2); }
            for f in self.obs.changed.snapshot() { f(self, edit, origin); }
        }
    }
}

impl fmt::Debug for Document {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Document")
            .field("path", &self.path)
            .field("open", &self.is_open())
            .field("version", &self.version())
            .finish_non_exhaustive()
    }
}

compact! {
    struct Guard<F: FnOnce()>(Option<F>);
    impl<F: FnOnce()> Guard<F> { fn new(f: F) -> Self { Self(Some(f)) } }
    impl<F: FnOnce()> Drop for Guard<F> { fn drop(&mut self) { if let Some(f) = self.0.take() { f(); } } }
}

struct BufferLines<'a> {
    buffer: &'a sourceview5::Buffer,
    index: &'a LineIndex,
    matches: bool,
    text: OnceCell<glib::GString>,
}

impl<'a> BufferLines<'a> {
    fn new(buffer: &'a sourceview5::Buffer, index: &'a LineIndex) -> Self {
        Self {
            buffer,
            index,
            matches: gtk_lines_match(buffer, index),
            text: OnceCell::new(),
        }
    }
}

impl Lines for BufferLines<'_> {
    fn line_count(&self) -> u32 {
        self.index.line_count()
    }

    fn line(&self, i: u32) -> Cow<'_, str> {
        compact! {
            if !self.matches {
                let text = self.text.get_or_init(|| buffer_text(self.buffer));
                return Cow::Borrowed(&text[self.index.line_range(i)]);
            }
            let Some(start) = i32::try_from(i).ok().and_then(|l| self.buffer.iter_at_line(l)) else { return Cow::Borrowed("") };
            let mut end = start;
            if !end.forward_line() { end = self.buffer.end_iter(); }
            let mut line = self.buffer.slice(&start, &end, true).to_string();
            if line.ends_with('\n') { line.pop(); }
            Cow::Owned(line)
        }
    }
}

compact! {
    fn line_byte_len(index: &LineIndex, line: u32) -> usize { (if line + 1 < index.line_count() { index.line_start(line + 1) } else { index.text_len() }) - index.line_start(line) }
    fn gtk_lines_match(buffer: &impl IsA<gtk::TextBuffer>, index: &LineIndex) -> bool { u32::try_from(buffer.line_count()).is_ok_and(|n| n == index.line_count()) }
    pub fn buffer_text(buffer: &impl IsA<gtk::TextBuffer>) -> glib::GString { let (s, e) = buffer.bounds(); buffer.slice(&s, &e, true) }
    pub fn is_latex_ext(path: &Path) -> bool { path.extension().and_then(|e| e.to_str()).is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "tex" | "sty" | "cls" | "ltx" | "dtx" | "ins" | "bbl")) }
}

/// Returns `(line_start_iter, None)` for pure ASCII lines, or `(line_start_iter, Some(slice))` otherwise.
fn line_slice(
    buf: &sourceview5::Buffer,
    idx: &LineIndex,
    line: u32,
) -> Option<(gtk::TextIter, Option<glib::GString>)> {
    compact! {
        let start = buf.iter_at_line(i32::try_from(line).ok()?)?;
        let b = start.bytes_in_line();
        if b == start.chars_in_line() && usize::try_from(b).ok() == Some(line_byte_len(idx, line)) { return Some((start, None)); }
        let mut end = start;
        if !end.forward_line() { end = buf.end_iter(); }
        Some((start, Some(buf.slice(&start, &end, true))))
    }
}

fn move_past(edits: &[TextEdit], changes: &[TextEdit]) -> Result<Vec<TextEdit>, TextEdit> {
    let mut moved = edits.to_vec();
    for ch in changes {
        let (c, len) = (&ch.range, ch.text.len());
        for (i, e) in moved.iter_mut().enumerate() {
            if c.end <= e.range.start {
                e.range = e.range.start - c.len() + len..e.range.end - c.len() + len;
            } else if c.start < e.range.end {
                return Err(edits[i].clone());
            }
        }
    }
    Ok(moved)
}

compact! {
    fn compose_line_deltas(earlier: Option<Delta>, later: Delta) -> Delta { let Some((s, r, a)) = earlier else { return later }; let (f2, r2, a2) = later; let (oe, me) = (s + r, s + a); let (first, end) = (s.min(f2), me.max(f2 + r2)); (first, end - me + oe - first, end - r2 + a2 - first) }
    pub fn new_buffer(path: &Path) -> sourceview5::Buffer {
        let b = sourceview5::Buffer::new(None);
        b.set_implicit_trailing_newline(false); b.set_highlight_matching_brackets(true); b.set_highlight_syntax(true); b.set_enable_undo(true);
        // Skip LanguageManager::default() for LaTeX files (saves 10-30 ms XML scan).
        if !is_latex_ext(path) { b.set_language(language_for(path).filter(|l| l.id() != "latex").as_ref()); }
        b
    }
    pub fn language_for(path: &Path) -> Option<sourceview5::Language> {
        let mgr = sourceview5::LanguageManager::default();
        if is_latex_ext(path) { return mgr.language("latex"); }
        if path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("bib")) { return mgr.language("bibtex"); }
        mgr.guess_language(path.file_name().and_then(|n| n.to_str()), None)
    }
}

#[cfg(test)]
mod tests {
    use super::{compose_line_deltas, move_past};
    use lemma_core::TextEdit;

    fn rng(seed: &mut u64, n: u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed % n
    }

    #[test]
    fn edits_move_past_and_compose_deltas() {
        compact! {
            let mut seed = 0x2545_f491_4f6c_dd1d_u64;
            let mut next = |n: usize| rng(&mut seed, n as u64) as usize;
            for _ in 0..5000 {
                let len = 1 + next(24);
                let (mut ids, mut fresh, mut chs) = ((0..len).collect::<Vec<_>>(), len, Vec::new());
                for _ in 0..1 + next(3) {
                    let a = next(ids.len() + 1);
                    let b = a + next(ids.len() - a + 1);
                    let n = next(4);
                    if a == b && n == 0 { continue; }
                    ids.splice(a..b, fresh..fresh + n);
                    fresh += n;
                    chs.push(TextEdit { range: a..b, text: "c".repeat(n) });
                }
                let (mut edits, mut at) = (Vec::new(), len);
                for _ in 0..1 + next(4) {
                    let end = at - next(at + 1);
                    let start = end - next((end + 1).min(4));
                    edits.push(TextEdit { range: start..end, text: "e".into() });
                    at = start;
                }
                let want: Vec<_> = edits.iter().map(|edit| {
                    let (s, t) = (edit.range.start, edit.range.end);
                    let got = move_past(std::slice::from_ref(edit), &chs);
                    if s < t {
                        let seq: Vec<_> = (s..t).collect();
                        let kept = ids.iter().position(|&id| id == s).filter(|&p| ids.get(p..p + t - s) == Some(&seq[..]));
                        match kept {
                            Some(p) => assert_eq!(got.as_ref().map(|m| m[0].range.clone()), Ok(p..p + t - s)),
                            None => assert_eq!(got, Err(edit.clone())),
                        }
                    } else if let Ok(m) = &got {
                        let q = m[0].range.start;
                        assert!(ids[..q].iter().all(|&i| i >= len || i < s) && ids[q..].iter().all(|&i| i >= len || i >= s));
                    }
                    got
                }).collect();
                let refused: Vec<_> = want.iter().filter_map(|w| w.as_ref().err()).collect();
                match move_past(&edits, &chs) {
                    Err(e) => assert!(refused.contains(&&e)),
                    Ok(_) if !refused.is_empty() => panic!("expected refusal"),
                    Ok(m) => {
                        assert_eq!(m, want.into_iter().map(|w| w.unwrap().remove(0)).collect::<Vec<_>>());
                        assert!(m.windows(2).all(|w| w[1].range.end <= w[0].range.start));
                        assert!(m.first().is_none_or(|e| e.range.end <= ids.len()));
                    }
                }
            }
            let (mut s2, mut id) = (0x9e37_79b9_7f4a_7c15_u64, 1000u32);
            for _ in 0..2000 {
                let orig: Vec<u32> = (0..1 + rng(&mut s2, 20) as u32).collect();
                let (mut lines, mut comp) = (orig.clone(), None);
                for _ in 0..1 + rng(&mut s2, 6) {
                    let f = rng(&mut s2, lines.len() as u64) as u32;
                    let r = rng(&mut s2, (lines.len() as u32 - f + 1) as u64) as u32;
                    let mut a = rng(&mut s2, 4) as u32;
                    if lines.len() as u32 - r + a == 0 { a = 1; }
                    let new: Vec<_> = (0..a).map(|_| { id += 1; id }).collect();
                    lines.splice(f as usize..(f + r) as usize, new);
                    comp = Some(compose_line_deltas(comp, (f, r, a)));
                }
                let (f, r, a) = comp.unwrap();
                let (f, r, a) = (f as usize, r as usize, a as usize);
                assert_eq!(orig.len() - r + a, lines.len());
                assert_eq!(orig[..f], lines[..f]);
                assert_eq!(orig[f + r..], lines[f + a..]);
            }
        }
    }
}
