//! Inline equation/theorem/section numbers from `.aux` via viewport-windowed GtkSourceView `Annotations`.

use super::Editor;
use crate::document::ObserverId;
use crate::ui::{IdleCoalescer, SignalGroup};
use crate::{labels::scan, weak_cb, window::WindowState};
use lemma_syntax::{AuxInfo, FileIndex, Label, ProjectIndex};
use sourceview5::prelude::*;
use std::cell::RefCell;
use std::collections::{HashMap, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};
use std::rc::{Rc, Weak};
use std::sync::Arc;

const VIEWPORT_MARGIN: i32 = 60;

#[derive(Default)]
struct State {
    shown: Vec<(u32, String)>,
    shown_at: Vec<i32>,
    live: Vec<(i32, String, sourceview5::Annotation)>,
    live_win: Option<(i32, i32)>,
    had_breaks: bool,
    lines_id: Option<ObserverId>,
    sigs: SignalGroup,
    moves: Vec<(u32, u32, u32)>,
    dirty: bool,
    source: u64,
    rebuilds: u64,
}

struct Numbers {
    view: glib::WeakRef<super::TexView>,
    editor: Weak<Editor>,
    provider: sourceview5::AnnotationProvider,
    scroll_idle: IdleCoalescer,
    moves_idle: IdleCoalescer,
    st: RefCell<State>,
}

thread_local! {
    static VIEWS: RefCell<Vec<Rc<Numbers>>> = const { RefCell::new(Vec::new()) };
    static AUX_HASHES: RefCell<Vec<(std::sync::Weak<AuxInfo>, u64)>> = const { RefCell::new(Vec::new()) };
}

#[rustfmt::skip]
fn aux_hash(aux: &Arc<AuxInfo>) -> u64 {
    AUX_HASHES.with_borrow_mut(|hs| {
        if let Some((_, h)) = hs.iter().find(|(w, _)| std::ptr::eq(w.as_ptr(), Arc::as_ptr(aux))) { return *h; }
        hs.retain(|(w, _)| w.strong_count() > 0);
        let mut h = DefaultHasher::new();
        aux.labels.hash(&mut h);
        let out = h.finish();
        hs.push((Arc::downgrade(aux), out));
        out
    })
}

fn lookup(ed: &Editor) -> Option<Rc<Numbers>> {
    VIEWS.with_borrow(|vs| {
        vs.iter()
            .find(|n| n.view.upgrade().as_ref() == Some(ed.view()))
            .cloned()
    })
}

#[rustfmt::skip]
pub fn attach(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    if !super::completion::is_latex(editor.document().path()) || lookup(editor).is_some() { return; }
    let (provider, view) = (sourceview5::AnnotationProvider::new(), editor.view());
    view.annotations().add_provider(&provider);
    let n = Rc::new(Numbers {
        view: view.downgrade(), editor: Rc::downgrade(editor), provider,
        scroll_idle: IdleCoalescer::new(), moves_idle: IdleCoalescer::new(),
        st: RefCell::new(State { dirty: true, ..State::default() }),
    });
    {
        let mut s = n.st.borrow_mut();
        s.lines_id = Some(editor.document().connect_lines_changed(weak_cb!(&n, |n, f, r, a| follow_soon(&n, f, r, a))));
        if let Some(va) = view.vadjustment() {
            let (i1, i2) = (va.connect_value_changed(weak_cb!(&n, |n, _| queue_scroll(&n))), va.connect_changed(weak_cb!(&n, |n, _| queue_scroll(&n))));
            s.sigs.push(&va, i1); s.sigs.push(&va, i2);
        }
        let id = view.connect_map(weak_cb!(&n, |n, _| queue_scroll(&n)));
        s.sigs.push(view, id);
    }
    VIEWS.with_borrow_mut(|vs| { vs.retain(|v| v.view.upgrade().is_some()); vs.push(n); });
    refresh(state, editor);
}

#[rustfmt::skip]
pub fn detach(_state: &Rc<WindowState>, editor: &Rc<Editor>) {
    let Some(n) = lookup(editor) else { return };
    VIEWS.with_borrow_mut(|vs| vs.retain(|v| !Rc::ptr_eq(v, &n)));
    n.moves_idle.cancel(); n.scroll_idle.cancel();
    {
        let mut s = n.st.borrow_mut();
        if let Some(id) = s.lines_id.take() { editor.document().disconnect(id); }
        s.sigs.clear(); s.live.clear(); s.live_win = None;
    }
    n.provider.remove_all();
    editor.view().annotations().remove_provider(&n.provider);
}

