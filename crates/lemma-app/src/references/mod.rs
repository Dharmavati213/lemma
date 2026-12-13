//! Reference library, Zotero integration, per-PDF reading history, non-destructive PDF
//! annotations, and the References sidebar panel.
//!
//! Per-window state lives in a thread-local table keyed by [`WindowState`] pointer (cleaned up on
//! window destroy), keeping [`WindowState`] free of extra fields and deferring all disk I/O until
//! first use.

pub mod annotations;
pub mod history;
pub mod library;
pub mod panel;
pub mod zotero;

use crate::app::{self, ShortcutGroup};
use crate::bibimport::{self, Endpoints};
use crate::review_ui;
use crate::window::WindowState;
use crate::workspace::{normalize, walk_project};
use adw::prelude::*;
use lemma_core::Origin;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

/// Name of the References page of `Sidebar::stack`.
pub const PAGE_REFERENCES: &str = "references";

type OpenPdfCallback = Rc<dyn Fn(&Path, Option<String>)>;
type LibraryChangedCallback = Rc<dyn Fn()>;

/// Per-window reference library state (lazily populated from disk on first access).
pub(crate) struct ReferencesState {
    library_state: RefCell<Option<library::LibraryState>>,
    history: RefCell<Option<history::PdfHistory>>,
    entries: RefCell<Vec<library::LibraryEntry>>,
    open_pdf_cb: RefCell<Option<OpenPdfCallback>>,
    on_library_changed: RefCell<Vec<LibraryChangedCallback>>,
}

impl ReferencesState {
    fn new() -> Self {
        Self {
            library_state: RefCell::new(None),
            history: RefCell::new(None),
            entries: RefCell::new(Vec::new()),
            open_pdf_cb: RefCell::new(None),
            on_library_changed: RefCell::new(Vec::new()),
        }
    }

    fn ensure_library_loaded(&self, state: &WindowState) {
        if self.library_state.borrow().is_some() {
            return;
        }
        let loaded = state
            .paths
            .as_ref()
            .map(|p| library::LibraryState::load(&p.library_file()))
            .unwrap_or_default();
        self.library_state.replace(Some(loaded));
    }

    fn ensure_history_loaded(&self, state: &WindowState) {
        if self.history.borrow().is_some() {
            return;
        }
        let loaded = state
            .paths
            .as_ref()
            .map(|p| history::PdfHistory::load(&p.pdf_history_file()))
            .unwrap_or_default();
        self.history.replace(Some(loaded));
    }

    fn notify_library_changed(&self) {
        let callbacks = self.on_library_changed.borrow().clone();
        for cb in callbacks {
            cb();
        }
    }
}

struct WindowSlot {
    ptr: usize,
    weak: Option<Weak<WindowState>>,
    refs: Rc<ReferencesState>,
}

thread_local! {
    static WINDOWS: RefCell<Vec<WindowSlot>> = const { RefCell::new(Vec::new()) };
}

fn state_ptr(state: &WindowState) -> usize {
    std::ptr::from_ref(state) as usize
}

fn refs_of(state: &WindowState) -> Rc<ReferencesState> {
    let ptr = state_ptr(state);
    WINDOWS.with_borrow_mut(|windows| {
        windows.retain(|slot| slot.weak.as_ref().is_none_or(|w| w.strong_count() > 0));
        if let Some(slot) = windows.iter().find(|s| s.ptr == ptr) {
            return slot.refs.clone();
        }
        let refs = Rc::new(ReferencesState::new());
        windows.push(WindowSlot {
            ptr,
            weak: None,
            refs: refs.clone(),
        });
        refs
    })
}

