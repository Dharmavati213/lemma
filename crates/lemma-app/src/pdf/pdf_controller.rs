//! The PDF controller (ARCHITECTURE §6): owns the PDF thread handle and the document
//! generations, reloads after builds, and runs forward/inverse SyncTeX.
//!
//! The PDF pane shows a placeholder until the first PDF opens, then a toolbar (page n/N, zoom
//! out/in, fit width, dark pages, and a menu with Fit Page, 100% and the PDF's file) above the
//! [`PdfView`]. A small pill in the top left corner of the view has two labelled buttons that jump
//! between the source and the PDF ([`PdfController::sync_buttons`]): "Source" is `win.sync-inverse`
//! (the source line of the middle of what the view shows of the current page, or of the last
//! highlight while the view has not moved since) and "PDF" is `win.sync-forward` (Ctrl+Alt+J: the
//! cursor's line in the PDF, showing a hidden pane), which the editor's context menu offers too as
//! Show in PDF; Ctrl+click in the PDF is inverse search at the point clicked. The buttons take no
//! keyboard focus. The PDF thread starts with the first [`PdfController::open`]. Every open gets a
//! new generation; the view keeps showing the previous generation until the new one has opened, and
//! a PDF that fails to open leaves it in place. A new generation of the PDF shown keeps the scroll
//! position; another PDF starts at the top. A rebuild of the file asked for last is a
//! `PdfCmd::Reload`: with as many pages it shows with the old page sizes at once, and the view and
//! the strip follow the sizes the PDF thread reads afterwards (`PdfEvent::PageSizes`). A build
//! whose PDF has not changed since the last open (the same size and modification time) opens
//! nothing ([`PdfController::open_if_changed`]), so the textures, the thumbnails, the links, a
//! search and a SyncTeX highlight stay as they are.
//!
//! M3 (WP3.4): the controller also dispatches the PDF thread's answers to the [`links`],
//! [`search`] and [`sidebar`] modules (each registers itself here when it installs), sends their
//! commands, and merges the thumbnail requests of the strip and of the link preview into one
//! latest-wins list. Its toolbar gains a search button; the search bar sits below the toolbar
//! ([`PdfController::content`]).
//!
//! The PDF shown can be handed to another application: `win.pdf-open-external` opens it in the
//! system's PDF viewer (to print it, present slides full screen, …) and `win.pdf-show-in-folder`
//! shows it in the file manager (the build puts it in a hidden `.build` directory), both through
//! `gtk::FileLauncher`. They are disabled until a PDF is shown. Scripted runs start no other
//! application; tests route both with [`PdfController::set_launch_hook`].
//!
//! [`links`]: super::links
//! [`search`]: super::search
//! [`sidebar`]: super::sidebar

use super::pdf_view::{Fit, PageRect, PdfView, Reveal};
use super::portal::{self, PinnedSpec, Portal, PortalCallbacks};
use super::selection::{Selection, SelectionCallbacks};
use super::sidebar::NoteRow;
use super::tabs::{PdfTabState, PdfTabs, TabCallbacks};
use super::{detach, links, search, sidebar};
use crate::app::set_default_accels;
use crate::build_ui::install_css_once;
use crate::diagnostics_panel;
use crate::palette::{Picker, PickerRow, PickerSpec};
use crate::references;
use crate::references::annotations::{HighlightColor, PdfAnnotations};
use crate::references::history::PdfReadPlace;
use crate::window::WindowState;
use adw::prelude::*;
use gtk::gdk;
use lemma_build::PdfStamp;
use lemma_pdf::{
    Anchor, CropReq, MathIndex, PdfCmd, PdfEvent, PdfHandle, PdfMetadata, RenderedCrop, SpreadMode,
    SyncBox, ThumbReq, Thumbnail,
};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Follow-cursor mode searches this long after the cursor stops moving.
const FOLLOW_DELAY: Duration = Duration::from_millis(200);
/// Transient `TextTag` applied on the editor line when SyncTeX inverse search lands there.
const SOURCE_FLASH_TAG: &str = "lemma-synctex-flash";
/// How long the inverse-search landing tint stays at peak before fading out.
const SOURCE_FLASH_HOLD: Duration = Duration::from_millis(150);
/// Total duration of the inverse-search landing tint (~700 ms fade).
const SOURCE_FLASH_DURATION: Duration = Duration::from_millis(700);
/// At most this many forward searches wait for their answers (more mean the PDF thread is
/// gone; the oldest are forgotten).
const MAX_PENDING_FORWARDS: usize = 64;
/// How long closing the window waits for the PDF thread to let go of its document.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);

/// Default accelerators of the actions this module adds (`[keys]` in config.toml wins).
const ACCELS: &[(&str, &[&str])] = &[
    ("win.sync-forward", &["<Control><Alt>j"]),
    ("win.pdf-invert", &["<Control><Shift>i"]),
];

/// The pane's backdrop is a shade darker than the window, so the pages stand out.
const CSS: &str = "
pdfview.lemma-pdf-view { background-color: color-mix(in srgb, var(--window-bg-color) 86%, black); }
@media (prefers-color-scheme: dark) {
  pdfview.lemma-pdf-view { background-color: color-mix(in srgb, var(--window-bg-color) 62%, black); }
}
pdfview.lemma-pdf-view.dark-pages { background-color: #161618; }
.lemma-pdf-toolbar { padding: 3px 6px; border-bottom: 1px solid var(--border-color);
                     background-color: var(--window-bg-color); }
.lemma-pdf-toolbar entry { min-height: 26px; min-width: 0; padding: 0 4px; }
.lemma-pdf-toolbar button { min-height: 26px; min-width: 26px; padding: 2px; }
.lemma-pdf-toolbar .zoom-label { min-width: 3.2em; }
.lemma-pdf-toolbar menubutton.lemma-pdf-zoom-menu > button { min-width: 0; padding: 2px 3px; }
.lemma-pdf-sync { margin: 10px; opacity: 0.60; transition: opacity 150ms ease; }
.lemma-pdf-sync:hover, .lemma-pdf-sync:focus-within { opacity: 0.96; }
.lemma-pdf-sync button { min-height: 24px; min-width: 0; padding: 2px 9px; font-size: 0.82em;
                         font-weight: 500; }
.lemma-pdf-sync button image { -gtk-icon-size: 12px; }
progressbar.lemma-pdf-build-progress { min-height: 2px; }
progressbar.lemma-pdf-build-progress > trough {
  min-height: 2px; border-radius: 0; background: transparent;
}
progressbar.lemma-pdf-build-progress > trough > progress {
  min-height: 2px; border-radius: 0;
}
.lemma-pdf-content searchbar > revealer > box { padding: 4px 6px; }
.lemma-pdf-content searchbar entry { min-height: 26px; }
.lemma-pdf-content searchbar button { min-height: 26px; min-width: 26px; padding: 2px; }
.lemma-pdf-search-count { min-width: 4.5em; }
";

/// The actions that hand the PDF shown to another application (disabled while there is none).
const HANDOFF_ACTIONS: [&str; 2] = ["pdf-open-external", "pdf-show-in-folder"];

/// What another application does with the PDF shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handoff {
    /// Opens it (the system's default application for PDFs): `win.pdf-open-external`.
    Open,
    /// Shows it selected in the file manager: `win.pdf-show-in-folder`.
    ShowInFolder,
}

impl Handoff {
    /// The toast when it fails.
    fn failure(self) -> &'static str {
        match self {
            Handoff::Open => "Could not open the PDF",
            Handoff::ShowInFolder => "Could not show the PDF in Files",
        }
    }
}

/// Hands the PDF to another application instead of `gtk::FileLauncher` (see
/// [`PdfController::set_launch_hook`]); returns whether it did.
pub type LaunchHook = dyn Fn(Handoff, &Path) -> bool;

/// Who asked for thumbnails (see [`PdfController::set_thumbnail_wants`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThumbClient {
    /// The PDF strip's thumbnails.
    Strip,
    /// The page shown by a link's preview popover (served first).
    Preview,
}

/// The PDF state of one window (stored in [`WindowState::pdf`]).
pub struct PdfController {
    inner: Rc<Inner>,
}

struct Inner {
    state: Weak<WindowState>,
    view: PdfView,
    /// "empty" (the placeholder), "loading" (spinner), or "pdf".
    stack: gtk::Stack,
    placeholder: adw::StatusPage,
    toolbar: Toolbar,
    /// [`build_sync_buttons`], over the view.
    sync_buttons: gtk::Box,
    /// Sleek 2px top-edge build progress bar over the view (travels into detached windows).
    build_progress: gtk::ProgressBar,
    building: Cell<bool>,
    build_pulse_timer: RefCell<Option<glib::SourceId>>,
    /// Given to the PDF thread when it starts; `None` once the controller shuts down.
    events: RefCell<Option<async_channel::Sender<PdfEvent>>>,
    worker: RefCell<Option<PdfHandle>>,
    last_generation: Cell<u64>,
    /// `Open`s sent and not answered yet, oldest first.
    pending_opens: RefCell<Vec<(u64, PathBuf)>>,
    /// The latest `Open` sent.
    requested: RefCell<Option<(u64, PathBuf)>>,
    /// The stamp of the file the latest `Open` asked for, when it is known.
    requested_stamp: Cell<Option<PdfStamp>>,
    /// The PDF the view shows.
    shown: RefCell<Option<(u64, PathBuf)>>,
    /// Per-document dark-mode choices (Ctrl+Shift+I), overriding the system style.
    dark_overrides: RefCell<HashMap<PathBuf, bool>>,
    /// Dark-mode choice toggled before any PDF has opened yet.
    dark_default_override: Cell<Option<bool>>,
    /// The forward searches sent and not answered yet, oldest first: the PDF thread answers
    /// each, in order, saying which file and line it answers (see [`Inner::forward_answer`]).
    forwards: RefCell<VecDeque<PendingForward>>,
    /// The file and line of the last forward search answered, with the page and first box the
    /// view highlighted for it (see [`Inner::inverse_from_view`]).
    highlighted: RefCell<Option<(PathBuf, u32, u32, PageRect)>>,
    follow_timer: RefCell<Option<glib::SourceId>>,
    /// Active inverse-search landing flash in an editor buffer (buffer + fade timer).
    source_flash: RefCell<Option<(glib::WeakRef<sourceview5::Buffer>, glib::SourceId)>>,
    /// Logical page labels `(generation, labels)` for page-jump fallback when the strip is unbuilt.
    page_labels: RefCell<(u64, Vec<String>)>,
    /// The "pdf" page of `stack`: tabs, toolbar, search bar, portal, strip and view.
    content: gtk::Box,
    tabs: OnceCell<Rc<PdfTabs>>,
    portal: OnceCell<Rc<Portal>>,
    selection: OnceCell<Rc<Selection>>,
    zoom_in_action: OnceCell<gio::SimpleAction>,
    zoom_out_action: OnceCell<gio::SimpleAction>,
    follow_cursor_action: OnceCell<gio::SimpleAction>,
    two_page_action: OnceCell<gio::SimpleAction>,
    cover_page_action: OnceCell<gio::SimpleAction>,
    trim_margins_action: OnceCell<gio::SimpleAction>,
    // M3 modules (WP3.4), registered by their `install`.
    search: OnceCell<Rc<search::Search>>,
    links: OnceCell<Rc<links::Links>>,
    strip: OnceCell<Rc<sidebar::Strip>>,
    /// The thumbnail requests of the preview and of the strip, sent as one list.
    thumb_wants: RefCell<(Vec<ThumbReq>, Vec<ThumbReq>)>,
    launch_hook: RefCell<Option<Box<LaunchHook>>>,
    /// Math theorem/definition/equation/citation index of the shown generation.
    math_index: RefCell<Option<(u64, Arc<MathIndex>)>>,
    /// Extracted PDF metadata and DOI/arXiv identifiers of the shown generation.
    metadata: RefCell<Option<(u64, PdfMetadata)>>,
    /// Persistent non-destructive highlights and notes for the shown PDF.
    annotations: RefCell<PdfAnnotations>,
    /// Latest compiled build PDF and stamp (kept while reading a reference PDF tab).
    build_latest: RefCell<Option<(PathBuf, Option<PdfStamp>)>>,
    /// Saved tab / reading-history state applied once the next `PdfEvent::Opened` completes.
    pending_restore: RefCell<Option<PendingRestore>>,
    /// Guard against re-entering tab switching during tab selection callbacks.
    switching_tab: Cell<bool>,
}

/// View/tab state restored once a switched or reopened PDF finishes opening.
struct PendingRestore {
    path: PathBuf,
    anchor: Option<Anchor>,
    zoom: Option<f64>,
    fit: Fit,
    dark: Option<bool>,
    trim_margins: bool,
    back: Vec<Anchor>,
    forward: Vec<Anchor>,
    pinned: Vec<PinnedSpec>,
}