#[rustfmt::skip]
fn follow_soon(n: &Rc<Numbers>, first: u32, rem: u32, add: u32) {
    let breaks = || n.editor.upgrade().is_some_and(|e| !e.document().gtk_lines_match());
    {
        let mut s = n.st.borrow_mut();
        if (rem == add && !s.had_breaks && !breaks()) || (s.moves.is_empty() && s.shown.last().is_none_or(|(l, _)| *l < first)) { return; }
        s.moves.push((first, rem, add));
    }
    let w = Rc::downgrade(n);
    n.moves_idle.schedule(glib::Priority::HIGH_IDLE, move || { if let Some(n) = w.upgrade() { follow(&n); } });
}

#[rustfmt::skip]
fn follow(n: &Numbers) {
    let moves = std::mem::take(&mut n.st.borrow_mut().moves);
    if moves.is_empty() { return; }
    let has_breaks = n.st.borrow().had_breaks || n.editor.upgrade().is_some_and(|e| !e.document().gtk_lines_match());
    let mut changed = false;
    {
        let mut s = n.st.borrow_mut();
        let State { shown, shown_at, .. } = &mut *s;
        for (first, rem, add) in moves {
            let start = shown.partition_point(|(l, _)| *l < first);
            let mut w = start;
            for r in start..shown.len() {
                let l = shown[r].0;
                let next = if l < first + rem { (l - first < add).then_some(l) } else { Some(l + add - rem) };
                if let Some(nl) = next {
                    changed |= nl != l;
                    if w != r { shown.swap(w, r); if !has_breaks { shown_at[w] = shown_at[r]; } }
                    shown[w].0 = nl;
                    if !has_breaks { shown_at[w] = i32::try_from(nl).unwrap_or(-1); }
                    w += 1;
                } else { changed = true; }
            }
            shown.truncate(w);
            if !has_breaks { shown_at.truncate(w); }
        }
    }
    if has_breaks {
        let shown = n.st.borrow().shown.clone();
        let (at, breaks) = gtk_lines(n.editor.upgrade().as_deref(), &shown);
        let mut s = n.st.borrow_mut();
        s.had_breaks = breaks;
        changed |= s.shown_at != at;
        if changed { s.shown_at = at; }
    }
    if changed { n.st.borrow_mut().rebuilds += 1; sync_live(n); }
}

#[rustfmt::skip]
fn show(n: &Numbers, wanted: Vec<(u32, String)>) {
    let (at, breaks) = gtk_lines(n.editor.upgrade().as_deref(), &wanted);
    {
        let mut s = n.st.borrow_mut();
        s.had_breaks = breaks;
        if s.shown == wanted && s.shown_at == at { return; }
        s.shown = wanted; s.shown_at = at; s.rebuilds += 1;
    }
    sync_live(n);
}

#[rustfmt::skip]
fn viewport_window(n: &Numbers) -> Option<(i32, i32)> {
    let v = n.view.upgrade()?;
    let r = v.visible_rect();
    if r.height() <= 0 || r.width() <= 0 {
        let c = n.editor.upgrade().map_or(0, |e| e.buffer().iter_at_mark(&e.buffer().get_insert()).line());
        return Some((c.saturating_sub(VIEWPORT_MARGIN).max(0), c.saturating_add(VIEWPORT_MARGIN + 80)));
    }
    let top = v.line_at_y(r.y()).0.line().max(0);
    let bot = v.line_at_y(r.y() + r.height() - 1).0.line().max(top).min(top.saturating_add((r.height() / 6).max(120)));
    Some((top.saturating_sub(VIEWPORT_MARGIN).max(0), bot.saturating_add(VIEWPORT_MARGIN)))
}

#[rustfmt::skip]
fn queue_scroll(n: &Rc<Numbers>) {
    let Ok(s) = n.st.try_borrow() else { return };
    if s.shown.is_empty() && s.live.is_empty() { return; }
    drop(s);
    let w = Rc::downgrade(n);
    n.scroll_idle.schedule(glib::Priority::HIGH_IDLE, move || {
        if let Some(n) = w.upgrade() && let Some(win) = viewport_window(&n) {
            let need = n.st.borrow().live_win != Some(win);
            if need { sync_live(&n); }
        }
    });
}