fn ensure_installed_slot(state: &Rc<WindowState>) -> Rc<ReferencesState> {
    let ptr = Rc::as_ptr(state) as usize;
    let weak = Rc::downgrade(state);
    let (refs, attach_destroy) = WINDOWS.with_borrow_mut(|windows| {
        windows.retain(|slot| slot.weak.as_ref().is_none_or(|w| w.strong_count() > 0));
        if let Some(slot) = windows.iter_mut().find(|s| s.ptr == ptr) {
            let need_destroy = slot.weak.is_none();
            slot.weak = Some(weak);
            (slot.refs.clone(), need_destroy)
        } else {
            let refs = Rc::new(ReferencesState::new());
            windows.push(WindowSlot {
                ptr,
                weak: Some(weak),
                refs: refs.clone(),
            });
            (refs, true)
        }
    });
    if attach_destroy {
        state.window.connect_destroy(move |_| {
            WINDOWS.with_borrow_mut(|windows| {
                windows.retain(|slot| slot.ptr != ptr);
            });
        });
    }
    refs
}

/// Installs the References sidebar panel into `slot` (lazy-populated on map) and registers
/// `win.show-references` and `win.zotero-sync`.
pub fn install(state: &Rc<WindowState>, slot: &adw::Bin) {
    let _ = ensure_installed_slot(state);
    let installed_panel = panel::install(state, slot);

    let show_action = gio::SimpleAction::new("show-references", None);
    let weak_state = Rc::downgrade(state);
    let weak_panel = Rc::downgrade(&installed_panel);
    show_action.connect_activate(move |_, _| {
        if let Some(state) = weak_state.upgrade() {
            state.sidebar.show_page(PAGE_REFERENCES);
            if let Some(panel) = weak_panel.upgrade() {
                panel.focus_primary();
            }
        }
    });
    state.window.add_action(&show_action);
    app::describe_action(
        "win.show-references",
        "Show References",
        ShortcutGroup::Navigation,
        None,
    );

    let sync_action = gio::SimpleAction::new("zotero-sync", None);
    let weak_state = Rc::downgrade(state);
    sync_action.connect_activate(move |_, _| {
        if let Some(state) = weak_state.upgrade() {
            sync_zotero(&state);
        }
    });
    state.window.add_action(&sync_action);
    app::describe_action(
        "win.zotero-sync",
        "Zotero: Import Local Library",
        ShortcutGroup::General,
        None,
    );
}

/// Registers the callback invoked by [`open_pdf`] so `references` can open PDFs in the viewer
/// without circular module coupling.
pub fn set_open_pdf_handler(state: &WindowState, f: impl Fn(&Path, Option<String>) + 'static) {
    let refs = refs_of(state);
    refs.open_pdf_cb.replace(Some(Rc::new(f)));
}

/// Opens `path` in the window's PDF viewer (passing optional citation `bib_key` metadata).
pub fn open_pdf(state: &WindowState, path: &Path, bib_key: Option<String>) {
    let cb = refs_of(state).open_pdf_cb.borrow().clone();
    if let Some(cb) = cb {
        cb(path, bib_key);
    } else {
        tracing::warn!(
            "references::open_pdf called before an open-PDF handler was registered ({})",
            path.display()
        );
    }
}

