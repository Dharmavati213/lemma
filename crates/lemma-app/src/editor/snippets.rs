//! GtkSourceView snippet builder (chunk-by-chunk, never parsed) and per-view snippet driver.
use super::{ends_with_unescaped_backslash, indent_of};
use crate::document::{DocRef, Document, ObserverId};
use crate::editor::TexView;
use crate::ui::SignalGroup;
use crate::weak_cb;
use gtk::{gdk, glib, prelude::*};
use lemma_snippets::{Chunk, Cond, SnippetMatch, SnippetSet, with_indent};
use lemma_syntax::Context;
use sourceview5::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::fmt;
use std::rc::{Rc, Weak};

// Semicolon-separated because `\right\|` and `\right|` contain `|`.
const MATH_CLOSERS: &str = r"\right\rangle;\right\};\right\|;\right);\right];\right|;\rangle;\rfloor;\rceil;\rVert;\rvert;\);\]";
const CMD_MODS: gdk::ModifierType = gdk::ModifierType::CONTROL_MASK
    .union(gdk::ModifierType::ALT_MASK)
    .union(gdk::ModifierType::SUPER_MASK)
    .union(gdk::ModifierType::HYPER_MASK)
    .union(gdk::ModifierType::META_MASK);

pub fn build_gsv_snippet(chunks: &[Chunk]) -> sourceview5::Snippet {
    let snip = sourceview5::Snippet::new(None, None);
    for c in chunks {
        let out = sourceview5::SnippetChunk::new();
        let mut focus = -1;
        match c {
            Chunk::Text(t) => {
                out.set_text(t);
                out.set_text_set(true);
            }
            Chunk::Stop { n, default } => {
                focus = i32::from(*n);
                if !default.is_empty() {
                    out.set_text(default);
                    out.set_text_set(true);
                }
            }
            Chunk::Mirror(n) => out.set_spec(&format!("${n}")),
        }
        out.set_focus_position(focus);
        snip.add_chunk(&out);
    }
    snip
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExpandError {
    NotEditable,
    TriggerNotBeforeCursor(String),
}
impl fmt::Display for ExpandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotEditable => f.write_str("the view is not editable"),
            Self::TriggerNotBeforeCursor(t) => {
                write!(f, "the text before the cursor does not end with {t:?}")
            }
        }
    }
}
impl std::error::Error for ExpandError {}