#[rustfmt::skip]
fn sync_live(n: &Numbers) {
    n.scroll_idle.cancel();
    let Some((w0, w1)) = viewport_window(n) else { return };
    let mk = |line: i32, text: &str| {
        let a = sourceview5::Annotation::new(Some(&format!("{text}\u{2002}")), None::<gio::Icon>, line, sourceview5::AnnotationStyle::None);
        (line, text.to_owned(), a)
    };
    let (clear_all, to_rm, to_add) = {
        let mut s = n.st.borrow_mut();
        let State { shown, shown_at, live, live_win, .. } = &mut *s;
        let valid = shown_at.iter().rposition(|&l| l >= 0).map_or(0, |i| i + 1);
        let (lo, hi) = (shown_at[..valid].partition_point(|&l| l < w0), shown_at[..valid].partition_point(|&l| l <= w1));
        let disjoint = lo == hi || live.is_empty() || live.last().unwrap().0 < shown_at[lo] || live[0].0 > shown_at[hi - 1];
        let (mut clear_all, mut to_rm, mut to_add) = (false, Vec::new(), Vec::new());
        if disjoint {
            if !live.is_empty() { clear_all = true; live.clear(); }
            for k in lo..hi {
                let item = mk(shown_at[k], &shown[k].1);
                to_add.push(item.2.clone());
                live.push(item);
            }
        } else {
            let (mut old, mut next) = (std::mem::take(live).into_iter().peekable(), Vec::with_capacity(hi - lo));
            for k in lo..hi {
                let (wl, wt) = (shown_at[k], &shown[k].1);
                while old.peek().is_some_and(|(l, _, _)| *l < wl) { to_rm.push(old.next().unwrap().2); }
                if old.peek().is_some_and(|(l, t, _)| *l == wl && t == wt) { next.push(old.next().unwrap()); continue; }
                if old.peek().is_some_and(|(l, _, _)| *l == wl) { to_rm.push(old.next().unwrap().2); }
                let item = mk(wl, wt);
                to_add.push(item.2.clone());
                next.push(item);
            }
            to_rm.extend(old.map(|(_, _, a)| a));
            *live = next;
        }
        *live_win = Some((w0, w1));
        (clear_all, to_rm, to_add)
    };
    if clear_all { n.provider.remove_all(); }
    for a in &to_rm { n.provider.remove_annotation(a); }
    for a in &to_add { n.provider.add_annotation(a); }
}

#[rustfmt::skip]
fn gtk_lines(ed: Option<&Editor>, wanted: &[(u32, String)]) -> (Vec<i32>, bool) {
    let breaks = ed.is_some_and(|e| !e.document().gtk_lines_match());
    let Some(ed) = ed.filter(|_| breaks && !wanted.is_empty()) else {
        return (wanted.iter().map(|(l, _)| i32::try_from(*l).unwrap_or(-1)).collect(), breaks);
    };
    let text = crate::document::buffer_text(ed.buffer());
    let bs = text.as_bytes();
    let at: Vec<usize> = text.match_indices(['\r', '\u{2029}']).map(|(i, _)| i)
        .filter(|&i| bs[i] != b'\r' || bs.get(i + 1) != Some(&b'\n')).collect();
    let idx = ed.document().line_index();
    let lines = wanted.iter().map(|(l, _)| {
        let st = if *l < idx.line_count() { idx.line_start(*l) } else { idx.text_len() };
        usize::try_from(*l).ok().and_then(|l| i32::try_from(l + at.partition_point(|&i| i < st)).ok()).unwrap_or(-1)
    }).collect();
    (lines, breaks)
}

#[rustfmt::skip]
fn push_line_labels(st: &lemma_syntax::LineStates, line: u32, text: &str, toks: &mut Vec<lemma_syntax::Token>, out: &mut Vec<(u32, String)>) {
    toks.clear();
    st.tokens(line, text, toks);
    for t in toks.iter().filter(|t| t.kind == lemma_syntax::TokenKind::LabelArg) {
        for (_, name) in scan::token_items(text, t) { out.push((line, name.to_owned())); }
    }
}

#[rustfmt::skip]
pub fn refresh(state: &WindowState, editor: &Editor) {
    let Some(n) = lookup(editor).filter(|n| n.editor.upgrade().is_some()) else { return };
    let clear = || { n.st.borrow_mut().moves.clear(); show(&n, Vec::new()); n.st.borrow_mut().source = 0; };
    let doc = editor.document();
    if !state.config.editor.equation_numbers { return clear(); }
    if !doc.has_line_states() { return; }
    let idx = state.workspace.index.borrow();
    if idx.aux.labels.is_empty() { return clear(); }
    let path = doc.path();
    let file = idx.files.get(path).or_else(|| idx.files.get(&crate::workspace::normalize(path))).cloned();
    let src = {
        let mut h = DefaultHasher::new();
        aux_hash(&idx.aux).hash(&mut h);
        file.iter().flat_map(|f| &f.labels).for_each(|l| (&l.name, &l.env, l.line).hash(&mut h));
        h.finish().max(1)
    };
    {
        let mut s = n.st.borrow_mut();
        if !s.dirty && s.source == src { return; }
        s.dirty = false; s.source = src; s.moves.clear();
    }
    let fast = file.as_deref().filter(|_| doc.gtk_lines_match()).and_then(|f| {
        let ls = doc.line_states.borrow();
        let st = ls.as_ref()?;
        let (mut toks, mut out, mut last) = (Vec::new(), Vec::new(), None);
        for l in &f.labels {
            if last.replace(l.line) != Some(l.line) {
                push_line_labels(st, l.line, &doc.line_text(l.line)?, &mut toks, &mut out);
            }
        }
        (out.len() >= f.labels.len()).then_some(out)
    });
    let labels = fast.unwrap_or_else(|| {
        doc.with_text(|text| {
            let ls = doc.line_states.borrow();
            let Some(st) = ls.as_ref() else { return Vec::new() };
            let li = doc.line_index();
            let (mut toks, mut out, mut last) = (Vec::new(), Vec::new(), None);
            for (at, _) in text.match_indices("\\label") {
                let line = li.line_of(at);
                if last.replace(line) != Some(line) {
                    push_line_labels(st, line, &text[li.line_range(line)], &mut toks, &mut out);
                }
            }
            out
        })
    });
    let wanted = numbers_for(&idx, file.as_deref(), labels);
    drop(idx);
    show(&n, wanted);
}