/// Resolves the BibTeX citation key associated with `pdf`, checking persisted PDF links, cached
/// library entries, and indexed project `.bib` files.
pub fn find_bib_key_for_pdf(state: &WindowState, pdf: &Path) -> Option<String> {
    let target = normalize(pdf);
    let refs = refs_of(state);

    // 1. Explicit user PDF links and imported Zotero items.
    refs.ensure_library_loaded(state);
    if let Some(key) = refs
        .library_state
        .borrow()
        .as_ref()
        .and_then(|lib| lib.find_key_for_pdf(&target))
        .filter(|k| !k.trim().is_empty())
    {
        return Some(key);
    }

    // 2. Cached merged library entries.
    if let Some(key) = refs.entries.borrow().iter().find_map(|entry| {
        if entry.key.trim().is_empty() {
            return None;
        }
        let linked = entry.pdf_path.as_deref()?;
        if linked == target.as_path() || normalize(linked) == target {
            Some(entry.key.clone())
        } else {
            None
        }
    }) {
        return Some(key);
    }

    // 3. Project `.bib` entries already in the project index (file fields, citekey stem, or
    //    arXiv ID filename stem).
    let zotero_dir = configured_zotero_dir(state);
    let stem = target
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .unwrap_or("");
    let stem_arxiv = if stem.is_empty() {
        None
    } else {
        zotero::normalize_arxiv_id(stem)
            .or_else(|| zotero::normalize_arxiv_id(&stem.replace('_', "/")))
    };

    let index = state.workspace.index.borrow();
    for (bib_path, entries) in &index.bibs {
        let bib_dir = bib_path.parent();
        for entry in entries.iter() {
            if entry.key.trim().is_empty() {
                continue;
            }
            if let Some(raw_file) = entry.file.as_deref() {
                for candidate in lemma_syntax::pdf_paths_from_file_field(raw_file) {
                    if let Some(resolved) =
                        zotero::resolve_zotero_attachment(&candidate, bib_dir, &zotero_dir)
                        && normalize(&resolved) == target
                    {
                        return Some(entry.key.clone());
                    }
                }
                if let Some(resolved) =
                    zotero::resolve_zotero_attachment(raw_file, bib_dir, &zotero_dir)
                    && normalize(&resolved) == target
                {
                    return Some(entry.key.clone());
                }
            }
        }
    }

    if !stem.is_empty() {
        for entry in index.all_bib() {
            if entry.key.eq_ignore_ascii_case(stem) {
                return Some(entry.key.clone());
            }
            if let Some(target_arxiv) = stem_arxiv.as_deref() {
                let entry_arxiv = entry
                    .eprint
                    .as_deref()
                    .filter(|_| {
                        entry
                            .archive_prefix
                            .as_deref()
                            .is_none_or(|p| p.eq_ignore_ascii_case("arxiv"))
                    })
                    .and_then(zotero::normalize_arxiv_id)
                    .or_else(|| {
                        entry
                            .url
                            .as_deref()
                            .filter(|u| {
                                let l = u.to_ascii_lowercase();
                                l.contains("arxiv.org/abs/") || l.contains("arxiv.org/pdf/")
                            })
                            .and_then(zotero::normalize_arxiv_id)
                    });
                if entry_arxiv
                    .as_deref()
                    .is_some_and(|a| a.eq_ignore_ascii_case(target_arxiv))
                {
                    return Some(entry.key.clone());
                }
            }
        }
    }

    None
}

/// Inserts `\cite{key}` (or `\cite[note]{key}` when `opt_note` is non-empty) at the active
/// editor's cursor and returns `true`. When no editor is open, copies the command to the
/// clipboard, shows a toast, and returns `false`.
pub fn cite_in_editor(state: &Rc<WindowState>, key: &str, opt_note: Option<&str>) -> bool {
    let key = key.trim();
    if key.is_empty() {
        state.toast("This reference has no citation key");
        return false;
    }
    let cite = match opt_note.map(str::trim).filter(|n| !n.is_empty()) {
        Some(note) => format!("\\cite[{note}]{{{key}}}"),
        None => format!("\\cite{{{key}}}"),
    };
    if let Some(editor) = state.active_editor() {
        let buffer = editor.buffer();
        buffer.begin_user_action();
        buffer.insert_at_cursor(&cite);
        buffer.end_user_action();
        state.sidebar.dismiss_overlay();
        editor.view().grab_focus();
        true
    } else {
        state.window.clipboard().set_text(&cite);
        state.toast(&format!("Copied {cite}"));
        false
    }
}

/// Loads non-destructive annotations (highlights, bookmarks, notes) for `pdf`.
pub fn annotations_load(state: &WindowState, pdf: &Path) -> annotations::PdfAnnotations {
    state
        .paths
        .as_ref()
        .map(|paths| annotations::PdfAnnotations::load(&paths.pdf_notes_dir(), pdf))
        .unwrap_or_default()
}

/// Persists non-destructive annotations for `pdf` (removing empty sidecar files).
pub fn annotations_save(state: &WindowState, pdf: &Path, ann: &annotations::PdfAnnotations) {
    let Some(paths) = &state.paths else {
        return;
    };
    if let Err(e) = ann.save(&paths.pdf_notes_dir(), pdf) {
        tracing::warn!("cannot save PDF annotations for {}: {e}", pdf.display());
    }
}