/// A forward search waiting for its answer.
struct PendingForward {
    /// The file and 1-based line searched.
    file: PathBuf,
    line: u32,
    /// How the answer scrolls; `None` when the user did not ask for it (follow-cursor mode: no
    /// message when nothing is found).
    reveal: Option<Reveal>,
    /// The PDF searched (the one the latest `Open` named): an answer that comes once another
    /// PDF is shown (a tab of another document was selected meanwhile) is not for it.
    pdf: Option<PathBuf>,
}

struct Toolbar {
    bar: gtk::Box,
    page: gtk::Entry,
    pages: gtk::Label,
    zoom: gtk::Label,
    search: gtk::ToggleButton,
    cached_page: Cell<Option<u32>>,
    cached_count: Cell<Option<u32>>,
    cached_zoom_pct: Cell<Option<i32>>,
}

impl PdfController {
    /// Opens (or reloads) `pdf` as a new generation. The view keeps its scroll anchor when it
    /// already shows `pdf`.
    pub fn open(&self, pdf: &Path) {
        self.inner.open(pdf, None);
    }

    /// Opens `pdf` like [`PdfController::open`] unless the latest open asked for the same file
    /// with the same `stamp`, which a build that wrote no new PDF reports. The stamp is taken off
    /// the main thread (the build thread's [`lemma_build::BuildOutcome::pdf_stamp`]); `None`
    /// always opens. Returns whether it opened.
    pub fn open_if_changed(&self, pdf: &Path, stamp: Option<PdfStamp>) -> bool {
        let unchanged = stamp.is_some()
            && self.inner.requested_stamp.get() == stamp
            && self.requested_pdf().as_deref() == Some(pdf);
        if !unchanged {
            self.inner.open(pdf, stamp);
        }
        !unchanged
    }

    /// True when the view shows the generation the latest open asked for (false while it loads,
    /// and after it failed to open).
    pub fn shows_requested(&self) -> bool {
        let requested = self.inner.requested.borrow().as_ref().map(|(g, _)| *g);
        requested.is_some() && requested == self.generation()
    }

    /// The generation of the latest [`PdfController::open`] (`None` before the first).
    pub fn requested_generation(&self) -> Option<u64> {
        self.inner.requested.borrow().as_ref().map(|(g, _)| *g)
    }

    /// The PDF the latest [`PdfController::open`] asked for.
    pub fn requested_pdf(&self) -> Option<PathBuf> {
        self.inner
            .requested
            .borrow()
            .as_ref()
            .map(|(_, p)| p.clone())
    }

    /// The PDF the view shows.
    pub fn pdf(&self) -> Option<PathBuf> {
        self.inner.shown.borrow().as_ref().map(|(_, p)| p.clone())
    }

    /// The generation the view shows.
    pub fn generation(&self) -> Option<u64> {
        self.inner.shown.borrow().as_ref().map(|(g, _)| *g)
    }

    /// The view.
    pub fn view(&self) -> &PdfView {
        &self.inner.view
    }

    /// Forward SyncTeX search: highlights the 1-based `line` of `file` in the PDF and scrolls
    /// to it.
    pub fn forward_search(&self, file: &Path, line: u32) {
        self.inner.forward(file, line, Some(Reveal::Always));
    }

    /// True while the pages are drawn in dark mode.
    pub fn is_dark(&self) -> bool {
        self.inner.view.is_dark()
    }

    /// Lets the PDF thread free what it keeps beside the document (`PdfCmd::Trim`): the SyncTeX
    /// scanner (about 85 KiB per page; the next sync parses the file again) and the heap's free
    /// pages; and forget that SyncTeX was used, so rebuilds parse nothing ahead. Nothing before
    /// the thread has started. ARCHITECTURE §7: a window in the background, a hidden pane.
    pub fn trim(&self) {
        self.inner.trim_worker();
        if let Some(strip) = self.inner.strip.get() {
            strip.trim_cache();
        }
    }

    /// Shows or hides the 2px top-edge build progress bar over the PDF view.
    pub fn set_building(&self, building: bool) {
        self.inner.set_building(building);
    }

    // ----- M3 (WP3.4) -----

    /// Sends `cmd` to the PDF thread (starting it if needed).
    pub fn send(&self, cmd: PdfCmd) {
        self.inner.send(cmd);
    }

    /// The pane's content below its placeholder: the toolbar, the search bar, and the strip
    /// with the view.
    pub fn content(&self) -> &gtk::Box {
        &self.inner.content
    }

    /// The toolbar above the view.
    pub fn toolbar(&self) -> &gtk::Box {
        &self.inner.toolbar.bar
    }

    /// The SyncTeX buttons in the top left corner of the view: Source (`win.sync-inverse`), then
    /// PDF (`win.sync-forward`).
    pub fn sync_buttons(&self) -> &gtk::Box {
        &self.inner.sync_buttons
    }

    /// The toolbar's search button (the search bar binds it).
    pub fn search_button(&self) -> &gtk::ToggleButton {
        &self.inner.toolbar.search
    }

    /// Replaces the thumbnails `client` wants; the PDF thread gets the preview's requests and
    /// the strip's in one latest-wins list.
    pub fn set_thumbnail_wants(&self, client: ThumbClient, reqs: Vec<ThumbReq>) {
        let merged = {
            let mut wants = self.inner.thumb_wants.borrow_mut();
            let slot = match client {
                ThumbClient::Preview => &mut wants.0,
                ThumbClient::Strip => &mut wants.1,
            };
            if *slot == reqs {
                return;
            }
            *slot = reqs;
            wants.0.iter().chain(&wants.1).copied().collect::<Vec<_>>()
        };
        // Nothing to withdraw before the PDF thread has started.
        if merged.is_empty() && self.inner.worker.borrow().is_none() {
            return;
        }
        self.inner.send(PdfCmd::WantThumbnails(merged));
    }

    /// Routes `win.pdf-open-external` and `win.pdf-show-in-folder` to `hook` (with the PDF; it
    /// returns whether it "opened" it) instead of `gtk::FileLauncher` (tests). `None` restores
    /// the launcher.
    pub fn set_launch_hook(&self, hook: Option<Box<LaunchHook>>) {
        self.inner.launch_hook.replace(hook);
    }

    pub(super) fn set_search(&self, search: Rc<search::Search>) {
        let _ = self.inner.search.set(search);
    }

    pub(super) fn search(&self) -> Option<&Rc<search::Search>> {
        self.inner.search.get()
    }

    pub(super) fn set_links(&self, links: Rc<links::Links>) {
        let _ = self.inner.links.set(links);
    }

    pub(super) fn links(&self) -> Option<&Rc<links::Links>> {
        self.inner.links.get()
    }

    pub(super) fn set_strip(&self, strip: Rc<sidebar::Strip>) {
        let _ = self.inner.strip.set(strip);
    }

    pub(super) fn strip(&self) -> Option<&Rc<sidebar::Strip>> {
        self.inner.strip.get()
    }

    /// Opens an arbitrary reference PDF (book, paper, Zotero attachment) in a PDF tab, showing
    /// the PDF pane and restoring any saved reading position.
    pub fn open_reference(&self, path: &Path, bib_key: Option<String>) {
        self.inner.open_reference(path, bib_key);
    }

    /// The BibTeX key associated with the currently shown PDF, if any.
    pub fn current_bib_key(&self) -> Option<String> {
        self.inner.current_bib_key()
    }

    /// The indexed theorems, definitions, equations and bibliography entries of the shown PDF.
    pub fn math_index(&self) -> Option<Arc<MathIndex>> {
        let shown_gen = self.generation()?;
        let guard = self.inner.math_index.borrow();
        guard
            .as_ref()
            .filter(|(g, _)| *g == shown_gen)
            .map(|(_, idx)| Arc::clone(idx))
    }

    /// DOI / arXiv identifiers detected on the first pages of the shown PDF.
    pub fn detected_identifiers(&self) -> Vec<String> {
        let Some(shown_gen) = self.generation() else {
            return Vec::new();
        };
        let guard = self.inner.metadata.borrow();
        guard
            .as_ref()
            .filter(|(g, _)| *g == shown_gen)
            .map(|(_, m)| m.identifiers.clone())
            .unwrap_or_default()
    }

    /// Pins a theorem/definition/equation crop into the Pinned References portal.
    pub fn pin_ref(&self, spec: PinnedSpec) {
        if let Some(portal) = self.inner.portal.get() {
            portal.pin(spec);
        }
    }

    /// Enables or disables Smart Margin Crop ("Trim Margins") on the PDF view.
    pub fn set_trim_margins(&self, enabled: bool) {
        self.inner.set_trim_margins(enabled);
    }

    /// Wires `Selection`, `Links`, `Strip`, `Portal`, and `references` open-PDF callbacks once
    /// all PDF modules have been installed.
    pub fn wire_extras(&self) {
        self.inner.wire_extras();
    }
}

/// The texture of a rendered crop (no copy); `None` for a malformed bitmap.
fn crop_texture(crop: RenderedCrop) -> Option<(CropReq, gdk::Texture)> {
    let RenderedCrop {
        req,
        width,
        height,
        stride,
        data,
    } = crop;
    let Some((texture, _)) = super::bgra_texture(width, height, stride, data) else {
        tracing::warn!("dropping a malformed crop for {req:?}");
        return None;
    };
    Some((req, texture))
}

/// The texture of a thumbnail from the PDF thread (no copy) and its size in bytes; `None` for a
/// malformed bitmap.
fn thumbnail_texture(thumbnail: Thumbnail) -> Option<(ThumbReq, gdk::Texture, usize)> {
    let Thumbnail {
        req,
        width,
        height,
        stride,
        data,
    } = thumbnail;
    let Some((texture, size)) = super::bgra_texture(width, height, stride, data) else {
        tracing::warn!("dropping a malformed thumbnail for {req:?}");
        return None;
    };
    Some((req, texture, size))
}

impl Inner {
    /// The PDF thread, started on first use (`None` only while shutting down).
    fn worker(&self) -> Option<PdfHandle> {
        let mut worker = self.worker.borrow_mut();
        if worker.is_none() {
            let events = self.events.borrow().clone()?;
            *worker = Some(lemma_pdf::spawn(events));
        }
        worker.clone()
    }

    fn send(&self, cmd: PdfCmd) {
        if let Some(worker) = self.worker() {
            worker.send(cmd);
        }
    }

    /// Sends `PdfCmd::Trim` to the PDF thread if it runs (see [`PdfController::trim`]).
    fn trim_worker(&self) {
        if let Some(worker) = self.worker.borrow().as_ref() {
            worker.send(PdfCmd::Trim);
        }
    }

    fn open(&self, pdf: &Path, stamp: Option<PdfStamp>) {
        self.build_latest.replace(Some((pdf.to_path_buf(), stamp)));
        if let Some(tabs) = self.tabs.get() {
            let (_id, active) = tabs.ensure_build_tab(pdf);
            if !active {
                // User is reading a reference PDF tab: remember the rebuilt PDF without
                // yanking them away; the build tab shows a subtle update indicator.
                return;
            }
        }
        self.open_path_now(pdf, stamp);
    }

    fn open_path_now(&self, pdf: &Path, stamp: Option<PdfStamp>) {
        let generation = self.last_generation.get() + 1;
        self.last_generation.set(generation);
        // A rebuild of the file asked for last shows with its page sizes until the PDF thread has
        // read the new ones (`PdfEvent::PageSizes`), instead of after reading every page.
        let rebuild = self
            .requested
            .borrow()
            .as_ref()
            .is_some_and(|(_, requested)| requested == pdf);
        self.requested
            .replace(Some((generation, pdf.to_path_buf())));
        self.requested_stamp.set(stamp);
        self.pending_opens
            .borrow_mut()
            .push((generation, pdf.to_path_buf()));
        if self.shown.borrow().is_none() {
            self.stack.set_visible_child_name("loading");
        }
        let pdf = pdf.to_path_buf();
        self.send(if rebuild {
            PdfCmd::Reload { generation, pdf }
        } else {
            PdfCmd::Open { generation, pdf }
        });
    }

    fn current_bib_key(&self) -> Option<String> {
        if let Some(key) = self
            .tabs
            .get()
            .and_then(|t| t.active())
            .and_then(|tab| tab.bib_key)
        {
            return Some(key);
        }
        let state = self.state.upgrade()?;
        let (_, path) = self.shown.borrow().clone()?;
        references::find_bib_key_for_pdf(&state, &path)
    }

    fn save_active_tab_state(&self) {
        let Some((_, shown_path)) = self.shown.borrow().clone() else {
            return;
        };
        let anchor = self.view.anchor();
        let zoom = self.view.zoom();
        let fit = self.view.fit();
        let dark = self.dark_overrides.borrow().get(&shown_path).copied();
        let trim_margins = self.view.is_trim_margins();
        let (back, forward) = self
            .links
            .get()
            .map(|l| l.history_snapshot())
            .unwrap_or_default();
        let pinned = self
            .portal
            .get()
            .map(|p| p.snapshot_specs())
            .unwrap_or_default();
        if let Some(tabs) = self.tabs.get() {
            tabs.update_active_state(|tab| {
                tab.anchor = anchor;
                tab.zoom = zoom;
                tab.fit = fit;
                tab.dark = dark;
                tab.trim_margins = trim_margins;
                tab.back = back;
                tab.forward = forward;
                tab.pinned = pinned;
            });
        }
        if let (Some(state), Some(anchor)) = (self.state.upgrade(), anchor) {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let fit_str = match fit {
                Fit::Width => "width",
                Fit::Page => "page",
                Fit::None => "none",
            }
            .to_owned();
            references::history_record(
                &state,
                &shown_path,
                PdfReadPlace {
                    page: anchor.page,
                    frac: anchor.frac,
                    x: anchor.x,
                    zoom,
                    fit: fit_str,
                    dark,
                    trim_margins,
                    last_opened_unix: now,
                },
            );
        }
    }

