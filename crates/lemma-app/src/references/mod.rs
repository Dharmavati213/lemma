//! Reference library, Zotero sync, per-PDF history & annotations, and References sidebar panel.

pub mod annotations;
pub mod history;
pub mod library;
pub mod panel;
pub mod zotero;

use crate::app::{self, ShortcutGroup};
use crate::fsutil::{read_regular_bounded, write_atomic_private};
use crate::ui::add_action;
use crate::{bibimport, weak_cb, window::WindowState, workspace::normalize};
use adw::prelude::*;
use serde::{Serialize, de::DeserializeOwned};
use std::cell::RefCell;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

pub const PAGE_REFERENCES: &str = "references";

type OpenPdfCb = Rc<dyn Fn(&Path, Option<String>)>;
type WinEntry = (usize, Option<Weak<WindowState>>, Rc<ReferencesState>);

macro_rules! structs {
    ($($(#[$m:meta])* $vis:vis struct $n:ident { $($f:ident: $t:ty),* $(,)? })*) => {
        $($(#[$m])* $vis struct $n { $($f: $t),* })*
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
    struct RefsInner { lib: Option<library::LibraryState>, hist: Option<history::PdfHistory>, entries: Vec<library::LibraryEntry>, open_pdf_cb: Option<OpenPdfCb>, listeners: Vec<Rc<dyn Fn()>> }
    pub(crate) struct ReferencesState { inner: RefCell<RefsInner> }
}

impl ReferencesState {
    fn new() -> Self {
        Self {
            inner: RefCell::new(RefsInner::default()),
        }
    }
    fn lib<'a>(g: &'a mut RefsInner, st: &WindowState) -> &'a mut library::LibraryState {
        body! { g.lib.get_or_insert_with(|| st.paths.as_ref().map(|p| library::LibraryState::load(&p.library_file())).unwrap_or_default()) }
    }
    fn hist<'a>(g: &'a mut RefsInner, st: &WindowState) -> &'a mut history::PdfHistory {
        body! { g.hist.get_or_insert_with(|| st.paths.as_ref().map(|p| history::PdfHistory::load(&p.pdf_history_file())).unwrap_or_default()) }
    }
    fn notify(&self) {
        for cb in self.inner.borrow().listeners.clone() {
            cb();
        }
    }
}

thread_local! {
    static WINDOWS: RefCell<Vec<WinEntry>> = const { RefCell::new(Vec::new()) };
}

fn refs_of(st: &WindowState) -> Rc<ReferencesState> {
    body! {
        let ptr = std::ptr::from_ref(st) as usize;
        WINDOWS.with_borrow_mut(|ws| {
            ws.retain(|(_, w, _)| w.as_ref().is_none_or(|w| w.strong_count() > 0));
            if let Some((_, _, r)) = ws.iter().find(|(p, ..)| *p == ptr) { return r.clone(); }
            let r = Rc::new(ReferencesState::new());
            ws.push((ptr, None, r.clone()));
            r
        })
    }
}

pub fn install(state: &Rc<WindowState>, slot: &adw::Bin) {
    body! {
        let (ptr, weak) = (Rc::as_ptr(state) as usize, Rc::downgrade(state));
        let attach = WINDOWS.with_borrow_mut(|ws| {
            ws.retain(|(_, w, _)| w.as_ref().is_none_or(|w| w.strong_count() > 0));
            match ws.iter_mut().find(|(p, ..)| *p == ptr) {
                Some((_, w, _)) => w.replace(weak).is_none(),
                None => { ws.push((ptr, Some(weak), Rc::new(ReferencesState::new()))); true }
            }
        });
        if attach {
            state.window.connect_destroy(move |_| WINDOWS.with_borrow_mut(|ws| ws.retain(|(p, ..)| *p != ptr)));
        }
        let panel = panel::install(state, slot);
        let wp = Rc::downgrade(&panel);
        add_action(&state.window, "show-references", weak_cb!(state, |st| {
            st.sidebar.show_page(PAGE_REFERENCES);
            if let Some(p) = wp.upgrade() { p.focus_primary(); }
        }));
        app::describe_action("win.show-references", "Show References", ShortcutGroup::Navigation, None);
        add_action(&state.window, "zotero-sync", weak_cb!(state, |st| sync_zotero(&st)));
        app::describe_action("win.zotero-sync", "Zotero: Import Local Library", ShortcutGroup::General, None);
    }
}

one_liners! {
    pub fn set_open_pdf_handler(st: &WindowState, f: impl Fn(&Path, Option<String>) + 'static) { refs_of(st).inner.borrow_mut().open_pdf_cb = Some(Rc::new(f)); }
    pub fn open_pdf(st: &WindowState, path: &Path, bib_key: Option<String>) { if let Some(cb) = refs_of(st).inner.borrow().open_pdf_cb.clone() { cb(path, bib_key); } else { tracing::warn!("references::open_pdf before handler ({})", path.display()); } }
    pub fn annotations_load(st: &WindowState, pdf: &Path) -> annotations::PdfAnnotations { st.paths.as_ref().map(|p| annotations::PdfAnnotations::load(&p.pdf_notes_dir(), pdf)).unwrap_or_default() }
    pub fn annotations_save(st: &WindowState, pdf: &Path, ann: &annotations::PdfAnnotations) { if let Some(p) = &st.paths && let Err(e) = ann.save(&p.pdf_notes_dir(), pdf) { tracing::warn!("cannot save PDF annotations for {}: {e}", pdf.display()); } }
    pub fn history_get(st: &WindowState, pdf: &Path) -> Option<history::PdfReadPlace> { let r = refs_of(st); let mut g = r.inner.borrow_mut(); ReferencesState::hist(&mut g, st).get(pdf).cloned() }
    pub fn history_record(st: &WindowState, pdf: &Path, place: history::PdfReadPlace) { let r = refs_of(st); let mut g = r.inner.borrow_mut(); let h = ReferencesState::hist(&mut g, st); h.record(pdf, place); if let Some(p) = &st.paths && let Err(e) = h.save(&p.pdf_history_file()) { tracing::warn!("cannot save PDF history: {e}"); } }
    pub(crate) fn connect_library_changed(st: &WindowState, f: impl Fn() + 'static) { refs_of(st).inner.borrow_mut().listeners.push(Rc::new(f)); }
    pub(crate) fn notify_library_changed(st: &WindowState) { refs_of(st).notify(); }
    pub(crate) fn library_state_snapshot(st: &WindowState) -> library::LibraryState { let r = refs_of(st); let mut g = r.inner.borrow_mut(); ReferencesState::lib(&mut g, st).clone() }
    pub(crate) fn set_cached_entries(st: &WindowState, es: Vec<library::LibraryEntry>) { refs_of(st).inner.borrow_mut().entries = es; }
    pub(crate) fn configured_zotero_dir(st: &WindowState) -> PathBuf { let raw = st.config.get().references.zotero_dir.clone(); if raw.as_os_str().is_empty() { zotero::default_zotero_dir() } else { expand_path(st, &raw) } }
    pub(crate) fn configured_library_bibs(st: &WindowState) -> Vec<PathBuf> { st.config.get().references.library_bibs.iter().map(|p| expand_path(st, p)).collect() }
    pub(crate) fn configured_pdf_dirs(st: &WindowState) -> Vec<PathBuf> { let mut ds: Vec<_> = st.config.get().references.pdf_dirs.iter().map(|p| expand_path(st, p)).collect(); if let Some(p) = &st.paths && !ds.contains(&p.papers_dir()) { ds.push(p.papers_dir()); } ds }
    fn expand_path(st: &WindowState, p: &Path) -> PathBuf { if let Some(ps) = &st.paths { return ps.expand(p); } zotero::home_dir().map_or_else(|| p.into(), |h| lemma_config::expand_tilde(p, &h)) }
    fn display_rel(st: &WindowState, p: &Path) -> String { st.workspace.root().relative(p).unwrap_or(p).to_string_lossy().into() }
}

pub(crate) fn save_json<T: Serialize>(p: &Path, val: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(val)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write_atomic_private(p, &bytes)
}

pub(crate) fn load_json<T: Default + DeserializeOwned>(p: &Path, max: u64, what: &str) -> T {
    let Some(t) = read_regular_bounded(p, max) else {
        return T::default();
    };
    serde_json::from_str(&t).unwrap_or_else(|e| {
        tracing::warn!("ignoring corrupt {what} {}: {e}", p.display());
        T::default()
    })
}

pub(crate) fn bib_entry_arxiv(e: &lemma_syntax::BibEntry) -> Option<String> {
    body! {
        let is_ax = e.archive_prefix.as_deref().is_none_or(|p| p.eq_ignore_ascii_case("arxiv"));
        e.eprint.as_deref().filter(|_| is_ax).and_then(zotero::normalize_arxiv_id)
            .or_else(|| e.url.as_deref().and_then(zotero::arxiv_from_url))
    }
}

pub fn find_bib_key_for_pdf(st: &WindowState, pdf: &Path) -> Option<String> {
    body! {
        let (target, refs) = (normalize(pdf), refs_of(st));
        {
            let mut g = refs.inner.borrow_mut();
            if let Some(k) = ReferencesState::lib(&mut g, st).find_key_for_pdf(&target).filter(|k| !k.trim().is_empty()) {
                return Some(k);
            }
            let cached = g.entries.iter().find_map(|e| {
                let p = (!e.key.trim().is_empty()).then_some(e.pdf_path.as_deref()?)?;
                (p == target.as_path() || normalize(p) == target).then(|| e.key.clone())
            });
            if cached.is_some() { return cached; }
        }
        let zdir = configured_zotero_dir(st);
        let stem = target.file_stem().and_then(|s| s.to_str()).map(str::trim).unwrap_or("");
        let stem_ax = (!stem.is_empty()).then(|| zotero::normalize_arxiv_id(stem).or_else(|| zotero::normalize_arxiv_id(&stem.replace('_', "/")))).flatten();
        let idx = st.workspace.index.borrow();
        for (bp, entries) in &idx.bibs {
            for e in entries.iter().filter(|e| !e.key.trim().is_empty()) {
                if let Some(raw) = e.file.as_deref() {
                    let cs = lemma_syntax::pdf_paths_from_file_field(raw);
                    if cs.iter().map(String::as_str).chain([raw]).any(|c| zotero::resolve_zotero_attachment(c, bp.parent(), &zdir).is_some_and(|r| normalize(&r) == target)) {
                        return Some(e.key.clone());
                    }
                }
            }
        }
        if stem.is_empty() { return None; }
        idx.all_bib().into_iter().find_map(|e| {
            if e.key.eq_ignore_ascii_case(stem) { return Some(e.key.clone()); }
            let tax = stem_ax.as_deref()?;
            bib_entry_arxiv(e).as_deref().is_some_and(|a| a.eq_ignore_ascii_case(tax)).then(|| e.key.clone())
        })
    }
}

pub fn cite_in_editor(st: &Rc<WindowState>, key: &str, opt_note: Option<&str>) -> bool {
    body! {
        let key = key.trim();
        if key.is_empty() { st.toast("This reference has no citation key"); return false; }
        let cite = match opt_note.map(str::trim).filter(|n| !n.is_empty()) {
            Some(n) => format!("\\cite[{n}]{{{key}}}"),
            None => format!("\\cite{{{key}}}"),
        };
        if let Some(ed) = st.active_editor() {
            let buf = ed.buffer();
            buf.begin_user_action(); buf.insert_at_cursor(&cite); buf.end_user_action();
            st.sidebar.dismiss_overlay(); ed.view().grab_focus(); true
        } else {
            st.window.clipboard().set_text(&cite); st.toast(&format!("Copied {cite}")); false
        }
    }
}

pub fn attach_pdf_to_key(st: &WindowState, key: &str, pdf: &Path) {
    body! {
        let (norm, r) = (normalize(pdf), refs_of(st));
        {
            let mut g = r.inner.borrow_mut();
            let lib = ReferencesState::lib(&mut g, st);
            lib.attach_pdf(key, norm.clone());
            if let Some(p) = &st.paths && let Err(e) = lib.save(&p.library_file()) {
                tracing::warn!("cannot save library state: {e}");
            }
            for e in &mut g.entries {
                if e.key == key || e.id == key { e.pdf_path = Some(norm.clone()); }
            }
        }
        r.notify();
    }
}

pub fn append_bibtex_to_project(st: &Rc<WindowState>, entry_bibtex: &str, key: &str) {
    body! {
        let (st, key) = (st.clone(), key.trim().to_owned());
        let bibtex = if entry_bibtex.ends_with('\n') { entry_bibtex.into() } else { format!("{entry_bibtex}\n") };
        glib::spawn_future_local(async move {
            let bib = target_project_bib(&st).await;
            let rel = display_rel(&st, &bib);
            let is_new = st.workspace.get(&bib).is_none() && !bib.exists();
            let doc = if is_new { st.workspace.create_closed(&bib) } else {
                match st.workspace.get_or_load(&bib).await { Ok(d) => d, Err(e) => return st.toast(&e) }
            };
            let edit = doc.with_text(|t| {
                let dup = !key.is_empty() && bibimport::existing_keys(t).iter().any(|k| k.eq_ignore_ascii_case(&key));
                (!dup).then(|| bibimport::append_edit(t, &bibtex))
            });
            let Some(edit) = edit else {
                if is_new && !doc.is_open() { st.workspace.release(&doc); }
                return st.toast(&format!("@{key} is already in {rel}"));
            };
            match bibimport::apply_bib_edit(&st, &doc, edit, is_new).await {
                Ok(()) => { st.toast(&format!("Added @{key} to {rel}")); notify_library_changed(&st); }
                Err(e) => st.toast(&e),
            }
        });
    }
}

pub fn import_from_pdf_identifier(st: &Rc<WindowState>, raw_id: &str, pdf_path: &Path) {
    body! {
        if let Err(e) = bibimport::parse_identifier(raw_id) { return st.toast(&e); }
        let (st, raw, pdf) = (st.clone(), raw_id.to_owned(), normalize(pdf_path));
        glib::spawn_future_local(async move {
            let bib = target_project_bib(&st).await;
            let rel = display_rel(&st, &bib);
            match bibimport::add_citation(&st, &raw, &bib, None).await {
                Ok(a) => {
                    attach_pdf_to_key(&st, &a.key, &pdf);
                    st.toast(&if a.appended { format!("Added @{} to {rel} and linked PDF", a.key) }
                        else { format!("Linked PDF to existing @{} in {rel}", a.key) });
                }
                Err(e) => st.toast(&e),
            }
        });
    }
}

pub fn sync_zotero(st: &Rc<WindowState>) {
    body! {
        if !st.config.get().references.zotero_api {
            return st.toast("Zotero sync is disabled in config.toml ([references] zotero_api = false)");
        }
        let (st, base, zdir) = (st.clone(), zotero::zotero_api_url(), configured_zotero_dir(st));
        glib::spawn_future_local(async move {
            let res = gio::spawn_blocking(move || zotero::fetch_local_items(&base, &zdir, None)).await
                .unwrap_or_else(|_| Err("Zotero sync failed unexpectedly".into()));
            match res {
                Ok(items) => {
                    let n = items.len();
                    update_library_state(&st, |lib| {
                        for it in items {
                            match lib.imported_items.iter_mut().find(|e| e.key == it.key) {
                                Some(ex) => *ex = it,
                                None => lib.imported_items.push(it),
                            }
                        }
                        true
                    });
                    let msg = match n {
                        0 => "Zotero library returned 0 references".into(),
                        1 => "Synced 1 reference from Zotero".into(),
                        _ => format!("Synced {n} references from Zotero"),
                    };
                    st.toast(&msg);
                }
                Err(e) => st.toast(&e),
            }
        });
    }
}

pub(crate) fn update_library_state(
    st: &WindowState,
    f: impl FnOnce(&mut library::LibraryState) -> bool,
) -> bool {
    body! {
        let r = refs_of(st);
        let ch = {
            let mut g = r.inner.borrow_mut();
            let lib = ReferencesState::lib(&mut g, st);
            let ch = f(lib);
            if ch && let Some(p) = &st.paths && let Err(e) = lib.save(&p.library_file()) {
                tracing::warn!("cannot save library state: {e}");
            }
            ch
        };
        if ch { r.notify(); }
        ch
    }
}

pub(crate) fn entry_to_bibtex(e: &library::LibraryEntry) -> (String, String) {
    body! {
        let ne = |s: &String| (!s.is_empty()).then(|| s.clone());
        let it = zotero::ZoteroItem {
            key: e.id.clone(), citekey: ne(&e.key), kind: e.kind.clone(), title: e.title.clone(),
            authors: e.author.clone(), year: ne(&e.year), venue: ne(&e.venue), doi: e.doi.clone(),
            arxiv: e.arxiv.clone(), url: e.url.clone(), tags: e.tags.clone(), pdf_path: e.pdf_path.clone(),
        };
        let bib = zotero::item_to_bibtex(&it);
        let key = bibimport::existing_keys(&bib).into_iter().next().unwrap_or_else(|| e.key.clone());
        (bib, key)
    }
}

pub(crate) async fn discover_project_bibs(st: &WindowState) -> Vec<PathBuf> {
    bibimport::discover_bibs(st, false).await
}

async fn target_project_bib(st: &WindowState) -> PathBuf {
    let first = discover_project_bibs(st).await.into_iter().next();
    normalize(&first.unwrap_or_else(|| st.workspace.root().path().join("references.bib")))
}