/// Returns the remembered reading position and view preferences for `pdf`, if any.
pub fn history_get(state: &WindowState, pdf: &Path) -> Option<history::PdfReadPlace> {
    let refs = refs_of(state);
    refs.ensure_history_loaded(state);
    refs.history
        .borrow()
        .as_ref()
        .and_then(|h| h.get(pdf).cloned())
}

/// Records `place` for `pdf` in the MRU PDF history and persists `pdf-history.json`.
pub fn history_record(state: &WindowState, pdf: &Path, place: history::PdfReadPlace) {
    let refs = refs_of(state);
    refs.ensure_history_loaded(state);
    {
        let mut guard = refs.history.borrow_mut();
        let history = guard.get_or_insert_with(history::PdfHistory::default);
        history.record(pdf, place);
        if let Some(paths) = &state.paths
            && let Err(e) = history.save(&paths.pdf_history_file())
        {
            tracing::warn!("cannot save PDF history: {e}");
        }
    }
}

/// Associates local `pdf` with citation key (or entry id) `key`, saves `library.json`, and
/// notifies the References panel to refresh.
pub fn attach_pdf_to_key(state: &WindowState, key: &str, pdf: &Path) {
    let norm = normalize(pdf);
    let refs = refs_of(state);
    refs.ensure_library_loaded(state);
    {
        let mut guard = refs.library_state.borrow_mut();
        let lib = guard.get_or_insert_with(library::LibraryState::default);
        lib.attach_pdf(key, norm.clone());
        if let Some(paths) = &state.paths
            && let Err(e) = lib.save(&paths.library_file())
        {
            tracing::warn!("cannot save library state: {e}");
        }
    }
    for entry in refs.entries.borrow_mut().iter_mut() {
        if entry.key == key || entry.id == key {
            entry.pdf_path = Some(norm.clone());
        }
    }
    refs.notify_library_changed();
}

/// Appends `entry_bibtex` to the project's primary `.bib` file (creating `references.bib` in the
/// project root if none exists) as a reviewable hunk and toasts the result.
pub fn append_bibtex_to_project(state: &Rc<WindowState>, entry_bibtex: &str, key: &str) {
    let state = state.clone();
    let entry_bibtex = ensure_trailing_newline(entry_bibtex);
    let key = key.trim().to_owned();
    glib::spawn_future_local(async move {
        match append_bibtex_to_project_async(&state, &entry_bibtex, &key).await {
            Ok((display_rel, true)) => {
                state.toast(&format!("Added @{key} to {display_rel}"));
                notify_library_changed(&state);
            }
            Ok((display_rel, false)) => {
                state.toast(&format!("@{key} is already in {display_rel}"));
            }
            Err(msg) => state.toast(&msg),
        }
    });
}

/// Parses `raw_id` (arXiv ID or DOI), fetches its BibTeX entry off-thread, appends it to the
/// project's `.bib` file (deduplicating against existing entries), links `pdf_path` to the
/// resulting key in `library.json`, and toasts the outcome.
pub fn import_from_pdf_identifier(state: &Rc<WindowState>, raw_id: &str, pdf_path: &Path) {
    let id = match bibimport::parse_identifier(raw_id) {
        Ok(id) => id,
        Err(msg) => {
            state.toast(&msg);
            return;
        }
    };
    let state = state.clone();
    let pdf_path = normalize(pdf_path);
    glib::spawn_future_local(async move {
        match import_from_pdf_identifier_async(&state, id).await {
            Ok((key, display_rel, true)) => {
                attach_pdf_to_key(&state, &key, &pdf_path);
                state.toast(&format!("Added @{key} to {display_rel} and linked PDF"));
            }
            Ok((key, display_rel, false)) => {
                attach_pdf_to_key(&state, &key, &pdf_path);
                state.toast(&format!("Linked PDF to existing @{key} in {display_rel}"));
            }
            Err(msg) => state.toast(&msg),
        }
    });
}