    fn open_reference(&self, path: &Path, bib_key: Option<String>) {
        if !path.is_file() {
            if let Some(state) = self.state.upgrade() {
                state.toast(&format!("PDF file not found: {}", path.display()));
            }
            return;
        }
        let Some(state) = self.state.upgrade() else {
            return;
        };
        if detach::is_detached(&state) {
            detach::present(&state);
        } else {
            state.pdf_pane.set_visible(true);
        }
        let resolved_key = bib_key.or_else(|| references::find_bib_key_for_pdf(&state, path));
        let Some(tabs) = self.tabs.get() else {
            self.open_path_now(path, None);
            return;
        };
        let prev_active = tabs.active_id();
        self.save_active_tab_state();
        self.switching_tab.set(true);
        let (id, created) = tabs.open_reference(path, resolved_key);
        self.switching_tab.set(false);
        if prev_active == Some(id) && self.shown.borrow().as_ref().is_some_and(|(_, p)| p == path) {
            return;
        }
        let restore = if !created {
            tabs.active().map(|tab| PendingRestore::from_tab(&tab))
        } else {
            references::history_get(&state, path)
                .map(|place| PendingRestore::from_history(path, &place))
        };
        self.pending_restore.replace(restore);
        self.open_path_now(path, None);
    }

    fn switch_tab(&self, id: u64) {
        if self.switching_tab.get() {
            return;
        }
        let Some(tabs) = self.tabs.get() else {
            return;
        };
        if tabs.active_id() == Some(id) {
            return;
        }
        self.save_active_tab_state();
        self.switching_tab.set(true);
        let tab = tabs.select(id);
        self.switching_tab.set(false);
        let Some(tab) = tab else {
            return;
        };
        let (target_path, stamp) = if tab.is_build {
            if let Some((latest, stamp)) = self.build_latest.borrow().clone() {
                (latest, stamp)
            } else {
                (tab.path.clone(), None)
            }
        } else {
            (tab.path.clone(), None)
        };
        let mut restore = PendingRestore::from_tab(&tab);
        restore.path = target_path.clone();
        self.pending_restore.replace(Some(restore));
        self.open_path_now(&target_path, stamp);
    }

    fn close_tab(&self, id: u64) {
        let Some(tabs) = self.tabs.get() else {
            return;
        };
        let closing_active = tabs.active_id() == Some(id);
        if closing_active {
            self.save_active_tab_state();
        }
        self.switching_tab.set(true);
        let next = tabs.close(id);
        self.switching_tab.set(false);
        if !closing_active {
            return;
        }
        if let Some(next_id) = next
            && let Some(tab) = tabs.active()
            && tab.id == next_id
        {
            let (target_path, stamp) = if tab.is_build {
                self.build_latest
                    .borrow()
                    .clone()
                    .unwrap_or_else(|| (tab.path.clone(), None))
            } else {
                (tab.path.clone(), None)
            };
            let mut restore = PendingRestore::from_tab(&tab);
            restore.path = target_path.clone();
            self.pending_restore.replace(Some(restore));
            self.open_path_now(&target_path, stamp);
        } else {
            self.shown.replace(None);
            self.requested.replace(None);
            self.requested_stamp.set(None);
            self.annotations.replace(PdfAnnotations::default());
            self.view.clear_highlights();
            self.view.clear_selection();
            if let Some(portal) = self.portal.get() {
                portal.unpin_all();
            }
            self.stack.set_visible_child_name("empty");
            self.enable_handoff();
        }
    }

    fn set_trim_margins(&self, enabled: bool) {
        self.view.set_trim_margins(enabled);
        if let Some(action) = self.trim_margins_action.get() {
            action.set_state(&enabled.into());
        }
        if enabled && self.shown.borrow().is_some() {
            self.send(PdfCmd::ContentMargins);
        }
    }

    fn sync_annotations_to_views(&self) {
        let dark = self.view.is_dark();
        let ann = self.annotations.borrow();
        type PageHighlightVec = Vec<(Vec<PageRect>, (f32, f32, f32, f32))>;
        let mut by_page: HashMap<u32, PageHighlightVec> = HashMap::new();
        let mut notes = Vec::with_capacity(ann.highlights.len());
        for hl in &ann.highlights {
            let rgba = hl.color.rgba(dark);
            by_page
                .entry(hl.page)
                .or_default()
                .push((hl.rects.clone(), rgba));
            let y_bp = hl.rects.first().map_or(0.0, |r| r.1);
            notes.push(NoteRow {
                id: hl.id,
                page: hl.page,
                y_bp,
                color_rgba: rgba,
                text: hl.text.clone(),
                note: hl.note.clone(),
            });
        }
        self.view.set_highlights(by_page);
        if let Some(strip) = self.strip.get() {
            strip.set_notes(notes);
        }
    }