pub fn chunks_for<'a>(m: &SnippetMatch<'a>, defined: impl FnOnce(&str) -> bool) -> &'a [Chunk] {
    match (m.def.required_macro(), m.alt_chunks) {
        (Some(n), Some(alt)) if !defined(n) => alt,
        _ => m.chunks,
    }
}
pub fn expand(
    view: &impl IsA<sourceview5::View>,
    m: &SnippetMatch<'_>,
    defined: impl FnOnce(&str) -> bool,
) -> Result<sourceview5::Snippet, ExpandError> {
    let t = m
        .def
        .trigger
        .get(..m.trigger_len)
        .ok_or_else(|| ExpandError::TriggerNotBeforeCursor(m.def.trigger.clone()))?;
    expand_chunks(view, chunks_for(m, defined), t)
}
pub fn expand_chunks(
    view: &impl IsA<sourceview5::View>,
    chunks: &[Chunk],
    typed: &str,
) -> Result<sourceview5::Snippet, ExpandError> {
    let v = view.as_ref();
    let prep = prepare_chunks(v, chunks, typed)?;
    let end = v.buffer().iter_at_mark(&v.buffer().get_insert());
    let mut start = end;
    start.backward_chars(char_count(typed));
    Ok(push_replacing(v, &prep, start, end).0)
}
fn prepare_chunks(
    view: &sourceview5::View,
    chunks: &[Chunk],
    typed: &str,
) -> Result<Vec<Chunk>, ExpandError> {
    if !view.is_editable() {
        return Err(ExpandError::NotEditable);
    }
    let buf = view.buffer();
    let cur = buf.iter_at_mark(&buf.get_insert());
    let mut ls = cur;
    ls.set_line_offset(0);
    let pre = buf.slice(&ls, &cur, true);
    let pre = pre
        .strip_suffix(typed)
        .ok_or_else(|| ExpandError::TriggerNotBeforeCursor(typed.into()))?;
    let mut out = with_indent(chunks, indent_of(pre));
    let nl = line_break_at(&buf, &cur);
    if nl != "\n" {
        for c in &mut out {
            if let Chunk::Text(t) | Chunk::Stop { default: t, .. } = c
                && t.contains('\n')
            {
                *t = t.replace('\n', nl);
            }
        }
    }
    Ok(out)
}
fn push_replacing(
    view: &sourceview5::View,
    chunks: &[Chunk],
    mut start: gtk::TextIter,
    mut end: gtk::TextIter,
) -> (sourceview5::Snippet, gtk::TextMark, gtk::TextMark) {
    let (buf, snip) = (view.buffer(), build_gsv_snippet(chunks));
    guard_history(view);
    buf.begin_user_action();
    if start != end {
        buf.delete(&mut start, &mut end);
    }
    let (m0, m1) = (
        buf.create_mark(None, &start, true),
        buf.create_mark(None, &start, false),
    );
    view.push_snippet(&snip, Some(&mut start));
    buf.end_user_action();
    view.scroll_mark_onscreen(&buf.get_insert());
    (snip, m0, m1)
}
pub(crate) fn line_break_at(buf: &gtk::TextBuffer, at: &gtk::TextIter) -> &'static str {
    let brk = |mut end: gtk::TextIter| {
        if !end.ends_line() {
            end.forward_to_line_end();
        }
        let mut next = end;
        if !next.forward_line() && next == end {
            return None;
        }
        Some(match buf.slice(&end, &next, true).as_str() {
            "\r\n" => "\r\n",
            "\r" => "\r",
            _ => "\n",
        })
    };
    brk(*at).or_else(|| brk(buf.start_iter())).unwrap_or("\n")
}
pub fn end_snippet_sessions(view: &impl IsA<sourceview5::View>) {
    let v = view.as_ref();
    let on = v.enables_snippets();
    v.set_enable_snippets(!on);
    v.set_enable_snippets(on);
}
fn guard_history(view: &sourceview5::View) {
    thread_local! {
        static GUARDED: RefCell<Vec<(glib::WeakRef<sourceview5::View>, glib::WeakRef<gtk::TextBuffer>)>> =
            const { RefCell::new(Vec::new()) };
    }
    let buf = view.buffer();
    let fresh = GUARDED.with_borrow_mut(|g| {
        g.retain(|(v, b)| v.upgrade().is_some() && b.upgrade().is_some());
        let has = g
            .iter()
            .any(|(v, b)| v.upgrade().as_ref() == Some(view) && b.upgrade().as_ref() == Some(&buf));
        if !has {
            g.push((view.downgrade(), buf.downgrade()));
        }
        !has
    });
    if !fresh {
        return;
    }
    let (w1, w2) = (view.downgrade(), view.downgrade());
    buf.connect_undo(move |_| {
        if let Some(v) = w1.upgrade() {
            end_snippet_sessions(&v);
        }
    });
    buf.connect_redo(move |_| {
        if let Some(v) = w2.upgrade() {
            end_snippet_sessions(&v);
        }
    });
}
fn char_count(s: &str) -> i32 {
    i32::try_from(s.chars().count()).unwrap_or(i32::MAX)
}