/// Syncs items on demand from the local Zotero 7 / Better BibTeX HTTP server, merges them into
/// `library.json`, refreshes the References panel, and toasts the count or setup instructions.
pub fn sync_zotero(state: &Rc<WindowState>) {
    if !state.config.get().references.zotero_api {
        state.toast("Zotero sync is disabled in config.toml ([references] zotero_api = false)");
        return;
    }
    let state = state.clone();
    let base_url = zotero::zotero_api_url();
    let zotero_dir = configured_zotero_dir(&state);
    glib::spawn_future_local(async move {
        let fetched =
            gio::spawn_blocking(move || zotero::fetch_local_items(&base_url, &zotero_dir, None))
                .await
                .unwrap_or_else(|_| Err("Zotero sync failed unexpectedly".into()));

        match fetched {
            Ok(items) => {
                let count = items.len();
                update_library_state(&state, |lib| {
                    merge_imported_zotero_items(&mut lib.imported_items, items);
                    true
                });
                if count == 0 {
                    state.toast("Zotero library returned 0 references");
                } else {
                    let noun = if count == 1 {
                        "reference"
                    } else {
                        "references"
                    };
                    state.toast(&format!("Synced {count} {noun} from Zotero"));
                }
            }
            Err(msg) => state.toast(&msg),
        }
    });
}

// ----- Crate-Internal Helpers Shared With `panel.rs` -----

pub(crate) fn connect_library_changed(state: &WindowState, f: impl Fn() + 'static) {
    let refs = refs_of(state);
    refs.on_library_changed.borrow_mut().push(Rc::new(f));
}

pub(crate) fn notify_library_changed(state: &WindowState) {
    let refs = refs_of(state);
    refs.notify_library_changed();
}

pub(crate) fn library_state_snapshot(state: &WindowState) -> library::LibraryState {
    let refs = refs_of(state);
    refs.ensure_library_loaded(state);
    refs.library_state.borrow().clone().unwrap_or_default()
}

pub(crate) fn update_library_state(
    state: &WindowState,
    f: impl FnOnce(&mut library::LibraryState) -> bool,
) -> bool {
    let refs = refs_of(state);
    refs.ensure_library_loaded(state);
    let changed = {
        let mut guard = refs.library_state.borrow_mut();
        let lib = guard.get_or_insert_with(library::LibraryState::default);
        let changed = f(lib);
        if changed
            && let Some(paths) = &state.paths
            && let Err(e) = lib.save(&paths.library_file())
        {
            tracing::warn!("cannot save library state: {e}");
        }
        changed
    };
    if changed {
        refs.notify_library_changed();
    }
    changed
}

pub(crate) fn set_cached_entries(state: &WindowState, entries: Vec<library::LibraryEntry>) {
    refs_of(state).entries.replace(entries);
}

pub(crate) fn configured_zotero_dir(state: &WindowState) -> PathBuf {
    let raw = state.config.get().references.zotero_dir.clone();
    if raw.as_os_str().is_empty() {
        return zotero::default_zotero_dir();
    }
    expand_user_path(state, &raw)
}

pub(crate) fn configured_library_bibs(state: &WindowState) -> Vec<PathBuf> {
    state
        .config
        .get()
        .references
        .library_bibs
        .iter()
        .map(|p| expand_user_path(state, p))
        .collect()
}

pub(crate) fn configured_pdf_dirs(state: &WindowState) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = state
        .config
        .get()
        .references
        .pdf_dirs
        .iter()
        .map(|p| expand_user_path(state, p))
        .collect();
    if let Some(paths) = &state.paths {
        let papers = paths.papers_dir();
        if !dirs.iter().any(|d| d == &papers) {
            dirs.push(papers);
        }
    }
    dirs
}

/// Formats `entry` as a clean BibTeX record and returns `(bibtex, resolved_key)`.
pub(crate) fn entry_to_bibtex(entry: &library::LibraryEntry) -> (String, String) {
    let item = zotero::ZoteroItem {
        key: entry.id.clone(),
        citekey: (!entry.key.is_empty()).then(|| entry.key.clone()),
        kind: entry.kind.clone(),
        title: entry.title.clone(),
        authors: entry.author.clone(),
        year: (!entry.year.is_empty()).then(|| entry.year.clone()),
        venue: (!entry.venue.is_empty()).then(|| entry.venue.clone()),
        doi: entry.doi.clone(),
        arxiv: entry.arxiv.clone(),
        url: entry.url.clone(),
        tags: entry.tags.clone(),
        pdf_path: entry.pdf_path.clone(),
    };
    let bibtex = zotero::item_to_bibtex(&item);
    let key = bibimport::existing_keys(&bibtex)
        .into_iter()
        .next()
        .unwrap_or_else(|| entry.key.clone());
    (bibtex, key)
}

