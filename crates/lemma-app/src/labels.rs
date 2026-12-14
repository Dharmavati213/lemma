//! Label tools: go-to-definition, hovers, find-references, rename, undefined/unused checks.

mod crop;
mod demo;
mod hovers;
mod problems;
mod references;
mod rename;
pub mod resolve;
pub mod scan;

pub use crop::{stop_worker as stop_crop_worker, worker_running as crop_worker_running};
pub use demo::run_hover_ref_demo;
pub use problems::{
    activate_unused, close_unused, closest_name, published, show_unused, unused_dialog, unused_rows,
};
pub use references::{
    ReferenceRow, activate_reference, close_references, find_references, reference_rows,
    references, references_popover,
};
pub use rename::{
    RenameOutcome, close_rename, rename, rename_entry, rename_label, rename_popover, rename_status,
    submit_rename,
};
pub use scan::{Finding, NameKind};

use crate::document::{DocRef, Document, ObserverId};
use crate::editor::{Editor, TextPoint, annotations, completion, remove_tag_everywhere};
use crate::ui::{Debouncer, SignalGroup};
use crate::{weak_cb, window::WindowState};
use gtk::prelude::*;
use lemma_syntax::TokenKind;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;

pub const UNDEFINED_TAG: &str = "lemma-label-undefined";
pub const CHECK_DELAY: Duration = Duration::from_millis(450);
const BUSY_RETRY: Duration = Duration::from_millis(150);