pub fn typed_char(keyval: gdk::Key, state: gdk::ModifierType) -> Option<char> {
    use glib::translate::IntoGlib;
    let dead = (0xfe50..=0xfe93).contains(&keyval.into_glib()) || keyval == gdk::Key::Multi_key;
    (!state.intersects(CMD_MODS) && !dead)
        .then(|| keyval.to_unicode().filter(|c| !c.is_control()))
        .flatten()
}
pub fn exact_manual_match<'a>(
    set: &'a SnippetSet,
    line_before: &str,
    ctx: &Context,
) -> Option<SnippetMatch<'a>> {
    set.exact_manual_match(line_before, ctx)
}
pub(crate) fn in_suppressed_math_arg(s: &str) -> bool {
    let (b, mut st, mut i) = (s.as_bytes(), Vec::new(), 0);
    while i < b.len() {
        match b[i] {
            b'\\' => {
                let w = b[i + 1..]
                    .iter()
                    .take_while(|c| c.is_ascii_alphabetic())
                    .count();
                if w == 0 {
                    i += 1 + s[i + 1..].chars().next().map_or(0, char::len_utf8);
                    continue;
                }
                let cmd = &s[i + 1..i + 1 + w];
                let mut j = i + 1 + w + usize::from(b.get(i + 1 + w) == Some(&b'*'));
                while matches!(b.get(j), Some(b' ' | b'\t')) {
                    j += 1;
                }
                let ok = (matches!(cmd, "operatorname" | "mathrm" | "mathsf" | "mathtt")
                    && b.get(j) == Some(&b'{'))
                    || (matches!(cmd, "arrow" | "ar") && b.get(j) == Some(&b'['));
                if ok {
                    st.push((b[j], true));
                    i = j + 1;
                } else {
                    i += 1 + w;
                }
            }
            b'{' | b'[' => {
                st.push((b[i], false));
                i += 1;
            }
            b'}' => {
                while st.pop().is_some_and(|(o, _)| o != b'{') {}
                i += 1;
            }
            b']' => {
                if st.last().is_some_and(|&(o, _)| o == b'[') {
                    st.pop();
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    st.iter().any(|&(_, sup)| sup)
}
pub(crate) fn suppress_autosnippet(m: &SnippetMatch<'_>, line_before: &str, ctx: &Context) -> bool {
    (m.def.context == Cond::Math && in_suppressed_math_arg(line_before))
        || (matches!(ctx, Context::TextInMath)
            && m.def.context == Cond::Text
            && (m.def.trigger == "dm" || m.def.body.contains('\n')))
}
pub fn step_out_chars(after: &str) -> Option<i32> {
    step_out_chars_for(after, true, true)
}
pub fn step_out_chars_in(after: &str, in_inline: bool) -> Option<i32> {
    step_out_chars_for(after, in_inline, in_inline)
}
pub fn step_out_chars_for(after: &str, in_math: bool, in_inline: bool) -> Option<i32> {
    let mut esc = false;
    for (i, c) in after.char_indices() {
        if esc {
            esc = false;
            continue;
        }
        match c {
            '\\' => {
                if in_math
                    && let Some(d) = MATH_CLOSERS.split(';').find(|&d| {
                        after[i..].strip_prefix(d).is_some_and(|r| {
                            !d.as_bytes().last().is_some_and(u8::is_ascii_alphabetic)
                                || !r.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                        })
                    })
                {
                    return i32::try_from(after[..i + d.len()].chars().count()).ok();
                }
                esc = true;
            }
            '}' | ')' | ']' => return i32::try_from(after[..=i].chars().count()).ok(),
            '$' if in_inline => return i32::try_from(after[..=i].chars().count()).ok(),
            '$' => return None,
            _ => {}
        }
    }
    None
}
fn line_split(doc: &Document, off: usize, need_after: bool) -> Option<(u32, String, String)> {
    let (line, col) = doc.line_index().position(off);
    let mut txt = doc.line_text(line)?;
    if txt.ends_with('\r') {
        txt.pop();
    }
    let col = (col as usize).min(txt.len());
    if !txt.is_char_boundary(col) {
        return None;
    }
    let after = if need_after {
        txt.split_off(col)
    } else {
        txt.truncate(col);
        String::new()
    };
    Some((line, txt, after))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabAction {
    Expanded,
    SnippetStop,
    SteppedOut,
    PassThrough,
}
impl TabAction {
    pub fn consumes_key(self) -> bool {
        matches!(self, Self::Expanded | Self::SteppedOut)
    }
}

pub struct Driver {
    view: glib::WeakRef<TexView>,
    buffer: sourceview5::Buffer,
    doc: Weak<Document>,
    in_action: Cell<bool>,
    preedit: Cell<bool>,
    pushed: RefCell<Vec<Pushed>>,
    signals: RefCell<SignalGroup>,
    doc_observer: Cell<Option<ObserverId>>,
}
impl Driver {
    pub fn new(view: &TexView, doc: &DocRef) -> Rc<Self> {
        thread_local! { static DONE: Cell<bool> = const { Cell::new(false) }; }
        if !DONE.replace(true) {
            sourceview5::SnippetManager::default().set_search_path(&[] as &[&str]);
        }
        let buf = view
            .buffer()
            .downcast::<sourceview5::Buffer>()
            .expect("TexView buffer");
        view.set_enable_snippets(true);
        let d = Rc::new(Self {
            view: view.downgrade(),
            buffer: buf.clone(),
            doc: Rc::downgrade(doc),
            in_action: Cell::new(false),
            preedit: Cell::new(false),
            pushed: RefCell::default(),
            signals: RefCell::default(),
            doc_observer: Cell::new(None),
        });
        {
            let mut s = d.signals.borrow_mut();
            s.push(
                &buf,
                buf.connect_begin_user_action(weak_cb!(&d, |d, _b| d.in_action.set(true))),
            );
            s.push(
                &buf,
                buf.connect_end_user_action(weak_cb!(&d, |d, _b| d.in_action.set(false))),
            );
            s.push(
                view,
                view.connect_preedit_changed(weak_cb!(&d, |d, _v, t| d.preedit.set(!t.is_empty()))),
            );
        }
        let obs = doc.connect_before_apply(weak_cb!(&d, |d, _x, _e, _o| d.end_sessions()));
        d.doc_observer.set(Some(obs));
        d
    }
    pub fn shutdown(&self) {
        self.signals.borrow_mut().clear();
        if let (Some(doc), Some(id)) = (self.doc.upgrade(), self.doc_observer.take()) {
            doc.disconnect(id);
        }
        self.end_sessions();
    }
    pub fn is_active(&self) -> bool {
        self.pushed.borrow().iter().any(Pushed::is_active)
    }
    pub fn end_sessions(&self) {
        if self.is_active()
            && let Some(v) = self.view.upgrade()
        {
            end_snippet_sessions(&v);
        }
        self.pushed.borrow_mut().clear();
    }
    pub fn autosnippet<'a>(&self, set: &'a SnippetSet, c: char) -> Option<SnippetMatch<'a>> {
        // O(1) bucket check before any GTK/buffer/lexer work.
        if !set.has_auto_ending_with(c) || self.preedit.get() || self.buffer.has_selection() {
            return None;
        }
        let (view, doc) = (self.view.upgrade()?, self.doc.upgrade()?);
        if !view.is_editable() || view.overwrites() {
            return None;
        }
        let cur = self.buffer.iter_at_mark(&self.buffer.get_insert());
        let (line, mut before, _) = line_split(&doc, doc.byte_offset(&cur), false)?;
        before.push(c);
        // Suffix check BEFORE lexing the line with `states.context_at(...)`.
        let lb = before.as_bytes()[before.len() - 1];
        let fits = |s: &lemma_snippets::Compiled| {
            s.def.auto
                && s.def.trigger.as_bytes().last() == Some(&lb)
                && before.ends_with(&s.def.trigger)
        };
        if !set.iter().any(fits) {
            return None;
        }
        let len = u32::try_from(before.len()).ok()?;
        let ctx = doc
            .line_states
            .borrow()
            .as_ref()?
            .context_at(line, &before, len);
        let m = set.auto_match(&before, &ctx)?;
        (!suppress_autosnippet(&m, &before, &ctx)).then_some(m)
    }
    pub fn type_and_expand(
        &self,
        c: char,
        m: &SnippetMatch<'_>,
        defined: impl FnOnce(&str) -> bool,
    ) -> bool {
        self.type_char(c) && self.expand_match(m, defined)
    }
    pub fn type_and_replace(&self, c: char, typed: &str, with: &str) -> bool {
        if !self.type_char(c) {
            return false;
        }
        let cs = [
            Chunk::Text(with.into()),
            Chunk::Stop {
                n: 0,
                default: String::new(),
            },
        ];
        if let Err(e) = self.expand_chunks(&cs, typed) {
            tracing::debug!("replacement not made: {e}");
        }
        true
    }
    fn type_char(&self, c: char) -> bool {
        let Some(v) = self.view.upgrade() else {
            return false;
        };
        let open = self.in_action.get();
        if !open {
            self.buffer.begin_user_action();
        }
        self.buffer
            .insert_interactive_at_cursor(c.encode_utf8(&mut [0u8; 4]), v.is_editable());
        if !open {
            self.buffer.end_user_action();
        }
        true
    }
    fn expand_match(&self, m: &SnippetMatch<'_>, defined: impl FnOnce(&str) -> bool) -> bool {
        let Some(t) = m.def.trigger.get(..m.trigger_len) else {
            return false;
        };
        self.expand_chunks(chunks_for(m, defined), t)
            .inspect_err(|e| tracing::debug!("snippet not expanded: {e}"))
            .is_ok()
    }
    pub fn tab(
        &self,
        back: bool,
        set: &SnippetSet,
        defined: impl FnOnce(&str) -> bool,
    ) -> TabAction {
        let (Some(view), Some(doc)) = (self.view.upgrade(), self.doc.upgrade()) else {
            return TabAction::PassThrough;
        };
        let b = &self.buffer;
        let ok = !back && !b.has_selection() && !self.preedit.get();
        let cur = b.iter_at_mark(&b.get_insert());
        let split = line_split(&doc, doc.byte_offset(&cur), true);
        let ctx = split.as_ref().map(|(l, bef, _)| {
            doc.line_states
                .borrow()
                .as_ref()
                .map_or(Context::Text, |s| s.context_at(*l, bef, bef.len() as u32))
        });
        if ok
            && view.is_editable()
            && let (Some((_, bef, _)), Some(c)) = (&split, &ctx)
            && let Some(m) = exact_manual_match(set, bef, c)
            && self.expand_match(&m, defined)
        {
            return TabAction::Expanded;
        }
        if self.is_active() {
            return TabAction::SnippetStop;
        }
        let in_m = ctx.as_ref().is_some_and(Context::is_math);
        let in_im = matches!(ctx, Some(Context::Math { display: false, .. }));
        if ok
            && let Some((_, bef, aft)) = &split
            && !bef.trim().is_empty()
            && let Some(n) = match aft.chars().next() {
                Some(ch) if ends_with_unescaped_backslash(bef) => {
                    step_out_chars_for(&aft[ch.len_utf8()..], in_m, in_im).map(|n| n + 1)
                }
                _ => step_out_chars_for(aft, in_m, in_im),
            }
        {
            let mut t = cur;
            t.forward_chars(n);
            b.place_cursor(&t);
            view.scroll_mark_onscreen(&b.get_insert());
            return TabAction::SteppedOut;
        }
        TabAction::PassThrough
    }
    pub fn expand_chunks(&self, chunks: &[Chunk], typed: &str) -> Result<(), ExpandError> {
        let view = self.view.upgrade().ok_or(ExpandError::NotEditable)?;
        let mut prep = prepare_chunks(view.upcast_ref(), chunks, typed)?;
        let tc = char_count(typed);
        self.as_undo_step(|| {
            let cur = self.buffer.iter_at_mark(&self.buffer.get_insert());
            let has_stops = prep
                .iter()
                .any(|c| matches!(c, Chunk::Stop { n: 1.., .. } | Chunk::Mirror(_)));
            if !has_stops {
                let at_start = self
                    .with_active(|o| focused_chunk(&self.buffer, o, cur.offset(), tc))
                    .is_some_and(|f| f.3 == cur.offset() - tc);
                if !at_start {
                    insert_plain(&view, &prep, tc, &cur);
                    return;
                }
                for c in &mut prep {
                    if let Chunk::Stop { n: n @ 0, .. } = c {
                        *n = 1;
                    }
                }
            }
            let flat = self.with_active(|o| flattened(&self.buffer, o, &prep, cur.offset(), tc));
            self.end_sessions();
            let mut start = cur;
            start.backward_chars(tc);
            let (cs, end) = flat.map_or((prep, cur), |(cs, e)| (cs, self.buffer.iter_at_offset(e)));
            let (snip, first, last) = push_replacing(view.upcast_ref(), &cs, start, end);
            let rec = Pushed {
                snippet: snip.downgrade(),
                chunks: cs,
                start: first,
                end: last,
            };
            let mut p = self.pushed.borrow_mut();
            p.retain(Pushed::is_active);
            if rec.is_active() {
                p.push(rec);
            }
        });
        Ok(())
    }
    fn with_active<R>(&self, f: impl FnOnce(&Pushed) -> Option<R>) -> Option<R> {
        self.pushed
            .borrow()
            .iter()
            .rev()
            .find(|p| p.is_active())
            .and_then(f)
    }
    pub fn as_undo_step<R>(&self, f: impl FnOnce() -> R) -> R {
        let split = self.in_action.get();
        if split {
            self.buffer.end_user_action();
        }
        let res = f();
        if split {
            self.buffer.begin_user_action();
        }
        res
    }
}
impl Drop for Driver {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct Pushed {
    snippet: glib::WeakRef<sourceview5::Snippet>,
    chunks: Vec<Chunk>,
    start: gtk::TextMark,
    end: gtk::TextMark,
}
impl Pushed {
    fn is_active(&self) -> bool {
        self.snippet.upgrade().is_some_and(|s| s.buffer().is_some())
    }
}
impl Drop for Pushed {
    fn drop(&mut self) {
        for m in [&self.start, &self.end] {
            if !m.is_deleted()
                && let Some(b) = m.buffer()
            {
                b.delete_mark(m);
            }
        }
    }
}

fn insert_plain(view: &TexView, chunks: &[Chunk], typed: i32, cur: &gtk::TextIter) {
    let (buf, mut pre, mut post, mut seen) = (view.buffer(), String::new(), String::new(), false);
    for c in chunks {
        let t = match c {
            Chunk::Text(s) => s.as_str(),
            Chunk::Stop { default, .. } => {
                seen = true;
                default
            }
            Chunk::Mirror(_) => "",
        };
        if seen { &mut post } else { &mut pre }.push_str(t);
    }
    let (at, mut ins) = (cur.offset(), *cur);
    buf.begin_user_action();
    buf.insert(&mut ins, &pre);
    let exit = buf.create_mark(None, &ins, true);
    buf.insert(&mut ins, &post);
    if typed > 0 {
        buf.delete(
            &mut buf.iter_at_offset(at - typed),
            &mut buf.iter_at_offset(at),
        );
    }
    buf.end_user_action();
    buf.place_cursor(&buf.iter_at_mark(&exit));
    buf.delete_mark(&exit);
    view.scroll_mark_onscreen(&buf.get_insert());
}

fn stop_num(c: &Chunk) -> Option<i32> {
    match c {
        Chunk::Stop { n, .. } => Some(i32::from(*n)),
        _ => None,
    }
}
fn focused_chunk(
    buf: &sourceview5::Buffer,
    o: &Pushed,
    cur: i32,
    typed: i32,
) -> Option<(Vec<String>, i32, usize, i32, i32)> {
    let snip = o.snippet.upgrade()?;
    let n = usize::try_from(snip.n_chunks()).ok()?;
    if n != o.chunks.len() || o.start.is_deleted() || o.end.is_deleted() {
        return None;
    }
    let texts: Vec<String> = (0..snip.n_chunks())
        .map(|i| snip.nth_chunk(i).text().into())
        .collect();
    let (start, end) = (buf.iter_at_mark(&o.start), buf.iter_at_mark(&o.end));
    if buf.slice(&start, &end, true) != texts.concat() {
        return None;
    }
    let (focus, mut at) = (snip.focus_position(), start.offset());
    for (idx, text) in texts.iter().enumerate() {
        let len = char_count(text);
        if stop_num(&o.chunks[idx]) == Some(focus) && at <= cur - typed && cur <= at + len {
            return Some((texts, focus, idx, at, end.offset()));
        }
        at += len;
    }
    None
}
fn flattened(
    buf: &sourceview5::Buffer,
    o: &Pushed,
    inner: &[Chunk],
    cur: i32,
    typed: i32,
) -> Option<(Vec<Chunk>, i32)> {
    let (texts, focus, f, start, end) = focused_chunk(buf, o, cur, typed)?;
    if focus <= 0
        || o.chunks[..f]
            .iter()
            .any(|c| stop_num(c).is_some_and(|n| n > focus))
    {
        return None;
    }
    let imax = inner.iter().filter_map(stop_num).max().unwrap_or(0);
    let later: BTreeSet<i32> = o.chunks[f + 1..]
        .iter()
        .filter_map(stop_num)
        .filter(|&n| n > focus)
        .collect();
    let renum = |n: i32| {
        let idx = i32::try_from(later.iter().position(|&m| m == n)?).ok()?;
        u8::try_from(imax + 1 + idx).ok()
    };
    let outer_exit = o.chunks[f + 1..].iter().any(|c| stop_num(c) == Some(0));
    let mut out = Vec::new();
    let push = |out: &mut Vec<Chunk>, s: &str| {
        if !s.is_empty() {
            match out.last_mut() {
                Some(Chunk::Text(t)) => t.push_str(s),
                _ => out.push(Chunk::Text(s.into())),
            }
        }
    };
    for c in inner {
        match c {
            Chunk::Stop { n: 0, .. } if outer_exit => {}
            Chunk::Text(t) => push(&mut out, t),
            x => out.push(x.clone()),
        }
    }
    let skip = usize::try_from(cur - start).ok()?;
    push(&mut out, &texts[f].chars().skip(skip).collect::<String>());
    for (c, t) in o.chunks.iter().zip(&texts).skip(f + 1) {
        match c {
            Chunk::Stop { n: 0, .. } => out.push(Chunk::Stop {
                n: 0,
                default: t.clone(),
            }),
            Chunk::Stop { n, .. } if i32::from(*n) > focus => {
                out.push(Chunk::Stop {
                    n: renum(i32::from(*n))?,
                    default: t.clone(),
                });
            }
            Chunk::Mirror(n) if i32::from(*n) > focus => {
                out.push(Chunk::Mirror(renum(i32::from(*n))?));
            }
            _ => push(&mut out, t),
        }
    }
    Some((out, end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gdk::{Key, ModifierType as M};
    #[test]
    fn helpers_and_matching() {
        for (s, w) in [
            ("    thm", "    "),
            ("\t  x ff", "\t  "),
            ("x  ", ""),
            ("   ", "   "),
            ("", ""),
            ("\u{a0}x", ""),
        ] {
            assert_eq!(indent_of(s), w);
        }
        let set = SnippetSet::defaults();
        let m_for = |t| {
            let c = set.iter().find(|c| c.def.trigger == t).unwrap();
            SnippetMatch {
                def: &c.def,
                chunks: &c.chunks,
                trigger_len: c.def.trigger.len(),
                alt_chunks: c.alt.as_deref(),
            }
        };
        let (nn, ff, mut asked) = (m_for("NN"), m_for("ff"), Vec::new());
        assert_eq!(
            chunks_for(&nn, |n| {
                asked.push(n.to_owned());
                false
            }),
            nn.alt_chunks.unwrap()
        );
        assert_eq!(asked, ["N"]);
        assert_eq!(chunks_for(&nn, |_| true), nn.chunks);
        assert_eq!(chunks_for(&ff, |n| panic!("asked {n}")), ff.chunks);
        let n = M::empty();
        for (k, m, w) in [
            (Key::f, n, Some('f')),
            (Key::F, M::SHIFT_MASK, Some('F')),
            (Key::underscore, M::SHIFT_MASK, Some('_')),
            (Key::backslash, n, Some('\\')),
            (Key::KP_1, n, Some('1')),
            (Key::A, M::LOCK_MASK, Some('A')),
            (Key::v, M::CONTROL_MASK, None),
            (Key::f, M::ALT_MASK, None),
            (Key::f, M::SUPER_MASK, None),
        ] {
            assert_eq!(typed_char(k, m), w);
        }
        for k in [
            Key::Return,
            Key::Tab,
            Key::BackSpace,
            Key::Escape,
            Key::Left,
            Key::dead_acute,
            Key::dead_circumflex,
            Key::Multi_key,
            Key::Shift_L,
        ] {
            assert_eq!(typed_char(k, n), None);
        }
        let so = |s, m, im, w| assert_eq!(step_out_chars_for(s, m, im), w, "{s}");
        so("}{b}$", true, true, Some(1));
        so(" + y)^2", true, true, Some(5));
        so("x$ and", true, true, Some(2));
        so("é]", true, true, Some(2));
        so("no closer", true, true, None);
        so("", true, true, None);
        so(r"50\$ off}", true, true, Some(9));
        so(r"a\} b}", true, true, Some(6));
        so(r"\\}", true, true, Some(3));
        so("$f$ is}", false, false, None);
        so("x} $f$", false, false, Some(2));
        so("$f$ is}", true, true, Some(1));
        so(r"x \right\} + y", true, true, Some(10));
        so(r"x \right) + y", true, false, Some(9));
        so(r"x \right] + y", true, false, Some(9));
        so(r"x \right| + y", true, false, Some(9));
        so(r"x \right\| + y", true, false, Some(10));
        so(r"x \right\rangle + y", true, false, Some(15));
        so(r"x \) y", true, true, Some(4));
        so(r"x \] y", true, false, Some(4));
        so(r"x \rangle y", true, false, Some(9));
        so(r"x \rvert y", true, false, Some(8));
        so(r"x \rVert y", true, false, Some(8));
        so(r"x \rfloor y", true, false, Some(9));
        so(r"x \rceil y", true, false, Some(8));
        so(r"x \rangled}", true, false, Some(11));
        so(r"x \)", false, false, None);
        so(r"a\} b}", false, false, Some(6));
        let (math, txt) = (
            Context::Math {
                display: false,
                env: None,
            },
            Context::Text,
        );
        let fires = |l, c| {
            set.auto_match(l, c)
                .filter(|m| !suppress_autosnippet(m, l, c))
                .map(|m| m.def.trigger.as_str())
        };
        for (l, c, w) in [
            (r"\operatorname{hom", &math, None),
            (r"\operatorname*{lim", &math, None),
            (r"\mathrm{ker", &math, None),
            (r"\mathsf{set", &math, None),
            (r"\mathtt{inv", &math, None),
            (r"\mathrm{a_{td", &math, None),
            (r"\operatorname{Hom} + ff", &math, Some("ff")),
            (r"\arrow[r, ->", &math, None),
            (r"\ar[dr, =>", &math, None),
            (r"\ar[r] + ff", &math, Some("ff")),
            (r"\\operatorname{ff", &math, Some("ff")),
            ("see dm", &Context::TextInMath, None),
            ("see mk", &Context::TextInMath, Some("mk")),
            ("see dm", &txt, Some("dm")),
        ] {
            assert_eq!(fires(l, c), w, "{l}");
        }
        assert_eq!(
            exact_manual_match(&set, "  thm", &txt)
                .map(|m| (m.def.trigger.as_str(), m.trigger_len)),
            Some(("thm", 3))
        );
        for (l, c, w) in [
            ("x thm", &txt, None),
            ("  th", &txt, None),
            ("eqs", &txt, Some("eqs")),
            ("see sec", &txt, Some("sec")),
            ("insec", &txt, None),
            ("x ff", &math, None),
            ("  thm", &Context::Comment, None),
        ] {
            assert_eq!(
                exact_manual_match(&set, l, c).map(|m| m.def.trigger.as_str()),
                w,
                "{l}"
            );
        }
    }
}