/// Discovers project `.bib` files off-thread, preferring ones named by the active document.
pub(crate) async fn discover_project_bibs(state: &WindowState) -> Vec<PathBuf> {
    let root = state.workspace.root().path().to_path_buf();
    let outdir = state.config.get().build.outdir.clone();
    let skip = root.join(if outdir.trim().is_empty() {
        ".build"
    } else {
        outdir.trim()
    });
    let named = state
        .active_editor()
        .map(|e| e.document().with_text(named_bibs_in_text))
        .unwrap_or_default();

    gio::spawn_blocking(move || {
        let walked = walk_project(&root, &[skip], 5_000, 500);
        let mut bibs: Vec<PathBuf> = walked
            .files
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("bib")))
            .collect();
        bibs.sort_by_key(|p| {
            let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned());
            (!named.iter().any(|n| Some(n) == stem.as_ref()), p.clone())
        });
        bibs
    })
    .await
    .unwrap_or_default()
}

// ----- Private Helpers -----

fn expand_user_path(state: &WindowState, path: &Path) -> PathBuf {
    match &state.paths {
        Some(paths) => paths.expand(path),
        None => {
            if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
            {
                lemma_config::expand_tilde(path, Path::new(&home))
            } else {
                path.to_path_buf()
            }
        }
    }
}

fn ensure_trailing_newline(text: &str) -> String {
    if text.ends_with('\n') {
        text.to_owned()
    } else {
        format!("{text}\n")
    }
}

fn display_rel(state: &WindowState, path: &Path) -> String {
    let root = state.workspace.root();
    root.relative(path)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

fn named_bibs_in_text(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for command in ["\\bibliography{", "\\addbibresource{"] {
        let mut rest = text;
        while let Some(at) = rest.find(command) {
            rest = &rest[at + command.len()..];
            let Some(end) = rest.find('}') else { break };
            for name in rest[..end].split(',') {
                let name = name.trim();
                let name = name.rsplit('/').next().unwrap_or(name);
                out.push(name.strip_suffix(".bib").unwrap_or(name).to_owned());
            }
        }
    }
    out
}

async fn target_project_bib(state: &WindowState) -> PathBuf {
    let bibs = discover_project_bibs(state).await;
    if let Some(first) = bibs.into_iter().next() {
        normalize(&first)
    } else {
        normalize(&state.workspace.root().path().join("references.bib"))
    }
}

async fn append_bibtex_to_project_async(
    state: &Rc<WindowState>,
    entry_bibtex: &str,
    key: &str,
) -> Result<(String, bool), String> {
    let bib = target_project_bib(state).await;
    let rel = display_rel(state, &bib);
    let is_new = state.workspace.get(&bib).is_none() && !bib.exists();
    let doc = if is_new {
        state.workspace.create_closed(&bib)
    } else {
        state.workspace.get_or_load(&bib).await?
    };

    let edit = doc.with_text(|text| {
        if !key.is_empty()
            && bibimport::existing_keys(text)
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(key))
        {
            return None;
        }
        Some(bibimport::append_edit(text, entry_bibtex))
    });

    let Some(edit) = edit else {
        if is_new && !doc.is_open() {
            state.workspace.release(&doc);
        }
        return Ok((rel, false));
    };

    if let Some(charset) = doc.charset() {
        let missing = crate::saver::unwritable(&edit.text, &charset);
        if !missing.is_empty() {
            if is_new && !doc.is_open() {
                state.workspace.release(&doc);
            }
            return Err(format!(
                "Nothing was added: {} is in the {charset} encoding, which cannot hold {} of the new entry",
                doc.display_name(),
                crate::saver::quoted_chars(&missing)
            ));
        }
    }

    review_ui::start_review(&doc, is_new);
    let turn = review_ui::begin_named_change(state, "Add Citation");
    review_ui::in_turn(&doc, turn, || {
        doc.apply_edits(&[edit], Origin::Agent { call: 0 })
    })
    .map_err(|e| format!("Cannot add the entry to {}: {e}", doc.display_name()))?;
    review_ui::recompute(&doc);

    if let Err(e) = doc.save().await {
        let name = doc.display_name();
        if is_new && !doc.is_open() {
            review_ui::drop_review(&doc);
            state.workspace.release(&doc);
            return Err(format!("Could not create {name}: {e}"));
        }
        return Err(format!("Added, but saving {name} failed: {e}"));
    }

    Ok((rel, true))
}