    fn add_highlight(
        &self,
        page: u32,
        rects: Vec<PageRect>,
        text: String,
        color: HighlightColor,
        note: String,
    ) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let Some((_, path)) = self.shown.borrow().clone() else {
            return;
        };
        {
            let mut ann = self.annotations.borrow_mut();
            ann.add_highlight(page, rects, text, color, note);
            references::annotations_save(&state, &path, &ann);
        }
        self.sync_annotations_to_views();
    }

    fn remove_highlight(&self, id: u64) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let Some((_, path)) = self.shown.borrow().clone() else {
            return;
        };
        let removed = {
            let mut ann = self.annotations.borrow_mut();
            let ok = ann.remove_highlight(id);
            if ok {
                references::annotations_save(&state, &path, &ann);
            }
            ok
        };
        if removed {
            self.sync_annotations_to_views();
        }
    }

    fn edit_highlight_dialog(self: &Rc<Self>, id: u64) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let existing = {
            let ann = self.annotations.borrow();
            ann.highlights
                .iter()
                .find(|h| h.id == id)
                .map(|h| (h.color, h.note.clone(), h.text.clone()))
        };
        let Some((color, note, text)) = existing else {
            return;
        };
        let entry = gtk::Entry::builder()
            .text(&note)
            .placeholder_text("Add a note about this highlight…")
            .activates_default(true)
            .build();
        let preview = if text.chars().count() > 100 {
            let short: String = text.chars().take(100).collect();
            format!("“{short}…”")
        } else {
            format!("“{text}”")
        };
        let dialog = adw::AlertDialog::builder()
            .heading("Edit Highlight Note")
            .body(&preview)
            .extra_child(&entry)
            .close_response("cancel")
            .default_response("save")
            .build();
        dialog.add_responses(&[
            ("remove", "_Remove"),
            ("cancel", "_Cancel"),
            ("save", "_Save"),
        ]);
        dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
        dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
        let weak = Rc::downgrade(self);
        dialog.connect_response(None, move |_, resp| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if resp == "remove" {
                inner.remove_highlight(id);
            } else if resp == "save" {
                let new_note = entry.text().to_string();
                if let (Some(state), Some((_, path))) =
                    (inner.state.upgrade(), inner.shown.borrow().clone())
                {
                    let mut ann = inner.annotations.borrow_mut();
                    if ann.update_highlight(id, color, new_note) {
                        references::annotations_save(&state, &path, &ann);
                    }
                }
                inner.sync_annotations_to_views();
            }
        });
        let parent: gtk::Widget = self
            .view
            .root()
            .map_or_else(|| state.window.clone().upcast(), |r| r.upcast());
        dialog.present(Some(&parent));
    }

    fn cite_label(&self, label: &str) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        if let Some(key) = self.current_bib_key() {
            references::cite_in_editor(&state, &key, Some(label));
        } else {
            if let Some(display) = gdk::Display::default() {
                display.clipboard().set_text(label);
            }
            state.toast(&format!("Copied “{label}”"));
        }
    }

    fn wire_extras(self: &Rc<Self>) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        // Register open-PDF callback for References sidebar, Files panel, CLI, Open dialog.
        let weak = Rc::downgrade(self);
        references::set_open_pdf_handler(&state, move |path, bib_key| {
            if let Some(inner) = weak.upgrade() {
                inner.open_reference(path, bib_key);
            }
        });

        // Build Selection controller with full callbacks.
        let weak_req = Rc::downgrade(self);
        let weak_hl = Rc::downgrade(self);
        let weak_search = Rc::downgrade(self);
        let weak_cite = Rc::downgrade(self);
        let weak_jump = Rc::downgrade(self);
        let weak_pin = Rc::downgrade(self);
        let weak_hit_link = Rc::downgrade(self);
        let weak_detect = Rc::downgrade(self);
        let weak_hit_hl = Rc::downgrade(self);
        let weak_edit_hl = Rc::downgrade(self);
        let weak_rm_hl = Rc::downgrade(self);
        let weak_import_id = Rc::downgrade(self);
        let weak_run_import = Rc::downgrade(self);

        let selection = Selection::new(
            &state,
            &self.view,
            SelectionCallbacks {
                on_request_text: Rc::new(move |page| {
                    if let Some(inner) = weak_req.upgrade() {
                        inner.send(PdfCmd::PageText { page });
                    }
                }),
                on_highlight: Rc::new(move |page, rects, text, color, note| {
                    if let Some(inner) = weak_hl.upgrade() {
                        inner.add_highlight(page, rects, text, color, note);
                    }
                }),
                on_search_selection: Rc::new(move |text| {
                    if let Some(inner) = weak_search.upgrade()
                        && let Some(state) = inner.state.upgrade()
                    {
                        search::search_now(&state, &text);
                    }
                }),
                on_cite_selection: Rc::new(move |page, ref_label| {
                    if let Some(inner) = weak_cite.upgrade()
                        && let Some(state) = inner.state.upgrade()
                    {
                        let note = ref_label.unwrap_or_else(|| format!("p. {}", page + 1));
                        if let Some(key) = inner.current_bib_key() {
                            references::cite_in_editor(&state, &key, Some(&note));
                        } else if let Some(display) = gdk::Display::default() {
                            display.clipboard().set_text(&note);
                            state.toast(&format!("Copied “{note}”"));
                        }
                    }
                }),
                on_jump_ref: Rc::new(move |detected| {
                    if let Some(inner) = weak_jump.upgrade()
                        && let Some(shown_gen) = inner.shown.borrow().as_ref().map(|(g, _)| *g)
                        && let Some((_, index)) = inner
                            .math_index
                            .borrow()
                            .as_ref()
                            .filter(|(g, _)| *g == shown_gen)
                        && let Some(item) = if detected.is_bib {
                            index.resolve_bib(&detected.number)
                        } else {
                            index.resolve(detected.kind, &detected.number)
                        }
                    {
                        let (page, y) = (item.page, item.y_start_bp);
                        if let Some(links) = inner.links.get() {
                            links.jump(page, Some(y));
                        } else {
                            inner.view.scroll_to_point(page, y, links::JUMP_MARGIN);
                        }
                    }
                }),
                on_pin_ref: Rc::new(move |detected| {
                    if let Some(inner) = weak_pin.upgrade()
                        && let Some(shown_gen) = inner.shown.borrow().as_ref().map(|(g, _)| *g)
                        && let Some(spec) = inner
                            .math_index
                            .borrow()
                            .as_ref()
                            .filter(|(g, _)| *g == shown_gen)
                            .and_then(|(_, index)| {
                                let item = if detected.is_bib {
                                    index.resolve_bib(&detected.number)
                                } else {
                                    index.resolve(detected.kind, &detected.number)
                                }?;
                                let page_label = inner
                                    .strip
                                    .get()
                                    .map(|s| s.page_label(item.page))
                                    .unwrap_or_else(|| (item.page + 1).to_string());
                                Some(PinnedSpec {
                                    page: item.page,
                                    page_label,
                                    label: item.title.clone(),
                                    region_bp: item.bbox_bp,
                                })
                            })
                        && let Some(portal) = inner.portal.get()
                    {
                        portal.pin(spec);
                    }
                }),
                on_hit_link: Rc::new(move |x, y| {
                    weak_hit_link
                        .upgrade()
                        .and_then(|i| i.links.get().map(|l| l.has_interactive_hit(x, y)))
                        .unwrap_or(false)
                }),
                on_detect_ref: Rc::new(move |page, char_idx| {
                    weak_detect
                        .upgrade()
                        .and_then(|i| {
                            i.links
                                .get()
                                .and_then(|l| l.detected_ref_at(page, char_idx))
                        })
                        .map(|(d, _)| d)
                }),
                on_hit_highlight: Rc::new(move |page, x_bp, y_bp| {
                    weak_hit_hl.upgrade().and_then(|i| {
                        i.annotations
                            .borrow()
                            .hit_highlight(page, x_bp, y_bp)
                            .map(|h| h.id)
                    })
                }),
                on_edit_highlight: Rc::new(move |id| {
                    if let Some(inner) = weak_edit_hl.upgrade() {
                        inner.edit_highlight_dialog(id);
                    }
                }),
                on_remove_highlight: Rc::new(move |id| {
                    if let Some(inner) = weak_rm_hl.upgrade() {
                        inner.remove_highlight(id);
                    }
                }),
                on_import_citation: Rc::new(move || {
                    weak_import_id.upgrade().and_then(|i| {
                        let shown_gen = i.shown.borrow().as_ref().map(|(g, _)| *g)?;
                        i.metadata
                            .borrow()
                            .as_ref()
                            .filter(|(g, _)| *g == shown_gen)
                            .and_then(|(_, m)| m.identifiers.first().cloned())
                    })
                }),
                on_run_import_citation: Rc::new(move |raw_id| {
                    if let Some(inner) = weak_run_import.upgrade()
                        && let Some(state) = inner.state.upgrade()
                        && let Some((_, path)) = inner.shown.borrow().clone()
                    {
                        references::import_from_pdf_identifier(&state, &raw_id, &path);
                    }
                }),
            },
        );
        let _ = self.selection.set(selection.clone());

        // Wire Links to share Selection's bounded PageText cache + Portal + Cite.
        if let Some(links) = self.links.get() {
            let sel_weak = Rc::downgrade(&selection);
            links.set_page_text_provider(move |page| {
                sel_weak.upgrade().and_then(|s| s.page_text(page))
            });
            let weak_pin = Rc::downgrade(self);
            links.set_pin_handler(move |spec| {
                if let Some(inner) = weak_pin.upgrade()
                    && let Some(portal) = inner.portal.get()
                {
                    portal.pin(spec);
                }
            });
            let weak_cite = Rc::downgrade(self);
            links.set_cite_handler(move |label| {
                if let Some(inner) = weak_cite.upgrade() {
                    inner.cite_label(&label);
                }
            });
        }

        // Wire Strip Index/Notes Pin + Delete handlers.
        if let Some(strip) = self.strip.get() {
            let weak_pin = Rc::downgrade(self);
            strip.set_pin_handler(move |spec| {
                if let Some(inner) = weak_pin.upgrade()
                    && let Some(portal) = inner.portal.get()
                {
                    portal.pin(spec);
                }
            });
            let weak_del = Rc::downgrade(self);
            strip.set_delete_note_handler(move |id| {
                if let Some(inner) = weak_del.upgrade() {
                    inner.remove_highlight(id);
                }
            });
        }
    }

    /// Takes the pending `Open` of `generation` (and drops older ones, which the PDF thread has
    /// answered already); returns its path.
    fn take_pending(&self, generation: u64) -> Option<PathBuf> {
        let mut pending = self.pending_opens.borrow_mut();
        let path = pending
            .iter()
            .find(|(g, _)| *g == generation)
            .map(|(_, p)| p.clone());
        pending.retain(|(g, _)| *g > generation);
        path
    }

    fn forward(&self, file: &Path, line: u32, reveal: Option<Reveal>) {
        // Explicit forward search while reading a reference PDF switches back to the build PDF.
        if reveal.is_some()
            && let Some(tabs) = self.tabs.get()
            && let Some(build_id) = tabs.build_tab_id()
            && tabs.active_id() != Some(build_id)
        {
            self.switch_tab(build_id);
        }
        if self.shown.borrow().is_none() {
            if reveal.is_some()
                && let Some(state) = self.state.upgrade()
            {
                state.toast("There is no PDF to search yet; build with F5");
            }
            return;
        }
        // Asked for: a hidden pane shows. A PDF in its own window is left where it is, so the
        // keyboard focus stays in the editor.
        if reveal.is_some()
            && let Some(state) = self.state.upgrade()
            && !detach::is_detached(&state)
        {
            state.pdf_pane.set_visible(true);
        }
        let pdf = self.requested.borrow().as_ref().map(|(_, pdf)| pdf.clone());
        {
            let mut forwards = self.forwards.borrow_mut();
            if forwards.len() >= MAX_PENDING_FORWARDS {
                forwards.pop_front();
            }
            forwards.push_back(PendingForward {
                file: file.to_path_buf(),
                line,
                reveal,
                pdf,
            });
        }
        self.send(PdfCmd::Forward {
            file: file.to_path_buf(),
            line,
        });
    }

    /// Inverse search from what the view shows (`win.sync-inverse`). While it still shows the
    /// highlight of a forward search, that search's line: SyncTeX is per line, and the
    /// highlighted line of the PDF may begin with the source line before.
    fn inverse_from_view(self: &Rc<Self>) {
        if self.shown.borrow().is_none() {
            if let Some(state) = self.state.upgrade() {
                state.toast("There is no PDF to search yet; build with F5");
            }
            return;
        }
        let shown = self.view.shown_highlight();
        let searched = self
            .highlighted
            .borrow()
            .clone()
            .filter(|(_, _, page, rect)| shown == Some((*page, *rect)));
        match searched {
            Some((file, line, ..)) => self.show_source(file, line),
            None => {
                let points = self.view.sync_points();
                if points.is_empty() {
                    if let Some(state) = self.state.upgrade() {
                        state.toast("No source location found at this point");
                    }
                } else {
                    self.send(PdfCmd::InversePoints { points });
                }
            }
        }
    }

    /// Opens `file` at the 1-based `line`. From a PDF in its own window, the editor's window
    /// comes forward. Reuses an already-open tab (including across symlinks) and never creates
    /// a blank tab for a missing source file.
    fn show_source(self: &Rc<Self>, file: PathBuf, line: u32) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        if detach::is_detached(&state) {
            state.window.present();
        }
        let normalized = crate::workspace::normalize(&file);
        let existing = state
            .editors()
            .into_iter()
            .find(|e| e.document().path() == normalized)
            .or_else(|| {
                let target = lemma_core::canonicalize(&file).ok()?;
                state.editors().into_iter().find(|e| {
                    lemma_core::canonicalize(e.document().path()).ok().as_ref() == Some(&target)
                })
            });
        if let Some(editor) = existing {
            state.select_editor(&editor);
            diagnostics_panel::goto_line(&editor, line);
            self.flash_source_line(&editor, line);
            return;
        }
        if !file.is_file() {
            state.toast(&format!("Source file not found: {}", file.display()));
            return;
        }
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            match diagnostics_panel::open_at_line(&state, &file, Some(line)).await {
                Ok(editor) => {
                    if let Some(inner) = weak.upgrade() {
                        inner.flash_source_line(&editor, line);
                    }
                }
                Err(e) => state.toast(&e),
            }
        });
    }

    /// Briefly pulses the 1-based `line` in `editor` with an accent tint that fades out over
    /// [`SOURCE_FLASH_DURATION`] without modifying the buffer or undo stack.
    fn flash_source_line(self: &Rc<Self>, editor: &crate::editor::Editor, line: u32) {
        self.stop_source_flash();
        if !gtk::Settings::default().is_some_and(|s| s.is_gtk_enable_animations()) {
            return;
        }
        let buffer = editor.buffer();
        let last = buffer.line_count().saturating_sub(1);
        let target_line = i32::try_from(line.saturating_sub(1)).map_or(last, |l| l.min(last));
        let Some(line_start) = buffer.iter_at_line(target_line) else {
            return;
        };
        let mut line_end = line_start;
        if !line_end.ends_line() {
            line_end.forward_to_line_end();
        }
        line_end.forward_char();

        let table = buffer.tag_table();
        let tag = table.lookup(SOURCE_FLASH_TAG).unwrap_or_else(|| {
            let tag = gtk::TextTag::new(Some(SOURCE_FLASH_TAG));
            table.add(&tag);
            tag
        });
        let style = adw::StyleManager::default();
        let accent = style.accent_color_rgba();
        let peak = if style.is_dark() { 0.26 } else { 0.20 };
        let initial = gdk::RGBA::new(accent.red(), accent.green(), accent.blue(), peak);
        tag.set_paragraph_background_rgba(Some(&initial));
        buffer.apply_tag(&tag, &line_start, &line_end);

        let started = std::time::Instant::now();
        let weak_inner = Rc::downgrade(self);
        let weak_buf = buffer.downgrade();
        let id = glib::timeout_add_local(Duration::from_millis(16), move || {
            let Some(buffer) = weak_buf.upgrade() else {
                if let Some(inner) = weak_inner.upgrade() {
                    inner.source_flash.take();
                }
                return glib::ControlFlow::Break;
            };
            let elapsed = started.elapsed();
            if elapsed >= SOURCE_FLASH_DURATION {
                if let Some(tag) = buffer.tag_table().lookup(SOURCE_FLASH_TAG) {
                    buffer.remove_tag(&tag, &buffer.start_iter(), &buffer.end_iter());
                }
                if let Some(inner) = weak_inner.upgrade() {
                    inner.source_flash.take();
                }
                return glib::ControlFlow::Break;
            }
            let alpha = if elapsed <= SOURCE_FLASH_HOLD {
                peak
            } else {
                let fade = ((elapsed - SOURCE_FLASH_HOLD).as_secs_f32()
                    / (SOURCE_FLASH_DURATION - SOURCE_FLASH_HOLD).as_secs_f32())
                .clamp(0.0, 1.0);
                let u = 1.0 - fade;
                peak * u * u
            };
            if let Some(tag) = buffer.tag_table().lookup(SOURCE_FLASH_TAG) {
                let color = gdk::RGBA::new(accent.red(), accent.green(), accent.blue(), alpha);
                tag.set_paragraph_background_rgba(Some(&color));
            }
            glib::ControlFlow::Continue
        });
        self.source_flash.replace(Some((buffer.downgrade(), id)));
    }

    fn stop_source_flash(&self) {
        if let Some((weak_buf, id)) = self.source_flash.take() {
            id.remove();
            if let Some(buffer) = weak_buf.upgrade()
                && let Some(tag) = buffer.tag_table().lookup(SOURCE_FLASH_TAG)
            {
                buffer.remove_tag(&tag, &buffer.start_iter(), &buffer.end_iter());
            }
        }
    }

    /// Forward search from the active editor's cursor line.
    fn forward_from_cursor(&self, reveal: Option<Reveal>) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let Some(editor) = state.active_editor() else {
            if reveal.is_some() {
                state.toast("There is no source file open to show in the PDF");
            }
            return;
        };
        // Suppress automatic follow-cursor syncs while the buffer has unsaved edits so typing
        // does not jump to drifted SyncTeX lines.
        if reveal.is_none() && editor.document().is_dirty() {
            return;
        }
        let (line, _) = editor.cursor_position();
        self.forward(editor.document().path(), line, reveal);
    }

    fn handle(self: &Rc<Self>, event: PdfEvent) {
        match event {
            PdfEvent::Opened {
                generation,
                page_sizes,
            } => self.opened(generation, page_sizes),
            PdfEvent::PageSizes {
                generation,
                page_sizes,
            } => self.page_sizes(generation, page_sizes),
            PdfEvent::OpenFailed { generation, error } => self.open_failed(generation, &error),
            PdfEvent::Rendered(rendered) => self.view.add_rendered(rendered),
            PdfEvent::Forward {
                file, line, boxes, ..
            } => self.forward_answer(&file, line, &boxes),
            PdfEvent::Inverse { target } => match target {
                Some(target) => self.show_source(target.file, target.line),
                None => {
                    if let Some(state) = self.state.upgrade() {
                        let missing_synctex = self
                            .shown
                            .borrow()
                            .as_ref()
                            .is_some_and(|(_, pdf)| !has_synctex(pdf));
                        if missing_synctex {
                            state.toast("This PDF has no SyncTeX data; build with F5");
                        } else {
                            state.toast("No source location found at this point");
                        }
                    }
                }
            },
            PdfEvent::Links {
                generation,
                page,
                links,
            } => {
                if let Some(l) = self.links.get() {
                    l.links_arrived(generation, page, links);
                }
            }
            PdfEvent::SearchPage {
                id,
                generation,
                page,
                matches,
            } => {
                if let Some(s) = self.search.get() {
                    s.page_results(id, generation, page, matches);
                }
            }
            PdfEvent::SearchDone { id, generation } => {
                if let Some(s) = self.search.get() {
                    s.search_done(id, generation);
                }
            }
            PdfEvent::Thumbnail(thumbnail) => {
                // The PDF thread took it off its queue: so do the lists here, so that the next
                // change of either list does not ask for it again.
                {
                    let mut wants = self.thumb_wants.borrow_mut();
                    let req = thumbnail.req;
                    wants.0.retain(|r| *r != req);
                    wants.1.retain(|r| *r != req);
                }
                let Some((req, texture, bytes)) = thumbnail_texture(thumbnail) else {
                    return;
                };
                if let Some(l) = self.links.get() {
                    l.thumbnail(req, &texture);
                }
                if let Some(s) = self.strip.get() {
                    s.thumbnail(req, &texture, bytes);
                }
            }
            PdfEvent::Outline { generation, items } => {
                if let Some(s) = self.strip.get() {
                    s.outline(generation, items);
                }
            }
            PdfEvent::PageLabels { generation, labels } => {
                if self.shown.borrow().as_ref().map(|(g, _)| *g) == Some(generation) {
                    self.page_labels.replace((generation, labels.clone()));
                }
                if let Some(s) = self.strip.get() {
                    s.page_labels(generation, labels);
                }
            }
            PdfEvent::PageText {
                generation,
                page,
                text,
            } => {
                if let Some(sel) = self.selection.get() {
                    sel.page_text_arrived(generation, page, Arc::new(text));
                }
            }
            PdfEvent::RenderedCrop(crop) => {
                let Some((req, texture)) = crop_texture(crop) else {
                    return;
                };
                if portal::is_portal_crop_id(req.id) {
                    if let Some(portal) = self.portal.get() {
                        portal.crop_arrived(req, &texture);
                    }
                } else if let Some(links) = self.links.get() {
                    links.crop_arrived(req, &texture);
                }
            }
            PdfEvent::MathIndex { generation, index } => {
                if self.shown.borrow().as_ref().map(|(g, _)| *g) != Some(generation) {
                    return;
                }
                self.math_index
                    .replace(Some((generation, Arc::clone(&index))));
                if let Some(l) = self.links.get() {
                    l.math_index_arrived(generation, Arc::clone(&index));
                }
                if let Some(s) = self.strip.get() {
                    s.math_index(generation, index);
                }
            }
            PdfEvent::ContentMargins { generation, crop } => {
                if self.shown.borrow().as_ref().map(|(g, _)| *g) == Some(generation) {
                    self.view.set_content_crop(crop);
                }
            }
            PdfEvent::Metadata { generation, info } => {
                if self.shown.borrow().as_ref().map(|(g, _)| *g) == Some(generation) {
                    self.metadata.replace(Some((generation, info)));
                }
            }
        }
    }

    fn opened(&self, generation: u64, page_sizes: Vec<(f64, f64)>) {
        let Some(path) = self.take_pending(generation) else {
            return;
        };
        // A newer generation may already be on screen when answers cross; never go back.
        if self
            .shown
            .borrow()
            .as_ref()
            .is_some_and(|(g, _)| *g > generation)
        {
            return;
        }
        tracing::info!(
            "showing {} ({} pages, generation {generation})",
            path.display(),
            page_sizes.len()
        );
        // A rebuild of the PDF shown keeps the place; another document starts afresh.
        let rebuilt = self
            .shown
            .borrow()
            .as_ref()
            .is_some_and(|(_, shown)| *shown == path);
        if let Some(dark) = self.dark_default_override.take() {
            self.dark_overrides
                .borrow_mut()
                .entry(path.clone())
                .or_insert(dark);
        }
        if !rebuilt {
            self.page_labels.replace((0, Vec::new()));
            self.math_index.replace(None);
            self.metadata.replace(None);
        }
        let opened_path = path.clone();
        self.shown.replace(Some((generation, path)));
        if rebuilt {
            self.view.set_document(generation, page_sizes);
        } else {
            self.view.open_document(generation, page_sizes);
        }
        self.stack.set_visible_child_name("pdf");
        let restore = self
            .pending_restore
            .borrow_mut()
            .take()
            .filter(|r| r.path == opened_path);
        if let Some(restore) = &restore {
            if let Some(dark) = restore.dark {
                self.dark_overrides
                    .borrow_mut()
                    .insert(opened_path.clone(), dark);
            }
            self.view.set_trim_margins(restore.trim_margins);
            if let Some(action) = self.trim_margins_action.get() {
                action.set_state(&restore.trim_margins.into());
            }
            match restore.fit {
                Fit::Width => self.view.set_fit_width(),
                Fit::Page => self.view.set_fit_page(),
                Fit::None => {
                    if let Some(zoom) = restore.zoom {
                        self.view.set_zoom(zoom, None);
                    }
                }
            }
            if let Some(anchor) = restore.anchor {
                self.view.set_anchor(anchor);
            }
        }
        self.refresh_dark();
        self.enable_handoff();
        // Hide SyncTeX pill only when viewing a non-build reference PDF that has no SyncTeX file.
        let is_ref_tab = self
            .tabs
            .get()
            .and_then(|t| t.active())
            .is_some_and(|tab| !tab.is_build);
        self.sync_buttons
            .set_visible(!is_ref_tab || has_synctex(&opened_path));
        // M3: the modules follow the new document (after the view, which they read).
        if let Some(l) = self.links.get() {
            l.document_changed(generation, rebuilt);
            if let Some(restore) = &restore {
                l.restore_history(restore.back.clone(), restore.forward.clone());
            }
        }
        if let Some(s) = self.strip.get() {
            s.document_changed(generation, rebuilt);
        }
        if let Some(s) = self.search.get() {
            s.document_changed(generation, rebuilt);
        }
        if let Some(sel) = self.selection.get() {
            sel.document_changed(generation);
        }
        if let Some(portal) = self.portal.get() {
            portal.set_document(generation, self.view.is_dark(), self.view.device_scale());
            if let Some(restore) = restore {
                portal.restore_specs(restore.pinned);
            } else if !rebuilt {
                portal.unpin_all();
            }
        }
        // Load persistent non-destructive highlights/notes for this PDF.
        if let Some(state) = self.state.upgrade() {
            let ann = references::annotations_load(&state, &opened_path);
            self.annotations.replace(ann);
            self.sync_annotations_to_views();
        }
        // Kick off lazy background math theorem/def/eq/bib indexing, margin analysis & metadata.
        self.send(PdfCmd::MathIndex);
        self.send(PdfCmd::Metadata);
        if self.view.is_trim_margins() {
            self.send(PdfCmd::ContentMargins);
        }
    }

    /// The page sizes of `generation` as the PDF thread read them, after a reload that showed with
    /// those of the generation before: the view lays the pages out again (keeping its place) and
    /// the strip sizes its thumbnails.
    fn page_sizes(&self, generation: u64, page_sizes: Vec<(f64, f64)>) {
        if self.shown.borrow().as_ref().map(|(g, _)| *g) != Some(generation) {
            return;
        }
        self.view.set_page_sizes(generation, page_sizes);
        if let Some(s) = self.strip.get() {
            s.page_sizes_changed();
        }
    }

    fn open_failed(&self, generation: u64, error: &str) {
        tracing::warn!("cannot open the PDF of generation {generation}: {error}");
        self.take_pending(generation);
        // The next build opens the file again, even unchanged.
        if self
            .requested
            .borrow()
            .as_ref()
            .is_some_and(|(g, _)| *g == generation)
        {
            self.requested_stamp.set(None);
        }
        if self.shown.borrow().is_none() {
            self.placeholder.set_title("Cannot Show the PDF");
            self.placeholder.set_description(Some(error));
            self.stack.set_visible_child_name("empty");
        } else if let Some(state) = self.state.upgrade() {
            state.toast(&format!("Could not load the new PDF: {error}"));
        }
    }

    /// The answer of the forward search of `file`'s `line`. It goes with the oldest search of
    /// that line waiting, and the searches before it are dropped: the PDF thread answers in
    /// order, so their answers were lost (a restart of the thread after a panic). An answer of a
    /// search no longer waiting (one the queue gave up, past [`MAX_PENDING_FORWARDS`]) is not
    /// shown. Matched by their order alone, an answer lost put every later answer with the
    /// search before it, for good.
    fn forward_answer(&self, file: &Path, line: u32, boxes: &[SyncBox]) {
        let asked = {
            let mut forwards = self.forwards.borrow_mut();
            let Some(at) = forwards
                .iter()
                .position(|f| f.file == file && f.line == line)
            else {
                return;
            };
            forwards.drain(..at);
            forwards.pop_front()
        };
        let Some(asked) = asked else {
            return;
        };
        let shown = self.shown.borrow().as_ref().map(|(_, pdf)| pdf.clone());
        if asked.pdf.is_some() && asked.pdf != shown {
            return;
        }
        let reveal = asked.reveal;
        let Some(first) = boxes.first() else {
            if reveal.is_some()
                && let Some(state) = self.state.upgrade()
            {
                if shown.as_deref().is_some_and(|pdf| !has_synctex(pdf)) {
                    state.toast("This PDF has no SyncTeX data; build with F5");
                } else {
                    state.toast("This line has no position in the PDF");
                }
            }
            return;
        };
        // SyncBox pages are 1-based; highlight the boxes on the first page found.
        let page = first.page;
        let rects: Vec<_> = boxes
            .iter()
            .filter(|b| b.page == page)
            .map(|b| {
                (
                    f64::from(b.h),
                    f64::from(b.v_top),
                    f64::from(b.width),
                    f64::from(b.height),
                )
            })
            .collect();
        let page = page.saturating_sub(1);
        self.view
            .flash_boxes(page, &rects, reveal.unwrap_or(Reveal::IfHidden));
        self.highlighted.replace(
            rects
                .first()
                .map(|rect| (asked.file, asked.line, page, *rect)),
        );
    }

    /// The dark mode of the shown document: its Ctrl+Shift+I choice, else the system style
    /// (when `pdf.dark_invert` is on).
    fn effective_dark(&self) -> bool {
        let shown = self.shown.borrow();
        if let Some((_, path)) = shown.as_ref()
            && let Some(dark) = self.dark_overrides.borrow().get(path)
        {
            return *dark;
        }
        if let Some(dark) = self.dark_default_override.get() {
            return dark;
        }
        self.state
            .upgrade()
            .is_some_and(|s| s.config.pdf.dark_invert)
            && adw::StyleManager::default().is_dark()
    }

    fn refresh_dark(&self) {
        let dark = self.effective_dark();
        self.view.set_dark(dark);
        if let Some(portal) = self.portal.get() {
            portal.set_dark(dark);
        }
        if !self.annotations.borrow().highlights.is_empty() {
            self.sync_annotations_to_views();
        }
        if let Some(action) = self.state.upgrade().and_then(|s| {
            s.window
                .lookup_action("pdf-invert")
                .and_then(|a| a.downcast::<gio::SimpleAction>().ok())
        }) {
            action.set_state(&dark.into());
        }
    }

    fn toggle_dark(&self) {
        let dark = !self.effective_dark();
        match self.shown.borrow().as_ref() {
            Some((_, path)) => {
                self.dark_overrides.borrow_mut().insert(path.clone(), dark);
            }
            None => {
                self.dark_default_override.set(Some(dark));
            }
        }
        self.refresh_dark();
    }

    fn set_spread(&self, two_page: bool, cover_page: bool) {
        if let Some(action) = self.two_page_action.get() {
            action.set_state(&two_page.to_variant());
        }
        if let Some(action) = self.cover_page_action.get() {
            action.set_state(&cover_page.to_variant());
            action.set_enabled(two_page);
        }
        let mode = match (two_page, cover_page) {
            (false, _) => SpreadMode::Single,
            (true, false) => SpreadMode::Facing,
            (true, true) => SpreadMode::FacingCover,
        };
        self.view.set_spread(mode);
    }

    fn set_follow_cursor(&self, on: bool) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        if let Some(action) = self.follow_cursor_action.get() {
            action.set_state(&on.to_variant());
        }
        let saved = state.edit_config_file(|text| {
            lemma_config::set_value(
                text,
                "pdf",
                "follow_cursor",
                lemma_config::ConfigValue::Bool(on),
            )
        });
        if let Err(e) = saved {
            tracing::info!("pdf.follow_cursor not saved: {e}");
            let mut config = (*state.config.get()).clone();
            config.pdf.follow_cursor = on;
            state.set_config(Rc::new(config));
        }
    }

    /// Finds the 0-based page matching `query` case-insensitively against logical PDF page labels
    /// (e.g. `"iv"`, `"A-2"`), checking the strip first and falling back to cached labels.
    fn find_page_by_label(&self, query: &str) -> Option<u32> {
        let query = query.trim();
        if query.is_empty() {
            return None;
        }
        if let Some(page) = self.strip.get().and_then(|s| s.find_page_label(query)) {
            return Some(page);
        }
        let (_, labels) = &*self.page_labels.borrow();
        labels
            .iter()
            .position(|label| label.eq_ignore_ascii_case(query))
            .and_then(|i| u32::try_from(i).ok())
    }

    fn set_building(self: &Rc<Self>, building: bool) {
        self.building.set(building);
        if building {
            self.build_progress.set_visible(true);
            let animations = gtk::Settings::default().is_none_or(|s| s.is_gtk_enable_animations());
            if animations {
                self.build_progress.pulse();
                if self.build_progress.is_mapped() {
                    self.start_build_pulse();
                }
            } else {
                self.stop_build_pulse();
                self.build_progress.set_fraction(1.0);
            }
        } else {
            self.stop_build_pulse();
            self.build_progress.set_visible(false);
        }
    }

    fn start_build_pulse(self: &Rc<Self>) {
        if self.build_pulse_timer.borrow().is_some() {
            return;
        }
        let animations = gtk::Settings::default().is_none_or(|s| s.is_gtk_enable_animations());
        if !animations {
            self.build_progress.set_fraction(1.0);
            return;
        }
        let weak = Rc::downgrade(self);
        let id = glib::timeout_add_local(Duration::from_millis(80), move || {
            let Some(inner) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if !inner.building.get() || !inner.build_progress.is_mapped() {
                inner.build_pulse_timer.take();
                return glib::ControlFlow::Break;
            }
            inner.build_progress.pulse();
            glib::ControlFlow::Continue
        });
        self.build_pulse_timer.replace(Some(id));
    }

    fn stop_build_pulse(&self) {
        if let Some(id) = self.build_pulse_timer.take() {
            id.remove();
        }
    }

    /// Enables the actions that hand the PDF to another application once one is shown.
    fn enable_handoff(&self) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let shown = self.shown.borrow().is_some();
        for name in HANDOFF_ACTIONS {
            if let Some(action) = state
                .window
                .lookup_action(name)
                .and_downcast::<gio::SimpleAction>()
            {
                action.set_enabled(shown);
            }
        }
    }

    /// Hands the PDF shown to another application (or to the test hook), with a toast when it
    /// cannot. Scripted runs start none.
    fn hand_off(&self, handoff: Handoff) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let Some((_, pdf)) = self.shown.borrow().clone() else {
            return;
        };
        if let Some(hook) = self.launch_hook.borrow().as_ref() {
            if !hook(handoff, &pdf) {
                state.toast(handoff.failure());
            }
            return;
        }
        if state.scripted {
            state.toast("Other applications are not started from scripted runs");
            return;
        }
        // The window the view is in (the PDF may have a window of its own).
        let parent = self.view.root().and_downcast::<gtk::Window>();
        let weak = Rc::downgrade(&state);
        glib::spawn_future_local(async move {
            let result = launch(handoff, &pdf, parent.as_ref()).await;
            if let (Err(e), Some(state)) = (result, weak.upgrade())
                && !e.matches(gtk::DialogError::Dismissed)
            {
                state.toast(&format!("{}: {e}", handoff.failure()));
            }
        });
    }

    fn restore_page_entry(&self) {
        let count = self.view.page_count();
        let page = if count == 0 {
            0
        } else {
            self.view.current_page() + 1
        };
        self.toolbar.cached_page.set(Some(page));
        self.toolbar.page.set_text(&page.to_string());
    }

    fn refresh_toolbar(&self) {
        let view = &self.view;
        let count = view.page_count();
        let page = if count == 0 {
            0
        } else {
            view.current_page() + 1
        };
        let zoom = view.zoom();
        let zoom_pct = (zoom * 100.0).round() as i32;
        let page_focused = self.toolbar.page.has_focus()
            || self
                .toolbar
                .page
                .state_flags()
                .contains(gtk::StateFlags::FOCUS_WITHIN);
        if !page_focused && self.toolbar.cached_page.replace(Some(page)) != Some(page) {
            self.toolbar.page.set_text(&page.to_string());
        }
        if self.toolbar.cached_count.replace(Some(count)) != Some(count) {
            self.toolbar.pages.set_text(&format!("/ {count}"));
        }
        if self.toolbar.cached_zoom_pct.replace(Some(zoom_pct)) != Some(zoom_pct) {
            self.toolbar.zoom.set_text(&format!("{zoom_pct}%"));
        }
        let can_zoom_out = zoom > super::geometry::MIN_ZOOM + 1e-6;
        let can_zoom_in = zoom < super::geometry::MAX_ZOOM - 1e-6;
        if let Some(action) = self.zoom_out_action.get()
            && action.is_enabled() != can_zoom_out
        {
            action.set_enabled(can_zoom_out);
        }
        if let Some(action) = self.zoom_in_action.get()
            && action.is_enabled() != can_zoom_in
        {
            action.set_enabled(can_zoom_in);
        }
    }

    /// Follow-cursor mode: forward search after the cursor rests in `editor`'s buffer, while
    /// `pdf.follow_cursor` is on (read at that moment, so a reload of config.toml applies).
    fn follow_cursor(self: &Rc<Self>, buffer: &sourceview5::Buffer) {
        let weak = Rc::downgrade(self);
        buffer.connect_cursor_position_notify(move |buffer| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let active = inner
                .state
                .upgrade()
                .filter(|s| s.config.pdf.follow_cursor)
                .and_then(|s| s.active_editor())
                .is_some_and(|e| e.buffer() == buffer && !e.document().is_dirty());
            if !active {
                return;
            }
            if let Some(timer) = inner.follow_timer.take() {
                timer.remove();
            }
            let weak = Rc::downgrade(&inner);
            let timer = glib::timeout_add_local_once(FOLLOW_DELAY, move || {
                if let Some(inner) = weak.upgrade() {
                    inner.follow_timer.take();
                    inner.forward_from_cursor(None);
                }
            });
            inner.follow_timer.replace(Some(timer));
        });
    }
}