#[rustfmt::skip]
pub fn numbers_for(index: &ProjectIndex, file: Option<&FileIndex>, labels: Vec<(u32, String)>) -> Vec<(u32, String)> {
    let own: HashMap<&str, &Label> = file.iter().flat_map(|f| &f.labels).map(|l| (l.name.as_str(), l)).collect();
    let (mut proj, namer, mut out) = (None, scan::LabelNamer::new(index), Vec::<(u32, String)>::new());
    for (line, name) in labels {
        if !index.aux.labels.contains_key(&name) { continue; }
        let found = match (file, own.get(name.as_str())) {
            (Some(f), Some(l)) => Some((f, *l)),
            _ => proj.get_or_insert_with(|| scan::labels_by_name(index)).get(name.as_str()).map(|&(_, f, l)| (f, l)),
        };
        let Some(text) = found.and_then(|(f, l)| namer.info(f, l).annotation()) else { continue };
        match out.last_mut() {
            Some((last, s)) if *last == line => { s.push_str(" · "); s.push_str(&text); }
            _ => out.push((line, text)),
        }
    }
    out
}

#[rustfmt::skip]
pub fn shown(ed: &Editor) -> Vec<(u32, String)> { lookup(ed).map_or_else(Vec::new, |n| n.st.borrow().shown.clone()) }
#[rustfmt::skip]
pub fn shown_gtk_lines(ed: &Editor) -> Vec<i32> { lookup(ed).map_or_else(Vec::new, |n| n.st.borrow().shown_at.clone()) }
#[rustfmt::skip]
pub fn rebuilds(ed: &Editor) -> u64 { lookup(ed).map_or(0, |n| n.st.borrow().rebuilds) }

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::*;
    use lemma_syntax::index_file;
    use std::path::PathBuf;
    #[test]
    fn numbers_of_labels_by_line() {
        let main = "\\documentclass{article}\n\\newtheorem{theorem}{Theorem}[section]\n\
            \\begin{document}\n\\section{Intro}\\label{sec:intro}\n\\begin{theorem}\\label{thm:main}\nT\n\\end{theorem}\n\
            \\begin{align}\na \\label{eq:a}\\\\ b \\label{eq:b}\n\\end{align}\n\\label{none}\n\\input{ch}\n\\end{document}\n";
        let mut idx = ProjectIndex::default();
        idx.update_file(PathBuf::from("/p/main.tex"), Arc::new(index_file(main)));
        idx.update_file(PathBuf::from("/p/ch.tex"), Arc::new(index_file("\\section{Chapter}\\label{sec:ch}\n")));
        idx.aux = Arc::new(lemma_syntax::parse_aux(
            "\\newlabel{sec:intro}{{1}{1}}\n\\newlabel{thm:main}{{1.1}{1}}\n\
             \\newlabel{eq:a}{{1}{1}}\n\\newlabel{eq:b}{{2}{1}}\n\\newlabel{sec:ch}{{2}{2}}\n",
        ));
        let f = idx.files[&PathBuf::from("/p/main.tex")].clone();
        let ls: Vec<_> = [(3, "sec:intro"), (4, "thm:main"), (8, "eq:a"), (8, "eq:b"), (10, "none"), (11, "sec:ch")]
            .into_iter().map(|(l, s)| (l, s.to_owned())).collect();
        let exp: Vec<_> = [(3, "§1"), (4, "1.1"), (8, "(1) · (2)"), (11, "§2")].into_iter().map(|(l, s)| (l, s.to_owned())).collect();
        assert_eq!(numbers_for(&idx, Some(&f), ls.clone()), exp);
        assert_eq!(numbers_for(&idx, None, ls).len(), 4);
    }
}