async fn import_from_pdf_identifier_async(
    state: &Rc<WindowState>,
    id: bibimport::Identifier,
) -> Result<(String, String, bool), String> {
    let bib = target_project_bib(state).await;
    let rel = display_rel(state, &bib);
    let is_new = |path: &Path| state.workspace.get(path).is_none() && !path.exists();

    let existing = if is_new(&bib) {
        None
    } else {
        Some(state.workspace.get_or_load(&bib).await?)
    };

    if let Some(existing_key) = existing
        .as_ref()
        .and_then(|doc| doc.with_text(|text| bibimport::find_duplicate(text, &id)))
    {
        return Ok((existing_key, rel, false));
    }

    let endpoints = Endpoints::from_env();
    let fetched_id = id.clone();
    let mut entry = gio::spawn_blocking(move || bibimport::fetch(&endpoints, &fetched_id))
        .await
        .unwrap_or_else(|_| Err("Fetching the citation failed".into()))?;

    let existing = existing.filter(|doc| {
        state
            .workspace
            .get(&bib)
            .is_some_and(|now| Rc::ptr_eq(&now, doc))
    });
    let new_file = existing.is_none() && is_new(&bib);
    let doc = match existing {
        Some(doc) => doc,
        None if new_file => state.workspace.create_closed(&bib),
        None => state.workspace.get_or_load(&bib).await?,
    };

    let edit = doc.with_text(|text| match bibimport::find_duplicate(text, &id) {
        Some(existing_key) => Err(existing_key),
        None => {
            entry.key = bibimport::unique_key(&entry.key, &bibimport::existing_keys(text));
            Ok(bibimport::append_edit(text, &entry.to_bibtex()))
        }
    });

    match edit {
        Err(existing_key) => Ok((existing_key, rel, false)),
        Ok(edit) => {
            if let Some(charset) = doc.charset() {
                let missing = crate::saver::unwritable(&edit.text, &charset);
                if !missing.is_empty() {
                    if new_file && !doc.is_open() {
                        state.workspace.release(&doc);
                    }
                    return Err(format!(
                        "Nothing was added: {} is in the {charset} encoding, which cannot hold {} of the new entry",
                        doc.display_name(),
                        crate::saver::quoted_chars(&missing)
                    ));
                }
            }
            review_ui::start_review(&doc, new_file);
            let turn = review_ui::begin_named_change(state, "Add Citation");
            review_ui::in_turn(&doc, turn, || {
                doc.apply_edits(&[edit], Origin::Agent { call: 0 })
            })
            .map_err(|e| format!("Cannot add the entry to {}: {e}", doc.display_name()))?;
            review_ui::recompute(&doc);
            if let Err(e) = doc.save().await {
                let name = doc.display_name();
                if new_file && !doc.is_open() {
                    review_ui::drop_review(&doc);
                    state.workspace.release(&doc);
                    return Err(format!("Could not create {name}: {e}"));
                }
                return Err(format!("Added, but saving {name} failed: {e}"));
            }
            Ok((entry.key, rel, true))
        }
    }
}

fn merge_imported_zotero_items(
    dest: &mut Vec<zotero::ZoteroItem>,
    incoming: Vec<zotero::ZoteroItem>,
) {
    for item in incoming {
        if let Some(existing) = dest.iter_mut().find(|e| e.key == item.key) {
            *existing = item;
        } else {
            dest.push(item);
        }
    }
}