impl PendingRestore {
    fn from_tab(tab: &PdfTabState) -> Self {
        Self {
            path: tab.path.clone(),
            anchor: tab.anchor,
            zoom: Some(tab.zoom),
            fit: tab.fit,
            dark: tab.dark,
            trim_margins: tab.trim_margins,
            back: tab.back.clone(),
            forward: tab.forward.clone(),
            pinned: tab.pinned.clone(),
        }
    }

    fn from_history(path: &Path, place: &PdfReadPlace) -> Self {
        let fit = match place.fit.as_str() {
            "page" => Fit::Page,
            "none" => Fit::None,
            _ => Fit::Width,
        };
        Self {
            path: path.to_path_buf(),
            anchor: Some(Anchor {
                page: place.page,
                frac: place.frac,
                x: place.x,
            }),
            zoom: Some(place.zoom),
            fit,
            dark: place.dark,
            trim_margins: place.trim_margins,
            back: Vec::new(),
            forward: Vec::new(),
            pinned: Vec::new(),
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.save_active_tab_state();
        if let Some(timer) = self.build_pulse_timer.get_mut().take() {
            timer.remove();
        }
        if let Some(timer) = self.follow_timer.get_mut().take() {
            timer.remove();
        }
        if let Some((weak_buf, id)) = self.source_flash.get_mut().take() {
            id.remove();
            if let Some(buffer) = weak_buf.upgrade()
                && let Some(tag) = buffer.tag_table().lookup(SOURCE_FLASH_TAG)
            {
                buffer.remove_tag(&tag, &buffer.start_iter(), &buffer.end_iter());
            }
        }
        self.events.get_mut().take();
        let Some(worker) = self.worker.get_mut().take() else {
            return;
        };
        // Wait for the PDF thread to free its poppler document: when the last window closes the
        // process exits next, and poppler tearing down its global state on that thread while
        // exit() runs crashes (GlobalParams::~GlobalParams). The event channel is unbounded, so
        // the thread never waits on a send meanwhile.
        if !worker.shutdown_and_join(SHUTDOWN_WAIT) {
            tracing::warn!("the PDF thread did not stop within {SHUTDOWN_WAIT:?}");
        }
    }
}

/// True when `pdf` has a `.synctex.gz` or `.synctex` file next to it.
fn has_synctex(pdf: &Path) -> bool {
    pdf.with_extension("synctex.gz").is_file() || pdf.with_extension("synctex").is_file()
}

/// Hands `pdf` to the system: its default application for PDFs, or the file manager with the
/// file selected.
async fn launch(
    handoff: Handoff,
    pdf: &Path,
    parent: Option<&gtk::Window>,
) -> Result<(), glib::Error> {
    let launcher = gtk::FileLauncher::new(Some(&gio::File::for_path(pdf)));
    match handoff {
        Handoff::Open => launcher.launch_future(parent).await,
        // GTK selects the file through the file manager portal or the freedesktop file
        // manager's D-Bus interface (on Windows, through Explorer); macOS has neither, and
        // Finder's `open -R` selects it there.
        Handoff::ShowInFolder if cfg!(target_os = "macos") => {
            let argv = [
                OsStr::new("/usr/bin/open"),
                OsStr::new("-R"),
                pdf.as_os_str(),
            ];
            gio::Subprocess::newv(&argv, gio::SubprocessFlags::NONE)?
                .wait_check_future()
                .await
        }
        Handoff::ShowInFolder => launcher.open_containing_folder_future(parent).await,
    }
}

/// The toolbar's zoom preset popover menu: fit modes and common percentages.
fn zoom_menu() -> gio::Menu {
    let fit = gio::Menu::new();
    fit.append(Some("Fit _Width"), Some("win.pdf-fit-width"));
    fit.append(Some("Fit _Page"), Some("win.pdf-fit-page"));
    let presets = gio::Menu::new();
    for pct in [50i32, 75, 100, 125, 150, 200] {
        let item = gio::MenuItem::new(Some(&format!("{pct}%")), None);
        item.set_action_and_target_value(Some("win.pdf-zoom-set"), Some(&pct.to_variant()));
        presets.append_item(&item);
    }
    let menu = gio::Menu::new();
    menu.append_section(None, &fit);
    menu.append_section(None, &presets);
    menu
}

/// The toolbar's menu: the zoom modes, and the PDF's file. The PDF view's own keys are shown
/// beside their items (they are no accelerators, so the menu cannot find them).
fn toolbar_menu() -> gio::Menu {
    let item = |label: &str, action: &str, key: Option<&str>| {
        let item = gio::MenuItem::new(Some(label), Some(action));
        if let Some(key) = key {
            item.set_attribute_value("accel", Some(&key.to_variant()));
        }
        item
    };
    let zoom = gio::Menu::new();
    zoom.append_item(&item("Fit _Width", "win.pdf-fit-width", Some("<Control>0")));
    zoom.append_item(&item("Fit _Page", "win.pdf-fit-page", None));
    zoom.append_item(&item(
        "_Zoom to 100%",
        "win.pdf-zoom-reset",
        Some("<Control>1"),
    ));
    let layout = gio::Menu::new();
    layout.append_item(&item("Trim _Margins", "win.pdf-trim-margins", None));
    layout.append_item(&item("_Two-Page Spread", "win.pdf-two-page", None));
    layout.append_item(&item("First Page as _Cover", "win.pdf-cover-page", None));
    layout.append_item(&item("_Follow Cursor", "win.pdf-follow-cursor", None));
    let math = gio::Menu::new();
    math.append_item(&item(
        "Jump to _Theorem / Definition…",
        "win.pdf-goto-theorem",
        None,
    ));
    let file = gio::Menu::new();
    file.append_item(&item(
        "Open _Reference PDF…",
        "win.pdf-open-reference",
        None,
    ));
    file.append_item(&item("Open in Separate _Window", "win.pdf-detach", None));
    file.append_item(&item("_Open in Another App", "win.pdf-open-external", None));
    file.append_item(&item("_Show in Files", "win.pdf-show-in-folder", None));
    let menu = gio::Menu::new();
    menu.append_section(None, &zoom);
    menu.append_section(None, &layout);
    menu.append_section(None, &math);
    menu.append_section(None, &file);
    menu
}

fn build_toolbar() -> Toolbar {
    let page = gtk::Entry::builder()
        .width_chars(2)
        .max_width_chars(6)
        .xalign(1.0)
        .tooltip_text("Go to Page (Number or Label)")
        .valign(gtk::Align::Center)
        .build();
    page.update_property(&[gtk::accessible::Property::Label("Page Number")]);
    let pages = gtk::Label::builder()
        .css_classes(["dim-label", "numeric"])
        .build();
    let button = |icon: &str, tooltip: &str, action: &str, a11y: &str| {
        let b = gtk::Button::builder()
            .icon_name(icon)
            .tooltip_text(tooltip)
            .action_name(action)
            .focus_on_click(false)
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        b.update_property(&[gtk::accessible::Property::Label(a11y)]);
        b
    };
    let zoom = gtk::Label::builder()
        .css_classes(["numeric", "zoom-label"])
        .build();
    let zoom_button = gtk::MenuButton::builder()
        .child(&zoom)
        .menu_model(&zoom_menu())
        .always_show_arrow(false)
        .tooltip_text("Zoom Presets")
        .focus_on_click(false)
        .valign(gtk::Align::Center)
        .css_classes(["flat", "lemma-pdf-zoom-menu"])
        .build();
    zoom_button.update_property(&[gtk::accessible::Property::Label("Zoom Level")]);
    let search = gtk::ToggleButton::builder()
        .icon_name("edit-find-symbolic")
        .tooltip_text("Search (Ctrl+F)")
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    search.update_property(&[gtk::accessible::Property::Label("Search in PDF")]);
    let dark = gtk::ToggleButton::builder()
        .icon_name("weather-clear-night-symbolic")
        .tooltip_text("Dark Pages (Ctrl+Shift+I)")
        .action_name("win.pdf-invert")
        .focus_on_click(false)
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    dark.update_property(&[gtk::accessible::Property::Label("Dark Pages")]);
    let more = gtk::MenuButton::builder()
        .icon_name("view-more-symbolic")
        .tooltip_text("PDF Options")
        .menu_model(&toolbar_menu())
        .focus_on_click(false)
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    more.update_property(&[gtk::accessible::Property::Label("PDF Options")]);
    let spacer = gtk::Box::builder().hexpand(true).build();
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    bar.add_css_class("lemma-pdf-toolbar");
    bar.append(&page);
    bar.append(&pages);
    bar.append(&spacer);
    bar.append(&search);
    bar.append(&button(
        "zoom-out-symbolic",
        "Zoom Out (Ctrl+−)",
        "win.pdf-zoom-out",
        "Zoom Out",
    ));
    bar.append(&zoom_button);
    bar.append(&button(
        "zoom-in-symbolic",
        "Zoom In (Ctrl++)",
        "win.pdf-zoom-in",
        "Zoom In",
    ));
    bar.append(&button(
        "zoom-fit-best-symbolic",
        "Fit Width (Ctrl+0)",
        "win.pdf-fit-width",
        "Fit Width",
    ));
    bar.append(&gtk::Separator::new(gtk::Orientation::Vertical));
    bar.append(&dark);
    bar.append(&more);
    Toolbar {
        bar,
        page,
        pages,
        zoom,
        search,
        cached_page: Cell::new(None),
        cached_count: Cell::new(None),
        cached_zoom_pct: Cell::new(None),
    }
}

/// The SyncTeX buttons, a small pill in the top left corner of the view, so that they are found
/// without searching the toolbar (which has no room for their labels in a narrow pane). Their
/// arrows point outwards: Source to the editor on the left, PDF into the view.
fn build_sync_buttons() -> gtk::Box {
    let button = |label: &str, icon: &str, tooltip: &str, action: &str| {
        let image = gtk::Image::from_icon_name(icon);
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let text = gtk::Label::new(Some(label));
        if action == "win.sync-inverse" {
            content.append(&image);
            content.append(&text);
        } else {
            content.append(&text);
            content.append(&image);
        }
        // A click leaves the keyboard focus where it was (in the editor after PDF).
        let button = gtk::Button::builder()
            .child(&content)
            .tooltip_text(tooltip)
            .action_name(action)
            .focus_on_click(false)
            .css_classes(["osd"])
            .build();
        button.update_property(&[gtk::accessible::Property::Label(tooltip)]);
        button
    };
    let buttons = gtk::Box::builder()
        .halign(gtk::Align::Start)
        .valign(gtk::Align::Start)
        .css_classes(["linked", "lemma-pdf-sync"])
        .build();
    buttons.append(&button(
        "Source",
        "go-previous-symbolic",
        "Show This Page in the Source (Ctrl+Click in PDF)",
        "win.sync-inverse",
    ));
    buttons.append(&button(
        "PDF",
        "go-next-symbolic",
        "Show the Cursor in the PDF (Ctrl+Alt+J)",
        "win.sync-forward",
    ));
    buttons
}

/// Called once per window after the layout is built; puts the PDF view into `state.pdf_pane`.
pub fn install(state: &Rc<WindowState>) -> PdfController {
    install_css_once("pdf", CSS);
    let cache_bytes = (state.config.pdf.cache_mib as usize).max(1) << 20;
    let view = PdfView::new(cache_bytes);
    let scroller = gtk::ScrolledWindow::builder()
        .child(&view)
        .hexpand(true)
        .vexpand(true)
        .build();
    let toolbar = build_toolbar();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.add_css_class("lemma-pdf-content");
    content.append(&toolbar.bar);
    // M3 (WP3.0): the strip of thumbnails and bookmarks at the left of the view, and its
    // toggle at the start of the toolbar (see `WindowState::pdf_sidebar`).
    toolbar.bar.prepend(&state.pdf_sidebar.toggle);
    let sync_buttons = build_sync_buttons();
    let build_progress = gtk::ProgressBar::builder()
        .valign(gtk::Align::Start)
        .hexpand(true)
        .can_target(false)
        .visible(false)
        .pulse_step(0.18)
        .css_classes(["osd", "lemma-pdf-build-progress"])
        .build();
    let view_overlay = gtk::Overlay::builder().child(&scroller).build();
    view_overlay.add_overlay(&sync_buttons);
    view_overlay.add_overlay(&build_progress);
    state.pdf_sidebar.split.set_content(Some(&view_overlay));
    content.append(&state.pdf_sidebar.split);
    let build_cta = gtk::Button::builder()
        .label("Build Document")
        .action_name("win.build")
        .halign(gtk::Align::Center)
        .css_classes(["pill", "suggested-action"])
        .build();
    let placeholder = adw::StatusPage::builder()
        .icon_name("view-paged-symbolic")
        .title("No PDF Yet")
        .description("Build with F5 to see the preview here.")
        .child(&build_cta)
        .css_classes(["compact"])
        .build();
    let loading = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .hexpand(true)
        .vexpand(true)
        .build();
    loading.append(
        &adw::Spinner::builder()
            .width_request(32)
            .height_request(32)
            .build(),
    );
    loading.append(
        &gtk::Label::builder()
            .label("Loading PDF…")
            .css_classes(["dim-label"])
            .build(),
    );
    let stack = gtk::Stack::new();
    stack.add_named(&placeholder, Some("empty"));
    stack.add_named(&loading, Some("loading"));
    stack.add_named(&content, Some("pdf"));
    stack.add_css_class("lemma-pdf-stack");
    stack.set_visible_child_name("empty");
    state.pdf_pane.set_child(Some(&stack));

    let (events, receiver) = async_channel::unbounded();
    let inner = Rc::new(Inner {
        state: Rc::downgrade(state),
        view,
        stack,
        placeholder,
        toolbar,
        sync_buttons,
        build_progress,
        building: Cell::new(false),
        build_pulse_timer: RefCell::new(None),
        events: RefCell::new(Some(events)),
        worker: RefCell::new(None),
        last_generation: Cell::new(0),
        pending_opens: RefCell::new(Vec::new()),
        requested: RefCell::new(None),
        requested_stamp: Cell::new(None),
        shown: RefCell::new(None),
        dark_overrides: RefCell::new(HashMap::new()),
        dark_default_override: Cell::new(None),
        forwards: RefCell::new(VecDeque::new()),
        highlighted: RefCell::new(None),
        follow_timer: RefCell::new(None),
        source_flash: RefCell::new(None),
        page_labels: RefCell::new((0, Vec::new())),
        content,
        tabs: OnceCell::new(),
        portal: OnceCell::new(),
        selection: OnceCell::new(),
        zoom_in_action: OnceCell::new(),
        zoom_out_action: OnceCell::new(),
        follow_cursor_action: OnceCell::new(),
        two_page_action: OnceCell::new(),
        cover_page_action: OnceCell::new(),
        trim_margins_action: OnceCell::new(),
        search: OnceCell::new(),
        links: OnceCell::new(),
        strip: OnceCell::new(),
        thumb_wants: RefCell::new((Vec::new(), Vec::new())),
        launch_hook: RefCell::new(None),
        math_index: RefCell::new(None),
        metadata: RefCell::new(None),
        annotations: RefCell::new(PdfAnnotations::default()),
        build_latest: RefCell::new(None),
        pending_restore: RefCell::new(None),
        switching_tab: Cell::new(false),
    });

    // Multi-PDF tab bar (auto-hidden when only the build PDF is open) and Pinned References portal.
    let weak_sel = Rc::downgrade(&inner);
    let weak_close = Rc::downgrade(&inner);
    let weak_open = Rc::downgrade(&inner);
    let pdf_tabs = PdfTabs::new(TabCallbacks {
        on_select: Rc::new(move |id| {
            if let Some(inner) = weak_sel.upgrade() {
                inner.switch_tab(id);
            }
        }),
        on_close: Rc::new(move |id| {
            if let Some(inner) = weak_close.upgrade() {
                inner.close_tab(id);
            }
        }),
        on_open_new: Rc::new(move || {
            if let Some(inner) = weak_open.upgrade()
                && let Some(state) = inner.state.upgrade()
            {
                open_pdf_dialog(&state);
            }
        }),
    });
    inner.content.prepend(pdf_tabs.widget());
    let _ = inner.tabs.set(pdf_tabs);

    let weak_crop = Rc::downgrade(&inner);
    let weak_jump = Rc::downgrade(&inner);
    let weak_cite = Rc::downgrade(&inner);
    let pdf_portal = Portal::new(PortalCallbacks {
        request_crop: Rc::new(move |req| {
            if let Some(inner) = weak_crop.upgrade() {
                inner.send(PdfCmd::RenderCrop(req));
            }
        }),
        on_jump: Rc::new(move |page, y_bp| {
            if let Some(inner) = weak_jump.upgrade() {
                if let Some(links) = inner.links.get() {
                    links.jump(page, Some(y_bp));
                } else {
                    inner.view.scroll_to_point(page, y_bp, links::JUMP_MARGIN);
                }
            }
        }),
        on_cite: Rc::new(move |label| {
            if let Some(inner) = weak_cite.upgrade() {
                inner.cite_label(&label);
            }
        }),
    });
    inner
        .content
        .insert_child_after(pdf_portal.widget(), Some(&inner.toolbar.bar));
    let _ = inner.portal.set(pdf_portal);
    inner.view.set_trim_margins(state.config.pdf.trim_margins);

    let weak = Rc::downgrade(&inner);
    glib::spawn_future_local(async move {
        while let Ok(event) = receiver.recv().await {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            inner.handle(event);
        }
    });

    let weak = Rc::downgrade(&inner);
    inner.view.set_request_handler(move |requests| {
        if let Some(worker) = weak.upgrade().and_then(|i| i.worker.borrow().clone()) {
            worker.send(PdfCmd::Want(requests));
        }
    });
    let weak = Rc::downgrade(&inner);
    inner.view.set_inverse_handler(move |page, x_bp, y_bp| {
        if let Some(inner) = weak.upgrade()
            && inner.shown.borrow().is_some()
        {
            inner.send(PdfCmd::Inverse { page, x_bp, y_bp });
        }
    });
    let weak = Rc::downgrade(&inner);
    inner.view.connect_changed(move |_| {
        if let Some(inner) = weak.upgrade() {
            inner.refresh_toolbar();
        }
    });
    let weak = Rc::downgrade(&inner);
    inner.build_progress.connect_map(move |_| {
        if let Some(inner) = weak.upgrade()
            && inner.building.get()
        {
            inner.start_build_pulse();
        }
    });
    let weak = Rc::downgrade(&inner);
    inner.build_progress.connect_unmap(move |_| {
        if let Some(inner) = weak.upgrade() {
            inner.stop_build_pulse();
        }
    });
    let weak = Rc::downgrade(&inner);
    inner.toolbar.page.connect_activate(move |entry| {
        let Some(inner) = weak.upgrade() else {
            return;
        };
        let count = inner.view.page_count();
        let text = entry.text();
        let trimmed = text.trim();
        let target = match trimmed.parse::<u32>() {
            Ok(page) if (1..=count).contains(&page) => Some(page - 1),
            _ => inner.find_page_by_label(trimmed).filter(|&p| p < count),
        };
        match target {
            Some(page) => inner.view.goto_page(page),
            None => {
                entry.error_bell();
                inner.restore_page_entry();
            }
        }
        inner.view.grab_focus();
    });
    let page_focus = gtk::EventControllerFocus::new();
    let entry_weak = inner.toolbar.page.downgrade();
    let weak_inner = Rc::downgrade(&inner);
    page_focus.connect_enter(move |_| {
        if let Some(inner) = weak_inner.upgrade()
            && let Some(generation) = inner.shown.borrow().as_ref().map(|(g, _)| *g)
            && inner.page_labels.borrow().0 != generation
        {
            inner.send(PdfCmd::PageLabels);
        }
        let entry_weak = entry_weak.clone();
        glib::idle_add_local_once(move || {
            if let Some(entry) = entry_weak.upgrade()
                && (entry.has_focus()
                    || entry.state_flags().contains(gtk::StateFlags::FOCUS_WITHIN))
            {
                entry.select_region(0, -1);
            }
        });
    });
    let weak = Rc::downgrade(&inner);
    page_focus.connect_leave(move |_| {
        if let Some(inner) = weak.upgrade() {
            inner.toolbar.cached_page.set(None);
            inner.restore_page_entry();
            inner.refresh_toolbar();
        }
    });
    inner.toolbar.page.add_controller(page_focus);
    let page_keys = gtk::EventControllerKey::new();
    let weak = Rc::downgrade(&inner);
    page_keys.connect_key_pressed(move |_, key, _, _| {
        if key == gdk::Key::Escape
            && let Some(inner) = weak.upgrade()
        {
            inner.restore_page_entry();
            inner.view.grab_focus();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    inner.toolbar.page.add_controller(page_keys);

    install_actions(state, &inner);
    connect_style(state, &inner);
    // A reload of config.toml: `pdf.dark_invert` applies at once, and `pdf.follow_cursor` is
    // read whenever the cursor moves. `pdf.cache_mib` sizes the cache of windows opened later.
    let weak = Rc::downgrade(&inner);
    state.connect_config_changed(move |state, file| {
        if file == crate::settings::ConfigFile::Config
            && let Some(inner) = weak.upgrade()
        {
            inner.refresh_dark();
            if let Some(action) = inner.follow_cursor_action.get() {
                action.set_state(&state.config.pdf.follow_cursor.into());
            }
        }
    });
    let weak = Rc::downgrade(&inner);
    state.tab_view.connect_page_attached(move |_, page, _| {
        let Some(inner) = weak.upgrade() else {
            return;
        };
        let child = page.child();
        let editor = inner.state.upgrade().and_then(|s| {
            s.editors()
                .into_iter()
                .find(|e| e.widget().upcast_ref::<gtk::Widget>() == &child)
        });
        if let Some(editor) = editor {
            inner.follow_cursor(editor.buffer());
        }
    });
    // A hidden pane gives its textures back, and the PDF thread its SyncTeX scanner (ARCHITECTURE
    // §7). Guarding on `pane.child().is_some()` ensures detaching the PDF onto another monitor
    // (which removes the child before hiding the pane) does NOT wipe the texture cache.
    let weak = Rc::downgrade(&inner);
    state.pdf_pane.connect_visible_notify(move |pane| {
        if !pane.is_visible()
            && pane.child().is_some()
            && let Some(inner) = weak.upgrade()
        {
            inner.view.trim_cache();
            if let Some(strip) = inner.strip.get() {
                strip.trim_cache();
            }
            crate::heap::trim();
            // Unless the PDF went to a window of its own, which hides the pane too (the window
            // is recorded after that).
            let weak = weak.clone();
            glib::idle_add_local_once(move || {
                if let Some(inner) = weak.upgrade()
                    && let Some(state) = inner.state.upgrade()
                    && !state.pdf_pane.is_visible()
                    && !detach::is_detached(&state)
                {
                    inner.trim_worker();
                }
            });
        }
    });
    inner.refresh_toolbar();
    PdfController { inner }
}

fn install_actions(state: &Rc<WindowState>, inner: &Rc<Inner>) {
    let window = &state.window;
    let simple = |name: &str, run: fn(&Rc<Inner>)| {
        let action = gio::SimpleAction::new(name, None);
        let weak = Rc::downgrade(inner);
        action.connect_activate(move |_, _| {
            if let Some(inner) = weak.upgrade() {
                run(&inner);
            }
        });
        window.add_action(&action);
        action
    };
    let _ = inner
        .zoom_in_action
        .set(simple("pdf-zoom-in", |i| i.view.zoom_in()));
    let _ = inner
        .zoom_out_action
        .set(simple("pdf-zoom-out", |i| i.view.zoom_out()));
    simple("pdf-fit-width", |i| i.view.set_fit_width());
    simple("pdf-fit-page", |i| i.view.set_fit_page());
    simple("pdf-zoom-reset", |i| i.view.reset_zoom());
    let zoom_set = gio::SimpleAction::new("pdf-zoom-set", Some(glib::VariantTy::INT32));
    let weak = Rc::downgrade(inner);
    zoom_set.connect_activate(move |_, param| {
        if let Some(inner) = weak.upgrade()
            && let Some(pct) = param.and_then(|v| v.get::<i32>())
        {
            inner.view.set_zoom(f64::from(pct) / 100.0, None);
        }
    });
    window.add_action(&zoom_set);
    simple("sync-forward", |i| {
        i.forward_from_cursor(Some(Reveal::Always))
    });
    simple("sync-inverse", |i| i.inverse_from_view());
    // Until a PDF is shown (`Inner::enable_handoff`).
    simple("pdf-open-external", |i| i.hand_off(Handoff::Open)).set_enabled(false);
    simple("pdf-show-in-folder", |i| i.hand_off(Handoff::ShowInFolder)).set_enabled(false);

    let invert = gio::SimpleAction::new_stateful("pdf-invert", None, &false.into());
    let weak = Rc::downgrade(inner);
    invert.connect_activate(move |_, _| {
        if let Some(inner) = weak.upgrade() {
            inner.toggle_dark();
        }
    });
    window.add_action(&invert);

    let two_page = gio::SimpleAction::new_stateful("pdf-two-page", None, &false.into());
    let weak = Rc::downgrade(inner);
    two_page.connect_activate(move |action, _| {
        if let Some(inner) = weak.upgrade() {
            let on = !action
                .state()
                .and_then(|v| v.get::<bool>())
                .unwrap_or(false);
            let cover = inner
                .cover_page_action
                .get()
                .and_then(|a| a.state())
                .and_then(|v| v.get::<bool>())
                .unwrap_or(false);
            inner.set_spread(on, cover);
        }
    });
    window.add_action(&two_page);
    let _ = inner.two_page_action.set(two_page);
    crate::app::describe_action(
        "win.pdf-two-page",
        "Two-Page PDF Spread",
        crate::app::ShortcutGroup::BuildPdf,
        None,
    );

    let cover_page = gio::SimpleAction::new_stateful("pdf-cover-page", None, &false.into());
    cover_page.set_enabled(false);
    let weak = Rc::downgrade(inner);
    cover_page.connect_activate(move |action, _| {
        if let Some(inner) = weak.upgrade() {
            let two_page = inner
                .two_page_action
                .get()
                .and_then(|a| a.state())
                .and_then(|v| v.get::<bool>())
                .unwrap_or(false);
            if !two_page {
                return;
            }
            let cover = !action
                .state()
                .and_then(|v| v.get::<bool>())
                .unwrap_or(false);
            inner.set_spread(true, cover);
        }
    });
    window.add_action(&cover_page);
    let _ = inner.cover_page_action.set(cover_page);
    crate::app::describe_action(
        "win.pdf-cover-page",
        "First Page as Cover in Spread",
        crate::app::ShortcutGroup::BuildPdf,
        Some("Enable Two-Page Spread first"),
    );

    let follow = gio::SimpleAction::new_stateful(
        "pdf-follow-cursor",
        None,
        &state.config.pdf.follow_cursor.into(),
    );
    let weak = Rc::downgrade(inner);
    follow.connect_activate(move |action, _| {
        if let Some(inner) = weak.upgrade() {
            let on = !action
                .state()
                .and_then(|v| v.get::<bool>())
                .unwrap_or(false);
            inner.set_follow_cursor(on);
        }
    });
    window.add_action(&follow);
    let _ = inner.follow_cursor_action.set(follow);
    crate::app::describe_action(
        "win.pdf-follow-cursor",
        "Follow Cursor in PDF",
        crate::app::ShortcutGroup::BuildPdf,
        None,
    );

    let trim = gio::SimpleAction::new_stateful(
        "pdf-trim-margins",
        None,
        &state.config.pdf.trim_margins.into(),
    );
    let weak = Rc::downgrade(inner);
    trim.connect_activate(move |action, _| {
        if let Some(inner) = weak.upgrade() {
            let on = !action
                .state()
                .and_then(|v| v.get::<bool>())
                .unwrap_or(false);
            inner.set_trim_margins(on);
        }
    });
    window.add_action(&trim);
    let _ = inner.trim_margins_action.set(trim);
    crate::app::describe_action(
        "win.pdf-trim-margins",
        "Trim PDF Margins",
        crate::app::ShortcutGroup::BuildPdf,
        None,
    );

    let open_pdf = gio::SimpleAction::new("pdf-open-reference", None);
    let weak_state = Rc::downgrade(state);
    open_pdf.connect_activate(move |_, _| {
        if let Some(state) = weak_state.upgrade() {
            open_pdf_dialog(&state);
        }
    });
    window.add_action(&open_pdf);
    crate::app::describe_action(
        "win.pdf-open-reference",
        "Read Reference PDF…",
        crate::app::ShortcutGroup::BuildPdf,
        None,
    );

    let goto_thm = gio::SimpleAction::new("pdf-goto-theorem", None);
    let weak_state = Rc::downgrade(state);
    goto_thm.connect_activate(move |_, _| {
        if let Some(state) = weak_state.upgrade() {
            goto_theorem_palette(&state);
        }
    });
    window.add_action(&goto_thm);
    crate::app::describe_action(
        "win.pdf-goto-theorem",
        "Jump to Theorem or Definition in PDF…",
        crate::app::ShortcutGroup::BuildPdf,
        None,
    );

    set_default_accels(state, ACCELS);
}

/// Opens a file chooser for a local PDF and displays it in a reference PDF tab.
pub fn open_pdf_dialog(state: &Rc<WindowState>) {
    if state.scripted {
        return;
    }
    let filters = gio::ListStore::new::<gtk::FileFilter>();
    let pdf = gtk::FileFilter::new();
    pdf.set_name(Some("PDF Documents"));
    pdf.add_pattern("*.pdf");
    filters.append(&pdf);
    let dialog = gtk::FileDialog::builder()
        .title("Open Reference PDF")
        .modal(true)
        .filters(&filters)
        .default_filter(&pdf)
        .initial_folder(&gio::File::for_path(state.workspace.root().path()))
        .build();
    let state_weak = Rc::downgrade(state);
    glib::spawn_future_local(async move {
        let Some(state) = state_weak.upgrade() else {
            return;
        };
        let Ok(file) = dialog.open_future(Some(&state.window)).await else {
            return;
        };
        match file.path() {
            Some(path) => references::open_pdf(&state, &path, None),
            None => state.toast("Only local PDF files can be opened"),
        }
    });
}

/// Opens the command-palette picker over all indexed theorems, definitions, lemmas, equations
/// and bibliography entries in the currently open PDF.
pub fn goto_theorem_palette(state: &Rc<WindowState>) {
    let Some(pdf) = state.pdf.get() else {
        return;
    };
    let Some(index) = pdf.math_index() else {
        if pdf.pdf().is_none() {
            state.toast("Open a PDF first to jump to theorems or definitions");
        } else {
            pdf.send(PdfCmd::MathIndex);
            state.toast("Indexing theorems and definitions… try again in a moment");
        }
        return;
    };
    let items: Rc<Vec<lemma_pdf::MathItem>> = Rc::new(index.items().to_vec());
    if items.is_empty() {
        state.toast("No numbered theorems, definitions or equations found in this PDF");
        return;
    }
    let strip = pdf.strip().cloned();
    let items_filter = Rc::clone(&items);
    let items_choose = Rc::clone(&items);
    let strip_filter = strip.clone();
    Picker::open(
        state,
        PickerSpec {
            kind: "pdf-theorem",
            placeholder: "Jump to theorem, definition, lemma, equation…",
            empty_title: "No Matching Theorem or Definition",
            accessible_label: "Jump to Theorem or Definition in PDF",
            filter: Box::new(move |query| {
                let tokens: Vec<String> = query
                    .split_whitespace()
                    .map(|t| t.to_ascii_lowercase())
                    .collect();
                items_filter
                    .iter()
                    .enumerate()
                    .filter(|(_, item)| {
                        if tokens.is_empty() {
                            return true;
                        }
                        let hay = format!(
                            "{} {} {} {} {}",
                            item.kind.display_name(),
                            item.kind.short_name(),
                            item.title,
                            item.number,
                            item.snippet
                        )
                        .to_ascii_lowercase();
                        tokens.iter().all(|t| hay.contains(t.as_str()))
                    })
                    .take(200)
                    .map(|(idx, item)| {
                        let page_label = strip_filter
                            .as_ref()
                            .map(|s| s.page_label(item.page))
                            .unwrap_or_else(|| (item.page + 1).to_string());
                        PickerRow {
                            key: idx.to_string(),
                            title: item.title.clone(),
                            subtitle: item.snippet.clone(),
                            badge: Some(format!("p. {page_label}")),
                            enabled: true,
                            ..PickerRow::default()
                        }
                    })
                    .collect()
            }),
            choose: Box::new(move |state, row| {
                if let Ok(idx) = row.key.parse::<usize>()
                    && let Some(item) = items_choose.get(idx)
                    && let Some(pdf) = state.pdf.get()
                {
                    if let Some(links) = pdf.links() {
                        links.jump(item.page, Some(item.y_start_bp));
                    } else {
                        pdf.view()
                            .scroll_to_point(item.page, item.y_start_bp, links::JUMP_MARGIN);
                    }
                }
            }),
        },
    );
}

/// Dark mode follows the system style unless the document has its own choice.
fn connect_style(state: &Rc<WindowState>, inner: &Rc<Inner>) {
    let style = adw::StyleManager::default();
    let weak = Rc::downgrade(inner);
    let handler = style.connect_dark_notify(move |_| {
        if let Some(inner) = weak.upgrade() {
            inner.refresh_dark();
        }
    });
    let handler = RefCell::new(Some(handler));
    state.window.connect_destroy(move |_| {
        if let Some(handler) = handler.take() {
            adw::StyleManager::default().disconnect(handler);
        }
    });
    inner.refresh_dark();
}