macro_rules! structs {
    ($($(#[$m:meta])* struct $n:ident { $($f:ident: $t:ty),* $(,)? })*) => {
        $($(#[$m])* struct $n { $($f: $t),* })*
    };
}
macro_rules! one_liners {
    ($($vis:vis fn $n:ident($($a:tt)*) $(-> $r:ty)? { $($b:tt)* })*) => {
        $($vis fn $n($($a)*) $(-> $r)? { $($b)* })*
    };
}
macro_rules! body {
    ($($t:tt)*) => {{ $($t)* }};
}

structs! {
    #[derive(Default)]
    struct Inner { undefined: BTreeMap<PathBuf, Vec<Finding>>, scan: scan::UndefinedCheck, cites_checked: bool, said_capped: bool, checks: u64, skipped: u64, editors: Vec<(Weak<Editor>, Weak<Document>, ObserverId)>, signals: SignalGroup }
    struct Labels { state: Weak<WindowState>, debouncer: Debouncer, inner: RefCell<Inner> }
}

type RegTools = (
    glib::WeakRef<crate::editor::TexView>,
    Option<crate::editor::hover::ProviderId>,
    Option<crate::editor::goto::ResolverId>,
);

thread_local! {
    static WINDOWS: RefCell<Vec<Rc<Labels>>> = const { RefCell::new(Vec::new()) };
    static TOOLS: RefCell<Vec<RegTools>> = const { RefCell::new(Vec::new()) };
}

one_liners! {
    fn underline_rgba(dark: bool) -> gtk::gdk::RGBA { let (r, g, b) = if dark { (0.97, 0.82, 0.28) } else { (0.90, 0.65, 0.04) }; gtk::gdk::RGBA::new(r, g, b, 1.0) }
    fn labels_of(st: &WindowState) -> Option<Rc<Labels>> { WINDOWS.with_borrow_mut(|ws| { ws.retain(|w| w.state.strong_count() > 0); ws.iter().find(|w| std::ptr::eq(w.state.as_ptr(), st)).cloned() }) }
    fn findings_for(l: &Labels, path: &Path) -> Vec<Finding> { l.inner.borrow().undefined.get(path).cloned().unwrap_or_default() }
    fn publish_problems(st: &Rc<WindowState>, l: &Labels, changed: &BTreeSet<PathBuf>) { let all: Vec<_> = l.inner.borrow().undefined.values().flatten().cloned().collect(); problems::publish(st, &all, changed); }
    pub fn index_changing(state: &Rc<WindowState>) { schedule_check(state, BUSY_RETRY); }
    pub fn check_now(state: &Rc<WindowState>) { if let Some(l) = labels_of(state) { l.debouncer.cancel(); check(state, &l); } }
    pub(crate) fn name_at_cursor(editor: &Editor) -> Option<(NameKind, Range<usize>, String)> { let cur = editor.cursor_offset(); let at = |off| name_at(&TextPoint::new(editor.document(), off)?); at(cur).or_else(|| at(crate::editor::hover::char_before(editor, cur)?)) }
    pub(crate) fn display_path(st: &WindowState, path: &Path) -> String { let base = st.build.get().and_then(|b| b.root()).and_then(|r| r.parent().map(Path::to_path_buf)).filter(|d| path.starts_with(d)).unwrap_or_else(|| st.workspace.root().path().to_path_buf()); path.strip_prefix(&base).unwrap_or(path).display().to_string() }
}

macro_rules! lget {
    ($($fn:ident -> $t:ty = $def:expr => |$l:ident| $e:expr;)*) => {
        $(pub fn $fn(s: &WindowState) -> $t { labels_of(s).map_or_else(|| $def, |$l| $e) })*
    };
}
lget! {
    check_pending -> bool = false => |l| l.debouncer.is_pending();
    checks_done -> u64 = 0 => |l| l.inner.borrow().checks;
    checks_skipped -> u64 = 0 => |l| l.inner.borrow().skipped;
    files_checked -> u64 = 0 => |l| l.inner.borrow().scan.files_checked();
    cites_checked -> bool = false => |l| l.inner.borrow().cites_checked;
    labels_checked -> bool = false => |l| l.inner.borrow().scan.labels_checked();
    undefined -> Vec<Finding> = vec![] => |l| l.inner.borrow().undefined.values().flatten().cloned().collect();
}

pub fn install(state: &Rc<WindowState>) {
    body! {
        hovers::install_css();
        problems::install(state);
        let labels = Rc::new(Labels { state: Rc::downgrade(state), debouncer: Debouncer::new(), inner: RefCell::new(Inner::default()) });
        WINDOWS.with_borrow_mut(|ws| { ws.retain(|w| w.state.strong_count() > 0); ws.push(labels.clone()); });
        if let Some(b) = state.build.get() {
            b.connect_finished(weak_cb!(state, |st, _| schedule_check(&st, Duration::from_millis(100))));
        }
        state.connect_config_changed(|st, f| {
            if f == crate::settings::ConfigFile::Config { st.editors().iter().for_each(|ed| annotations::refresh(st, ed)); }
        });
        state.connect_root_changed(|st| schedule_check(st, CHECK_DELAY));
        let hook = crate::saver::connect_saved(weak_cb!(state, |st, p, t| saved(&st, p, t)));
        let style = adw::StyleManager::default();
        let dark_id = style.connect_dark_notify(weak_cb!(state, |st, m| {
            let rgba = underline_rgba(m.is_dark());
            for ed in st.editors() {
                if let Some(t) = ed.buffer().tag_table().lookup(UNDEFINED_TAG) { t.set_underline_rgba(Some(&rgba)); }
            }
        }));
        labels.inner.borrow_mut().signals.push(&style, dark_id);
        let wl = Rc::downgrade(&labels);
        state.window.connect_destroy(move |_| {
            crate::saver::disconnect_saved(hook);
            if let Some(l) = wl.upgrade() { l.debouncer.cancel(); l.inner.borrow_mut().signals.clear(); }
        });
    }
}

fn saved(state: &Rc<WindowState>, path: &Path, text: &str) {
    body! {
        let idx = state.workspace.index.borrow();
        let open = state.workspace.get(path).is_some_and(|d| d.is_open());
        let (bib, file) = (idx.bibs.contains_key(path), idx.files.contains_key(path) && !open);
        if !bib && !file { return; }
        let thms = idx.theorem_names();
        drop(idx);
        let (p, text, ws) = (path.to_path_buf(), text.to_owned(), Rc::downgrade(state));
        glib::spawn_future_local(async move {
            let res = gio::spawn_blocking(move || {
                if bib { (Some(lemma_syntax::scan_bib(&text)), None) }
                else { (None, Some(lemma_syntax::index_file_with_theorems(&text, &thms))) }
            }).await;
            let (Some(st), Ok((es, fi))) = (ws.upgrade(), res) else { return };
            {
                let mut idx = st.workspace.index.borrow_mut();
                if let Some(e) = es && idx.bibs.contains_key(&p) { idx.bibs.insert(p.clone(), std::sync::Arc::new(e)); }
                if let Some(f) = fi && idx.files.contains_key(&p) && !st.workspace.get(&p).is_some_and(|d| d.is_open()) {
                    idx.update_file(p, std::sync::Arc::new(f));
                }
            }
            schedule_check(&st, CHECK_DELAY);
        });
    }
}

pub fn attach(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    body! {
        let Some(l) = labels_of(state) else { return };
        let doc = editor.document();
        let chg = doc.connect_changed(weak_cb!(state, |st, _, _, _| schedule_check(&st, CHECK_DELAY)));
        l.inner.borrow_mut().editors.push((Rc::downgrade(editor), Rc::downgrade(doc), chg));
        underline(&l, editor);
        if !findings_for(&l, doc.path()).is_empty() {
            publish_problems(state, &l, &BTreeSet::from([doc.path().to_path_buf()]));
        }
        schedule_check(state, CHECK_DELAY);
    }
}

pub fn detach(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    body! {
        references::close_for(state, editor);
        rename::close_for(state, editor);
        if let Some(l) = labels_of(state) {
            let gone: Vec<_> = {
                let mut g = l.inner.borrow_mut();
                let (gone, kept) = g.editors.drain(..).partition(|(e, ..)| e.upgrade().is_none_or(|ed| Rc::ptr_eq(&ed, editor)));
                g.editors = kept;
                gone
            };
            for (_, doc, id) in gone {
                if let Some(d) = doc.upgrade() { d.disconnect(id); }
            }
        }
        let buf = editor.buffer();
        if let Some(tag) = buf.tag_table().lookup(UNDEFINED_TAG) { remove_tag_everywhere(buf, &tag); }
    }
}

fn schedule_check(state: &Rc<WindowState>, delay: Duration) {
    body! {
        let Some(l) = labels_of(state) else { return };
        let wl = Rc::downgrade(&l);
        l.debouncer.trigger(delay, move || {
            let Some(l) = wl.upgrade() else { return };
            let Some(st) = l.state.upgrade() else { return };
            if completion::index_busy(&st) { schedule_check(&st, BUSY_RETRY); } else { check(&st, &l); }
        });
    }
}

fn check(state: &Rc<WindowState>, labels: &Rc<Labels>) {
    body! {
        let complete = !completion::index_capped(state);
        let changed = {
            let mut g = labels.inner.borrow_mut();
            g.checks += 1;
            if !complete && !std::mem::replace(&mut g.said_capped, true) {
                tracing::info!("project exceeds {} files: undefined references are not checked", completion::MAX_DISK_FILES);
            }
            if !g.scan.update(&state.workspace.index.borrow(), complete) {
                g.skipped += 1;
                None
            } else {
                let bp = g.scan.by_path();
                g.cites_checked = g.scan.cites_checked();
                let diff: BTreeSet<_> = g.undefined.keys().chain(bp.keys())
                    .filter(|p| g.undefined.get(*p) != bp.get(*p)).cloned().collect();
                g.undefined = bp;
                Some(diff)
            }
        };
        for ed in state.editors() {
            if changed.as_ref().is_some_and(|c| c.contains(ed.document().path())) { underline(labels, &ed); }
            annotations::refresh(state, &ed);
        }
        if let Some(c) = changed.filter(|c| !c.is_empty()) { publish_problems(state, labels, &c); }
    }
}

fn underline(labels: &Labels, editor: &Editor) {
    body! {
        let (doc, buf) = (editor.document(), editor.buffer());
        let tag = undefined_tag(buf);
        remove_tag_everywhere(buf, &tag);
        let fs = findings_for(labels, doc.path());
        if fs.is_empty() || !doc.has_line_states() { return; }
        let ranges = {
            let sg = doc.line_states.borrow();
            let Some(states) = sg.as_ref() else { return };
            let (idx, mut ranges, mut miss, mut toks) = (doc.line_index(), vec![], BTreeSet::new(), vec![]);
            let nlines = idx.line_count();
            let mut on_line = |f: &Finding, ls: usize, lt: &str| -> bool {
                toks.clear();
                states.tokens(f.line, lt, &mut toks);
                let mut hit = false;
                for t in toks.iter().filter(|t| f.kind.matches(t.kind) && t.kind != TokenKind::LabelArg) {
                    for (r, it) in scan::token_items(lt, t) {
                        if it == f.name { ranges.push(ls + r.start..ls + r.end); hit = true; }
                    }
                }
                hit
            };
            if doc.gtk_lines_match() {
                let mut cache: Option<(u32, String)> = None;
                for f in &fs {
                    if f.line < nlines && cache.as_ref().is_none_or(|(l, _)| *l != f.line) {
                        cache = doc.line_text(f.line).map(|t| (f.line, t));
                    }
                    let hit = f.line < nlines && cache.as_ref().is_some_and(|(_, lt)| on_line(f, idx.line_start(f.line), lt));
                    if !hit { miss.insert((f.kind, f.name.as_str())); }
                }
            } else {
                doc.with_text(|text| {
                    for f in &fs {
                        let hit = f.line < nlines && { let r = idx.line_range(f.line); on_line(f, r.start, &text[r]) };
                        if !hit { miss.insert((f.kind, f.name.as_str())); }
                    }
                });
            }
            if !miss.is_empty() {
                doc.with_text(|text| {
                    for (k, nm) in miss {
                        let o = scan::find_occurrences(text, &idx, |l, lt, v| states.tokens(l, lt, v), nm, k);
                        ranges.extend(o.into_iter().filter(|x| !x.definition).map(|x| x.range));
                    }
                });
            }
            ranges
        };
        for r in ranges {
            if let (Some(a), Some(b)) = (doc.iter_at_byte(r.start), doc.iter_at_byte(r.end)) { buf.apply_tag(&tag, &a, &b); }
        }
    }
}

fn undefined_tag(buf: &sourceview5::Buffer) -> gtk::TextTag {
    body! {
        let tbl = buf.tag_table();
        tbl.lookup(UNDEFINED_TAG).unwrap_or_else(|| {
            let rgba = underline_rgba(adw::StyleManager::default().is_dark());
            let tag = gtk::TextTag::new(Some(UNDEFINED_TAG));
            tag.set_underline(pango::Underline::Error); tag.set_underline_rgba(Some(&rgba));
            tbl.add(&tag); tag
        })
    }
}

pub fn underlined(editor: &Editor) -> Vec<Range<usize>> {
    body! {
        let buf = editor.buffer();
        let Some(tag) = buf.tag_table().lookup(UNDEFINED_TAG) else { return vec![] };
        let (doc, mut out, mut it) = (editor.document(), vec![], buf.start_iter());
        loop {
            if it.starts_tag(Some(&tag)) {
                let (s, mut e) = (it, it); e.forward_to_tag_toggle(Some(&tag));
                out.push(doc.byte_offset(&s)..doc.byte_offset(&e)); it = e;
            }
            if !it.forward_to_tag_toggle(Some(&tag)) { break; }
        }
        out
    }
}

pub fn unused(state: &Rc<WindowState>) -> impl std::future::Future<Output = Vec<Finding>> + use<> {
    let state = state.clone();
    async move {
        body! {
            let (mut all, files, texts) = {
                let idx = state.workspace.index.borrow();
                let (mut ts, mut fs) = (vec![], vec![]);
                for p in idx.files.keys() { if let Some(d) = state.workspace.get(p) { ts.push(d.text()); } else { fs.push(p.clone()); } }
                (scan::unused_labels(&idx), fs, ts)
            };
            let disk = move || files.iter().any(|p| std::fs::read_to_string(p).is_ok_and(|t| scan::cites_everything(&t)));
            let cite_all = texts.iter().any(|t| scan::cites_everything(t)) || gio::spawn_blocking(disk).await.unwrap_or(false);
            all.extend(scan::unused_entries(&state.workspace.index.borrow(), cite_all)); all
        }
    }
}

one_liners! {
    pub(crate) fn remember_tools(view: &crate::editor::TexView, provider: Option<crate::editor::hover::ProviderId>, resolver: Option<crate::editor::goto::ResolverId>) {
        TOOLS.with_borrow_mut(|ts| {
            ts.retain(|(v, ..)| v.upgrade().is_some());
            match ts.iter_mut().find(|(v, ..)| v.upgrade().as_ref() == Some(view)) {
                Some(e) => (e.1, e.2) = (provider.or(e.1), resolver.or(e.2)),
                None => ts.push((view.downgrade(), provider, resolver)),
            }
        });
    }
    pub fn remove_tools(editor: &Editor) {
        let view = editor.view();
        let entry = TOOLS.with_borrow_mut(|ts| ts.iter().position(|(v, ..)| v.upgrade().as_ref() == Some(view)).map(|i| ts.remove(i)));
        if let Some((_, p, r)) = entry {
            if let Some(id) = p { crate::editor::hover::unregister(view, id); }
            if let Some(id) = r { crate::editor::goto::unregister(view, id); }
        }
    }
    pub(crate) fn project_paths(st: &WindowState) -> Vec<PathBuf> {
        let mut ps: BTreeSet<_> = st.workspace.index.borrow().files.keys().cloned().collect();
        for d in st.workspace.documents() { if d.is_open() && completion::is_latex(d.path()) { ps.insert(d.path().to_path_buf()); } }
        let mut seen = BTreeSet::new();
        ps.into_iter().filter(|p| seen.insert(crate::workspace::normalize(p))).collect()
    }
    pub(crate) fn name_at(pt: &TextPoint) -> Option<(NameKind, Range<usize>, String)> {
        if let Some((rng, nm)) = pt.item() {
            let kind = match pt.token_kind()? { TokenKind::RefArg | TokenKind::LabelArg => NameKind::Label, TokenKind::CiteArg => NameKind::Cite, _ => return None };
            return Some((kind, rng, nm.into()));
        }
        name_at(&resolve::first_argument_item(pt)?)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Closing {
    Now,
    Later,
    TabGoes,
}

pub(crate) fn close_popover(pop: &gtk::Popover, view: Option<&gtk::Widget>, how: Closing) {
    body! {
        if let Some(root) = pop.root() && root.focus().is_some_and(|f| f.is_ancestor(pop)) {
            let took = how != Closing::TabGoes && view.is_some_and(|v| v.is_mapped() && v.root().is_some() && v.grab_focus());
            if !took { root.set_focus(None::<&gtk::Widget>); }
        }
        if how != Closing::TabGoes && pop.is_visible() { pop.popdown(); }
        if how == Closing::Later { let p = pop.clone(); glib::idle_add_local_once(move || if p.parent().is_some() { p.unparent(); }); }
        else if pop.parent().is_some() { pop.unparent(); }
    }
}

pub(crate) fn label_in_document(doc: &DocRef, name: &str, near: Option<u32>) -> Option<usize> {
    body! {
        if let Some(l) = near && let Some(text) = doc.line_text(l).filter(|t| t.contains(name)) {
            let mut toks = vec![];
            if let Some(st) = doc.line_states.borrow().as_ref() {
                st.tokens(l, &text, &mut toks);
                if let Some((r, _)) = toks.iter().filter(|t| t.kind == TokenKind::LabelArg)
                    .flat_map(|t| scan::token_items(&text, t)).find(|(_, it)| *it == name)
                {
                    return Some(doc.line_index().line_start(l) + r.start);
                }
            }
        }
        doc.with_text(|text| match doc.line_states.borrow().as_ref() {
            Some(st) => {
                let idx = doc.line_index();
                scan::find_occurrences(text, &idx, |l, lt, v| st.tokens(l, lt, v), name, NameKind::Label)
                    .into_iter().find(|x| x.definition).map(|x| x.range.start)
            }
            None => text.find(&format!("\\label{{{name}}}")).map(|at| at + 7),
        })
    }
}
