//! The PDF pane's strip of thumbnails, bookmarks, math index, and notes.
//!
//! The shell gives the PDF pane a collapsible left strip: `state.pdf_sidebar.split` (an
//! `adw::OverlaySplitView` whose content is the PDF view's scrolled window) and its slot
//! `state.pdf_sidebar.slot`, which [`install`] fills. `win.toggle-pdf-sidebar` (the toolbar's
//! sidebar button) shows and hides it; it starts as `[pdf] thumbnails` says, and follows that
//! key when config.toml changes.
//!
//! An inline switcher at the top picks one of four pages:
//!
//! - **Thumbnails:** a `gtk::ListView` of every page with its label (the PDF's page labels, so
//!   front matter reads `iv`). A thumbnail is rendered only while its row is bound (on screen or
//!   about to be), at its exact width (rounded up to [`WIDTH_STEP`] device pixels), by the PDF
//!   thread between page renders. The thumbnails have their own byte budget,
//!   [`thumbnail_budget`] (an eighth of `[pdf] cache_mib`), **inside** the shared cache: while
//!   the strip is shown the view's page cache gets the rest; when it is hidden the thumbnails are
//!   dropped and the view gets the whole cache back. The bound rows' thumbnails are never evicted
//!   for each other: while they need more than the budget (a HiDPI screen, a small
//!   `cache_mib`), the cache holds just them, as the view's cache does with the pages on screen,
//!   and a row that shows a current thumbnail is never rendered again. A rebuilt PDF keeps the
//!   old thumbnails on screen until the new ones arrive. In dark mode the PDF thread renders the
//!   thumbnails dark ([`ThumbReq::dark`]), so they are drawn as they are, like the view's pages
//!   (a colour matrix costs GTK's cairo renderer a per-pixel pass on every frame the strip
//!   scrolls); after a toggle the other mode's thumbnails stand in, recoloured, until the new
//!   ones arrive.
//! - **Bookmarks:** the PDF's outline (hyperref's bookmarks) as a tree (`gtk::TreeListModel`),
//!   with each entry's page label. It is read when the strip is first shown and after each
//!   rebuild; the entries that were expanded stay expanded (otherwise the PDF's own `/Count`
//!   decides). A rebuild whose outline has the same titles keeps the rows, and its entries take
//!   their new destinations in place.
//! - **Index:** searchable list of indexed theorems, lemmas, definitions, equations, and
//!   bibliography entries (`Arc<lemma_pdf::MathIndex>`), with jump and pin actions.
//! - **Notes:** non-destructive highlights and notes on the current PDF, with jump and delete
//!   actions.
//!
//! The row of the page shown (or of the section the top of the view is in) is selected and kept
//! in view while the PDF scrolls. Selecting a row (click or arrow keys) goes there; a bookmark
//! jump is recorded for Back like a link jump. Nothing is rendered while the strip is hidden.
//!
//! Hooks: [`install`] once per window (after `pdf_controller::install`) fills
//! `state.pdf_sidebar.slot`.

use super::links::JUMP_MARGIN;
use super::page_picture::PagePicture;
use super::pdf_controller::ThumbClient;
use super::pdf_view::PdfView;
use crate::build_ui::install_css_once;
use crate::window::WindowState;
use adw::prelude::*;
use gtk::gdk;
use lemma_pdf::{ByteLru, LinkDest, MathIndex, MathItem, OutlineItem, PdfCmd, ThumbReq};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::sync::Arc;

/// Thumbnails are rendered at widths rounded up to this many device pixels, so resizing the
/// strip re-renders them only every few pixels.
pub const WIDTH_STEP: i32 = 32;

/// The strip's width per page: minimum (logical pixels) and fraction of the PDF pane (titles
/// need more room than thumbnails).
const STRIP_WIDTHS: [(Page, f64, f64); 4] = [
    (Page::Thumbnails, 120.0, 0.25),
    (Page::Bookmarks, 180.0, 0.34),
    (Page::Index, 200.0, 0.36),
    (Page::Notes, 200.0, 0.36),
];

/// The thumbnails' share of a texture budget of `total` bytes (`[pdf] cache_mib`).
pub fn thumbnail_budget(total: usize) -> usize {
    total / 8
}

const CSS: &str = "
.lemma-pdf-strip { background-color: var(--sidebar-bg-color); }
.lemma-pdf-strip .lemma-pdf-strip-switcher { margin: 6px 8px; }
.lemma-pdf-strip .lemma-pdf-strip-switcher button { min-width: 24px; padding-left: 4px; padding-right: 4px; }
.lemma-pdf-strip listview { background: none; }
.lemma-pdf-thumbs > row { padding: 6px 12px 4px 12px; border-radius: 6px; margin: 0 4px; }
.lemma-pdf-thumbs > row:selected { background: none; }
.lemma-pdf-thumbs > row:hover { background-color: alpha(currentColor, 0.05); }
.lemma-pdf-thumbs pagepicture { box-shadow: 0 1px 3px alpha(black, 0.28); }
.lemma-pdf-thumbs pagepicture.dark-pages {
  box-shadow: 0 0 0 1px alpha(white, 0.12), 0 1px 3px alpha(black, 0.28);
}
.lemma-pdf-thumbs > row:selected pagepicture,
.lemma-pdf-thumbs > row:selected pagepicture.dark-pages {
  box-shadow: 0 0 0 2px var(--accent-color), 0 1px 3px alpha(black, 0.28);
}
.lemma-pdf-thumbs .lemma-thumb-label { margin-top: 5px; padding: 0 7px; border-radius: 4px; }
.lemma-pdf-thumbs > row:selected .lemma-thumb-label {
  background-color: var(--accent-bg-color); color: var(--accent-fg-color);
}
.lemma-pdf-bookmarks.navigation-sidebar > row { margin: 0 4px; padding: 0 6px; min-height: 30px; }
.lemma-pdf-bookmarks .lemma-bookmark-page { margin-left: 6px; }
.lemma-pdf-index-search { margin: 0 8px 6px 8px; }
.lemma-pdf-index.navigation-sidebar > row { margin: 0 4px 2px 4px; padding: 5px 6px; border-radius: 6px; }
.lemma-index-kind {
  padding: 1px 5px;
  border-radius: 4px;
  font-size: 0.78em;
  font-weight: 700;
  background-color: color-mix(in srgb, var(--accent-color) 16%, transparent);
  color: var(--accent-color);
}
.lemma-index-title { font-weight: 500; }
.lemma-index-page { margin-left: 4px; }
.lemma-index-pin { min-height: 22px; min-width: 22px; padding: 2px; opacity: 0.65; }
.lemma-pdf-index > row:hover .lemma-index-pin,
.lemma-index-pin:hover,
.lemma-index-pin:focus { opacity: 1.0; }
.lemma-index-snippet { font-size: 0.85em; }
.lemma-pdf-notes.navigation-sidebar > row { margin: 0 4px 4px 4px; padding: 6px 8px; border-radius: 6px; }
.lemma-note-swatch { margin: 2px 0; }
.lemma-note-quote { font-size: 0.9em; }
.lemma-note-body { font-weight: 600; font-style: italic; }
.lemma-note-delete { min-height: 22px; min-width: 22px; padding: 2px; opacity: 0.65; }
.lemma-pdf-notes > row:hover .lemma-note-delete,
.lemma-note-delete:hover,
.lemma-note-delete:focus { opacity: 1.0; }
";

/// The strip's pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Thumbnails,
    Bookmarks,
    Index,
    Notes,
}

impl Page {
    fn name(self) -> &'static str {
        match self {
            Page::Thumbnails => "thumbnails",
            Page::Bookmarks => "bookmarks",
            Page::Index => "index",
            Page::Notes => "notes",
        }
    }
}

/// One highlight or note row shown on the Notes page of the PDF sidebar.
#[derive(Clone, Debug)]
pub struct NoteRow {
    pub id: u64,
    pub page: u32,
    pub y_bp: f64,
    pub color_rgba: (f32, f32, f32, f32),
    pub text: String,
    pub note: String,
}

/// One cached thumbnail of a page.
struct Thumb {
    generation: u64,
    /// The width it was rendered at, in device pixels.
    width: u16,
    /// True when it was rendered dark.
    dark: bool,
    texture: gdk::Texture,
    /// The size of its bitmap.
    bytes: usize,
}

/// What a row's picture shows: the generation, width and mode of its thumbnail.
type Shown = (u64, u16, bool);

/// A bound thumbnail row.
struct Row {
    picture: PagePicture,
    label: gtk::Label,
    /// The thumbnail the picture shows.
    shows: Option<Shown>,
}

impl Row {
    /// Shows `thumb` (or the blank page).
    fn show(&mut self, thumb: Option<&Thumb>) {
        self.picture
            .set_page_texture(thumb.map(|t| &t.texture), thumb.is_some_and(|t| t.dark));
        self.shows = thumb.map(|t| (t.generation, t.width, t.dark));
    }
}

/// A thumbnail the user chose: the page, and the view's scroll position once it got there
/// (`None` while it is going there).
type Chosen = (u32, Option<(f64, f64)>);

/// A bookmark row as tests see it: depth, title and 0-based page.
pub type BookmarkRow = (u32, String, Option<u32>);

/// An outline entry in the bookmark tree. The rows of the tree and the child lists that expanding
/// creates share it, so a rebuild that moves only the destinations updates them all in place.
struct Node {
    title: String,
    dest: RefCell<LinkDest>,
    open: Cell<bool>,
    /// The titles from the root to this entry (identifies it across rebuilds).
    path: Vec<String>,
    children: Vec<Rc<Node>>,
}

/// The strip of one window's PDF pane (registered with the controller).
pub struct Strip {
    state: Weak<WindowState>,
    view: PdfView,
    split: adw::OverlaySplitView,
    stack: adw::ViewStack,
    /// The configured texture budget (the view's cache plus the thumbnails).
    total: usize,
    // thumbnails
    thumbs: gtk::ListView,
    thumbs_model: gtk::StringList,
    thumbs_selection: gtk::SingleSelection,
    /// The bound rows, by page.
    bound: RefCell<HashMap<u32, Row>>,
    /// The thumbnails, within [`thumbnail_budget`] unless the bound rows need more (see
    /// [`Strip::cache_thumbnail`]).
    cache: RefCell<ByteLru<u32, Thumb>>,
    /// The thumbnails that arrived from the PDF thread (tests check that a strip that has all
    /// it needs asks for no more).
    arrived: Cell<usize>,
    generation: Cell<u64>,
    /// The view's dark mode, which the thumbnails follow.
    dark: Cell<bool>,
    sizes: RefCell<Vec<(f64, f64)>>,
    labels: RefCell<Vec<String>>,
    labels_generation: Cell<u64>,
    wants_scheduled: Cell<bool>,
    /// Set while the strip changes a selection itself (following the view).
    syncing: Cell<bool>,
    /// True while the strip is shown (and the view's cache gives the thumbnails their share).
    active: Cell<bool>,
    /// The thumbnail the user chose and the view's scroll position after going there: it stays
    /// selected until the view scrolls (the page the toolbar reports can be the next one when
    /// the view is near the end).
    chosen: Cell<Option<Chosen>>,
    /// Guard against jumping twice when single-clicking an unselected row fires both
    /// `selected-notify` and `activate` in the same event.
    just_selected_thumb: Cell<Option<u32>>,
    just_selected_bookmark: Cell<Option<u32>>,
    just_selected_index: Cell<Option<u32>>,
    just_selected_note: Cell<Option<u32>>,
    // bookmarks
    bookmarks: gtk::ListView,
    bookmarks_stack: gtk::Stack,
    outline_root: gio::ListStore,
    tree: gtk::TreeListModel,
    bookmarks_selection: gtk::SingleSelection,
    outline_generation: Cell<u64>,
    outline_requested: Cell<u64>,
    /// The outline the tree shows, as the PDF thread read it.
    outline_items: RefCell<Vec<OutlineItem>>,
    /// How many times the tree was built (tests check that rebuilds keep it).
    outline_builds: Cell<usize>,
    /// The paths of the expanded entries, kept across rebuilds.
    expanded: RefCell<HashSet<Vec<String>>>,
    /// The page labels of the bound bookmark rows, with their entries.
    bookmark_pages: RefCell<Vec<(glib::WeakRef<gtk::Label>, Rc<Node>)>>,
    /// The outline has been shown once (later loads keep the user's expansions).
    outline_seen: Cell<bool>,
    /// Some entry has children (rows then leave room for the expander arrow).
    nested: Cell<bool>,
    /// Where the tree's rows point, in their order (`None` for a link elsewhere), for
    /// [`Strip::current_bookmark`]; `None` until the rows or their destinations change.
    /// Reading every row from the tree at each scroll step took about 1 ms for 5000 entries
    /// (`gtk_pdf_m3`'s `perf_bookmark_followed_per_scroll_step`).
    row_dests: RefCell<Option<Vec<RowDest>>>,
    // math index
    index_list: gtk::ListView,
    index_stack: gtk::Stack,
    index_search: gtk::SearchEntry,
    index_store: gio::ListStore,
    index_selection: gtk::SingleSelection,
    math_index_generation: Cell<u64>,
    index_requested: Cell<u64>,
    index_seen: Cell<bool>,
    math_index_items: RefCell<Arc<MathIndex>>,
    index_pages: RefCell<Vec<(glib::WeakRef<gtk::Label>, u32)>>,
    on_pin: RefCell<Option<PinFn>>,
    // notes
    notes_list: gtk::ListView,
    notes_stack: gtk::Stack,
    notes_store: gio::ListStore,
    notes_selection: gtk::SingleSelection,
    note_pages: RefCell<Vec<(glib::WeakRef<gtk::Label>, u32)>>,
    on_delete_note: RefCell<Option<DeleteNoteFn>>,
}

/// Callback invoked when the user pins a theorem/definition from the Index tab.
type PinFn = Rc<dyn Fn(super::portal::PinnedSpec)>;
/// Callback invoked when the user deletes a highlight from the Notes tab.
type DeleteNoteFn = Rc<dyn Fn(u64)>;

/// Where a bookmark row points: the 0-based page and the height on it (bp), `None` for a link
/// elsewhere.
type RowDest = Option<(u32, f64)>;

impl Strip {
    fn send(&self, cmd: PdfCmd) {
        if let Some(state) = self.state.upgrade()
            && let Some(pdf) = state.pdf.get()
        {
            pdf.send(cmd);
        }
    }

    fn shown(&self) -> bool {
        self.split.shows_sidebar() && self.view.page_count() > 0
    }

    fn page(&self) -> Page {
        match self.stack.visible_child_name().as_deref() {
            Some("bookmarks") => Page::Bookmarks,
            Some("index") => Page::Index,
            Some("notes") => Page::Notes,
            _ => Page::Thumbnails,
        }
    }

    /// The label of the 0-based `page` (its page label, else its number).
    pub(super) fn page_label(&self, page: u32) -> String {
        self.labels
            .borrow()
            .get(page as usize)
            .cloned()
            .unwrap_or_else(|| (page + 1).to_string())
    }

    /// Finds the 0-based page whose logical page label matches `query` case-insensitively.
    pub(super) fn find_page_label(&self, query: &str) -> Option<u32> {
        let query = query.trim();
        if query.is_empty() {
            return None;
        }
        self.labels
            .borrow()
            .iter()
            .position(|label| label.eq_ignore_ascii_case(query))
            .and_then(|i| u32::try_from(i).ok())
    }

    // ----- showing and hiding -----

    /// The strip was shown or hidden: the thumbnails take their share of the cache, or give it
    /// back with everything they hold.
    fn shown_changed(&self) {
        let shown = self.shown();
        if shown == self.active.get() {
            return;
        }
        self.active.set(shown);
        if shown {
            self.view
                .set_cache_cap(self.total - thumbnail_budget(self.total));
            self.refresh_page();
            self.follow_view();
        } else {
            self.view.set_cache_cap(self.total);
            self.cache.borrow_mut().retain(|_| false);
            for row in self.bound.borrow_mut().values_mut() {
                row.show(None);
            }
            self.set_wants(Vec::new());
        }
    }

    /// Gives the strip the width of its visible page.
    fn fit_width(&self) {
        let page = self.page();
        if let Some(&(_, min, fraction)) = STRIP_WIDTHS.iter().find(|(p, _, _)| *p == page) {
            self.split.set_min_sidebar_width(min);
            self.split.set_sidebar_width_fraction(fraction);
        }
    }

    /// Loads what the visible page needs (thumbnails, or the outline).
    fn refresh_page(&self) {
        if !self.active.get() {
            return;
        }
        let generation = self.generation.get();
        if self.labels_generation.get() != generation {
            self.labels_generation.set(generation);
            self.send(PdfCmd::PageLabels);
        }
        match self.page() {
            Page::Thumbnails => {
                self.restore_textures();
                self.schedule_wants();
            }
            Page::Bookmarks => {
                self.set_wants(Vec::new());
                if self.outline_requested.get() != generation {
                    self.outline_requested.set(generation);
                    if self.outline_generation.get() != generation && !self.outline_seen.get() {
                        self.bookmarks_stack.set_visible_child_name("loading");
                    }
                    self.send(PdfCmd::Outline);
                }
            }
            Page::Index => {
                self.set_wants(Vec::new());
                if generation != 0
                    && self.math_index_generation.get() != generation
                    && self.index_requested.get() != generation
                {
                    self.index_requested.set(generation);
                    if !self.index_seen.get() {
                        self.index_stack.set_visible_child_name("loading");
                    }
                    self.send(PdfCmd::MathIndex);
                }
            }
            Page::Notes => {
                self.set_wants(Vec::new());
            }
        }
        self.follow_view();
    }

    // ----- the document -----

    /// A new generation (or, unless `rebuilt`, another PDF) is shown.
    pub(super) fn document_changed(&self, generation: u64, rebuilt: bool) {
        self.generation.set(generation);
        if !rebuilt {
            self.cache.borrow_mut().retain(|_| false);
            self.expanded.borrow_mut().clear();
            self.outline_seen.set(false);
            self.labels.borrow_mut().clear();
            self.math_index_generation.set(0);
            self.index_seen.set(false);
            self.math_index_items
                .replace(Arc::new(MathIndex::default()));
            self.index_search.set_text("");
            self.syncing.set(true);
            self.index_store.remove_all();
            self.syncing.set(false);
            self.index_stack.set_visible_child_name("loading");
            self.set_notes(Vec::new());
        }
        let n = self.take_sizes();
        self.cache.borrow_mut().retain(|page| (*page as usize) < n);
        // Until the page labels come: the old ones where they still fit, else numbers.
        let labels: Vec<String> = (0..n as u32).map(|p| self.page_label(p)).collect();
        self.set_labels(labels);
        self.labels_generation.set(0);
        self.outline_requested.set(0);
        self.index_requested.set(0);
        if self.active.get() {
            self.refresh_page();
        }
    }

    /// The generation shown has other page sizes than it showed with (a rebuild with as many
    /// pages, `PdfEvent::PageSizes`): the thumbnail rows take them.
    pub(super) fn page_sizes_changed(&self) {
        self.take_sizes();
    }

    /// Takes the view's page sizes for the thumbnail rows; returns how many pages there are.
    fn take_sizes(&self) -> usize {
        let sizes = self
            .view
            .layout()
            .map_or(Vec::new(), |layout| layout.sizes().to_vec());
        for (page, row) in self.bound.borrow().iter() {
            if let Some(size) = sizes.get(*page as usize) {
                row.picture.set_page_size(*size);
            }
        }
        let n = sizes.len();
        self.sizes.replace(sizes);
        n
    }

    /// Replaces the page labels shown (updating bound rows in place when the page count is
    /// unchanged, instead of splicing all N rows).
    fn set_labels(&self, labels: Vec<String>) {
        if *self.labels.borrow() == labels && self.thumbs_model.n_items() as usize == labels.len() {
            return;
        }
        let same_count = self.thumbs_model.n_items() as usize == labels.len();
        self.labels.replace(labels);
        if same_count {
            for (&page, row) in self.bound.borrow().iter() {
                let text = self.page_label(page);
                row.label.set_text(&text);
                row.picture
                    .update_property(&[gtk::accessible::Property::Label(&format!("Page {text}"))]);
            }
            return;
        }
        let labels = self.labels.borrow();
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        self.syncing.set(true);
        self.thumbs_model
            .splice(0, self.thumbs_model.n_items(), &refs);
        self.syncing.set(false);
        drop(labels);
        self.follow_view();
    }

    /// The page labels of `generation` (`PdfEvent::PageLabels`).
    pub(super) fn page_labels(&self, generation: u64, labels: Vec<String>) {
        if generation != self.generation.get() || labels.len() != self.sizes.borrow().len() {
            return;
        }
        self.set_labels(labels);
        // The bookmark, index, and note rows show page labels too.
        self.refresh_bookmark_rows();
        self.refresh_index_rows();
        self.refresh_note_rows();
    }

    // ----- thumbnails -----

    fn bind_thumbnail(&self, page: u32, picture: &PagePicture, label: &gtk::Label) {
        if let Some(size) = self.sizes.borrow().get(page as usize) {
            picture.set_page_size(*size);
        }
        picture.set_dark(self.dark.get());
        let text = self.page_label(page);
        label.set_text(&text);
        let mut row = Row {
            picture: picture.clone(),
            label: label.clone(),
            shows: None,
        };
        row.show(self.cache.borrow_mut().get(&page));
        picture.update_property(&[gtk::accessible::Property::Label(&format!("Page {text}"))]);
        self.bound.borrow_mut().insert(page, row);
        self.schedule_wants();
    }

    fn unbind_thumbnail(&self, page: u32, picture: &PagePicture) {
        let mut bound = self.bound.borrow_mut();
        if bound.get(&page).is_some_and(|row| row.picture == *picture) {
            bound.remove(&page);
        }
        picture.set_texture(None);
        drop(bound);
        self.schedule_wants();
    }

    /// Gives the bound rows the textures the cache has (after the strip was hidden).
    fn restore_textures(&self) {
        let mut cache = self.cache.borrow_mut();
        for (page, row) in self.bound.borrow_mut().iter_mut() {
            if row.shows.is_none()
                && let Some(t) = cache.get(page)
            {
                row.show(Some(t));
            }
        }
    }

    /// Drops cached thumbnails that are not bound to a visible row.
    pub(super) fn trim_cache(&self) {
        let bound = self.bound.borrow();
        self.cache
            .borrow_mut()
            .retain(|page| bound.contains_key(page));
    }

    /// Recomputes the thumbnail requests at the next idle.
    fn schedule_wants(&self) {
        if self.wants_scheduled.replace(true) {
            return;
        }
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let weak = Rc::downgrade(&state);
        glib::idle_add_local_once(move || {
            if let Some(strip) = weak.upgrade().and_then(|s| s.pdf.get()?.strip().cloned()) {
                strip.wants_scheduled.set(false);
                strip.update_wants();
            }
        });
    }

    /// The thumbnails the bound rows lack (none while the thumbnails are not shown), nearest
    /// the page shown first. A row whose picture shows a thumbnail of the current generation
    /// in the view's mode, at least as wide as the row needs, lacks nothing.
    fn update_wants(&self) {
        if !self.active.get() || self.page() != Page::Thumbnails || !self.thumbs.is_mapped() {
            self.set_wants(Vec::new());
            return;
        }
        let generation = self.generation.get();
        let dark = self.dark.get();
        let scale = super::surface_scale(&self.thumbs);
        let current = self.view.current_page();
        let mut wants: Vec<ThumbReq> = self
            .bound
            .borrow()
            .iter()
            .filter_map(|(&page, row)| {
                let width = render_width(row.picture.width(), scale)?;
                let have = row
                    .shows
                    .is_some_and(|(g, w, d)| g == generation && w >= width && d == dark);
                (!have).then_some(ThumbReq {
                    generation,
                    page,
                    width,
                    dark,
                })
            })
            .collect();
        wants.sort_by_key(|r| (r.page.abs_diff(current), r.page));
        self.set_wants(wants);
    }

    fn set_wants(&self, wants: Vec<ThumbReq>) {
        if let Some(state) = self.state.upgrade()
            && let Some(pdf) = state.pdf.get()
        {
            pdf.set_thumbnail_wants(ThumbClient::Strip, wants);
        }
    }

    /// A page rendered for a thumbnail request (`PdfEvent::Thumbnail`).
    pub(super) fn thumbnail(&self, req: ThumbReq, texture: &gdk::Texture, bytes: usize) {
        self.arrived.set(self.arrived.get() + 1);
        // Of the shown generation and in the view's mode only: a thumbnail asked for before a
        // toggle leaves the row its stand-in until the new one arrives.
        if req.generation != self.generation.get()
            || req.dark != self.dark.get()
            || !self.active.get()
        {
            return;
        }
        // Only for a row that wants it (the link preview's pages come here too).
        let Some(picture) = self
            .bound
            .borrow()
            .get(&req.page)
            .map(|r| r.picture.clone())
        else {
            return;
        };
        let scale = super::surface_scale(&self.thumbs);
        if render_width(picture.width(), scale) != Some(req.width) {
            return;
        }
        let thumb = Thumb {
            generation: req.generation,
            width: req.width,
            dark: req.dark,
            texture: texture.clone(),
            bytes,
        };
        if let Some(row) = self.bound.borrow_mut().get_mut(&req.page) {
            row.show(Some(&thumb));
        }
        self.cache_thumbnail(req.page, thumb);
    }

    /// Caches `thumb`, the thumbnail of the bound row of `page`. The other bound rows'
    /// thumbnails are never evicted for it: while the bound rows need more than the budget, the
    /// cache grows to hold them (like the view's `TextureCache::insert_keeping`), so the rows do
    /// not take turns pushing each other out and asking again. Other thumbnails go first, the
    /// least recently used first, and the cache shrinks back to the budget as rows unbind.
    fn cache_thumbnail(&self, page: u32, thumb: Thumb) {
        let bytes = thumb.bytes;
        let mut cache = self.cache.borrow_mut();
        let mut needed = bytes;
        for other in self.bound.borrow().keys().filter(|p| **p != page) {
            // Also makes them the most recently used, so the others are evicted first.
            if let Some(t) = cache.get(other) {
                needed += t.bytes;
            }
        }
        cache.set_cap(thumbnail_budget(self.total).max(needed));
        cache.insert(page, thumb, bytes);
    }

    /// The view's dark mode changed: the pictures show their thumbnails recoloured until the
    /// ones of the new mode arrive.
    fn dark_changed(&self, dark: bool) {
        if self.dark.replace(dark) == dark {
            return;
        }
        for row in self.bound.borrow().values() {
            row.picture.set_dark(dark);
        }
        self.schedule_wants();
    }

    // ----- bookmarks -----

    /// The outline of `generation` (`PdfEvent::Outline`).
    ///
    /// A rebuild usually leaves the titles as they are, and at most moves where the entries point
    /// (text added on a page moves the sections after it): then the rows stay, with their
    /// expansion and selection, and their entries take the new destinations. Replacing every row
    /// cost 50–80 ms of the main thread for 500 entries. Other outlines are built anew.
    pub(super) fn outline(&self, generation: u64, items: Vec<OutlineItem>) {
        if generation != self.generation.get() {
            return;
        }
        if self.outline_seen.get() && same_titles(&self.outline_items.borrow(), &items) {
            self.outline_generation.set(generation);
            if *self.outline_items.borrow() != items {
                set_destinations(&self.root_nodes(), &items);
                self.outline_items.replace(items);
                self.row_dests.replace(None);
                self.refresh_bookmark_rows();
            }
            self.follow_view();
            return;
        }
        // Remember what is expanded now.
        if self.outline_seen.get() {
            let mut expanded = HashSet::new();
            for i in 0..self.tree.n_items() {
                if let Some(row) = self.tree.row(i)
                    && row.is_expanded()
                    && let Some(node) = row_node(&row)
                {
                    expanded.insert(node.path.clone());
                }
            }
            self.expanded.replace(expanded);
        }
        let first = !self.outline_seen.replace(true);
        self.outline_generation.set(generation);
        let nodes = build_nodes(&items, &[]);
        self.outline_items.replace(items);
        self.outline_builds.set(self.outline_builds.get() + 1);
        self.nested
            .set(nodes.iter().any(|n| !n.children.is_empty()));
        self.syncing.set(true);
        let rows: Vec<glib::BoxedAnyObject> = nodes
            .iter()
            .map(|node| glib::BoxedAnyObject::new(node.clone()))
            .collect();
        self.outline_root
            .splice(0, self.outline_root.n_items(), &rows);
        // Expand top-down (expanding inserts the children after the row).
        let expanded = self.expanded.borrow().clone();
        let mut i = 0;
        while i < self.tree.n_items() {
            if let Some(row) = self.tree.row(i)
                && let Some(node) = row_node(&row)
                && !node.children.is_empty()
            {
                let open = if first {
                    node.open.get()
                } else {
                    expanded.contains(&node.path)
                };
                if open {
                    row.set_expanded(true);
                }
            }
            i += 1;
        }
        self.syncing.set(false);
        self.bookmarks_stack
            .set_visible_child_name(if nodes.is_empty() { "empty" } else { "list" });
        self.follow_view();
    }

    /// Updates the page labels of the bound bookmark rows (re-binding them would collapse
    /// the tree).
    fn refresh_bookmark_rows(&self) {
        let mut rows = self.bookmark_pages.borrow_mut();
        rows.retain(|(label, _)| label.upgrade().is_some());
        for (label, node) in rows.iter() {
            if let Some(label) = label.upgrade() {
                label.set_text(&self.bookmark_page(&node.dest.borrow()));
            }
        }
    }

    /// The page label a bookmark row shows for `dest` (none for a link elsewhere).
    fn bookmark_page(&self, dest: &LinkDest) -> String {
        match dest {
            LinkDest::Page { page, .. } => self.page_label(*page),
            _ => String::new(),
        }
    }

    /// The entries of the tree's top level.
    fn root_nodes(&self) -> Vec<Rc<Node>> {
        (0..self.outline_root.n_items())
            .filter_map(|i| {
                let item = self
                    .outline_root
                    .item(i)?
                    .downcast::<glib::BoxedAnyObject>()
                    .ok()?;
                let node = item.try_borrow::<Rc<Node>>().ok()?.clone();
                Some(node)
            })
            .collect()
    }

    // ----- math index -----

    /// The indexed theorems, definitions, equations and bibliography entries of `generation`
    /// (`PdfEvent::MathIndex`).
    pub(super) fn math_index(&self, generation: u64, index: Arc<MathIndex>) {
        if generation != self.generation.get() {
            return;
        }
        self.math_index_generation.set(generation);
        self.index_seen.set(true);
        self.math_index_items.replace(index);
        self.rebuild_index_list();
    }

    /// Registers the handler called when the user pins an item from the Index page.
    pub(super) fn set_pin_handler(&self, f: impl Fn(super::portal::PinnedSpec) + 'static) {
        *self.on_pin.borrow_mut() = Some(Rc::new(f));
    }

    fn rebuild_index_list(&self) {
        let index = self.math_index_items.borrow();
        let query = self.index_search.text();
        let tokens: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let rows: Vec<glib::BoxedAnyObject> = index
            .items()
            .iter()
            .filter(|item| matches_index_query(item, &tokens))
            .map(|item| glib::BoxedAnyObject::new(Rc::new(item.clone())))
            .collect();
        let total = index.items().len();
        drop(index);
        self.syncing.set(true);
        self.index_store
            .splice(0, self.index_store.n_items(), &rows);
        self.syncing.set(false);
        let page = if total == 0 {
            if self.index_seen.get() {
                "empty"
            } else {
                "loading"
            }
        } else if rows.is_empty() {
            "no-matches"
        } else {
            "list"
        };
        self.index_stack.set_visible_child_name(page);
    }

    fn refresh_index_rows(&self) {
        let mut rows = self.index_pages.borrow_mut();
        rows.retain(|(label, _)| label.upgrade().is_some());
        for (label, page) in rows.iter() {
            if let Some(label) = label.upgrade() {
                label.set_text(&self.page_label(*page));
            }
        }
    }

    fn index_item_at(&self, pos: u32) -> Option<Rc<MathItem>> {
        let item = self
            .index_store
            .item(pos)?
            .downcast::<glib::BoxedAnyObject>()
            .ok()?;
        let math_item = item.try_borrow::<Rc<MathItem>>().ok()?.clone();
        Some(math_item)
    }

    fn index_selected(&self, pos: u32) {
        if self.syncing.get() {
            return;
        }
        let Some(item) = self.index_item_at(pos) else {
            return;
        };
        self.jump_to(item.page, Some(item.y_start_bp));
    }

    fn pin_math_item(&self, item: &MathItem) {
        if let Some(handler) = self.on_pin.borrow().as_ref().cloned() {
            handler(super::portal::PinnedSpec {
                page: item.page,
                page_label: self.page_label(item.page),
                label: item.title.clone(),
                region_bp: item.bbox_bp,
            });
        }
    }

    // ----- notes -----

    /// Replaces the highlights and notes shown on the Notes page.
    pub(super) fn set_notes(&self, notes: Vec<NoteRow>) {
        let rows: Vec<glib::BoxedAnyObject> = notes
            .into_iter()
            .map(|row| glib::BoxedAnyObject::new(Rc::new(row)))
            .collect();
        let empty = rows.is_empty();
        self.syncing.set(true);
        self.notes_store
            .splice(0, self.notes_store.n_items(), &rows);
        self.syncing.set(false);
        self.notes_stack
            .set_visible_child_name(if empty { "empty" } else { "list" });
    }

    /// Registers the handler called when the user deletes a highlight/note row by ID.
    pub(super) fn set_delete_note_handler(&self, f: impl Fn(u64) + 'static) {
        *self.on_delete_note.borrow_mut() = Some(Rc::new(f));
    }

    fn refresh_note_rows(&self) {
        let mut rows = self.note_pages.borrow_mut();
        rows.retain(|(label, _)| label.upgrade().is_some());
        for (label, page) in rows.iter() {
            if let Some(label) = label.upgrade() {
                label.set_text(&format!("p. {}", self.page_label(*page)));
            }
        }
    }

    fn note_at(&self, pos: u32) -> Option<Rc<NoteRow>> {
        let item = self
            .notes_store
            .item(pos)?
            .downcast::<glib::BoxedAnyObject>()
            .ok()?;
        let row = item.try_borrow::<Rc<NoteRow>>().ok()?.clone();
        Some(row)
    }

    fn note_selected(&self, pos: u32) {
        if self.syncing.get() {
            return;
        }
        let Some(row) = self.note_at(pos) else {
            return;
        };
        self.jump_to(row.page, Some(row.y_bp));
    }

    fn delete_note(&self, id: u64) {
        if let Some(handler) = self.on_delete_note.borrow().as_ref().cloned() {
            handler(id);
        }
    }

    // ----- following the view -----

    /// Selects the row of the page shown (and of the section the view is in) and keeps it in
    /// view.
    fn follow_view(&self) {
        if !self.active.get() || self.view.page_count() == 0 {
            return;
        }
        let mut page = self.view.current_page();
        match self.chosen.get() {
            Some((chosen, None)) => page = chosen,
            Some((chosen, Some(scroll))) if scroll == self.view.scroll_position() => page = chosen,
            Some(_) => self.chosen.set(None),
            None => {}
        }
        if page < self.thumbs_model.n_items() && self.thumbs_selection.selected() != page {
            self.syncing.set(true);
            self.thumbs_selection.select_item(page, true);
            self.syncing.set(false);
            if self.page() == Page::Thumbnails && self.thumbs.is_mapped() {
                self.thumbs
                    .scroll_to(page, gtk::ListScrollFlags::NONE, None);
            }
        }
        if self.page() == Page::Bookmarks {
            // Above the first entry (the title page), nothing is selected.
            let row = self
                .current_bookmark()
                .unwrap_or(gtk::INVALID_LIST_POSITION);
            if self.bookmarks_selection.selected() != row {
                self.syncing.set(true);
                self.bookmarks_selection.set_selected(row);
                self.syncing.set(false);
                if row != gtk::INVALID_LIST_POSITION && self.bookmarks.is_mapped() {
                    self.bookmarks
                        .scroll_to(row, gtk::ListScrollFlags::NONE, None);
                }
            }
        }
    }

    /// The last visible bookmark row whose destination is in the upper third of the view or
    /// above it (at least the margin a jump leaves).
    fn current_bookmark(&self) -> Option<u32> {
        let anchor = self.view.anchor()?;
        let (_, ph) = self.view.page_size(anchor.page)?;
        let zoom = self.view.zoom().max(0.01);
        let reach = (f64::from(self.view.height()) / 3.0).max(JUMP_MARGIN + 8.0);
        let here = (anchor.page, anchor.frac * ph + reach / zoom);
        let mut dests = self.row_dests.borrow_mut();
        let dests = dests.get_or_insert_with(|| {
            (0..self.tree.n_items())
                .map(|i| {
                    let node = self.tree.row(i).and_then(|r| row_node(&r))?;
                    let LinkDest::Page { page, y_bp } = *node.dest.borrow() else {
                        return None;
                    };
                    Some((page, y_bp.unwrap_or(0.0)))
                })
                .collect()
        });
        let best = dests.iter().rposition(|at| {
            at.is_some_and(|(page, y)| page < here.0 || (page == here.0 && y <= here.1))
        })?;
        u32::try_from(best).ok()
    }

    /// The user selected or activated thumbnail `page`.
    fn thumbnail_selected(&self, page: u32, force_scroll: bool) {
        if self.syncing.get() || page >= self.view.page_count() {
            return;
        }
        self.chosen.set(Some((page, None)));
        if force_scroll || self.view.anchor().is_none_or(|a| a.page != page) {
            self.view.goto_page(page);
        }
        self.chosen
            .set(Some((page, Some(self.view.scroll_position()))));
        self.follow_view();
    }

    /// Jumps the PDF view to `(page, y_bp)` via the link controller (recording Back history),
    /// falling back to `view.goto_page` if unavailable.
    fn jump_to(&self, page: u32, y_bp: Option<f64>) {
        if let Some(state) = self.state.upgrade()
            && let Some(links) = state.pdf.get().and_then(|p| p.links().cloned())
        {
            links.jump(page, y_bp);
        } else {
            self.view.goto_page(page);
        }
    }

    /// The user selected bookmark row `row`.
    fn bookmark_selected(&self, row: u32) {
        if self.syncing.get() {
            return;
        }
        let Some(node) = self.tree.row(row).and_then(|r| row_node(&r)) else {
            return;
        };
        let LinkDest::Page { page, y_bp } = *node.dest.borrow() else {
            return;
        };
        self.jump_to(page, y_bp);
    }
}

/// The width to render a thumbnail `width` logical pixels wide at, in device pixels (rounded up
/// to [`WIDTH_STEP`]); `None` before the row has a width.
fn render_width(width: i32, scale: f64) -> Option<u16> {
    if width <= 0 {
        return None;
    }
    let px = (f64::from(width) * scale.max(1.0)).ceil() as i32;
    let stepped = (px + WIDTH_STEP - 1) / WIDTH_STEP * WIDTH_STEP;
    u16::try_from(stepped.clamp(WIDTH_STEP, 2048)).ok()
}

fn build_nodes(items: &[OutlineItem], parent: &[String]) -> Vec<Rc<Node>> {
    items
        .iter()
        .map(|item| {
            let mut path = parent.to_vec();
            path.push(item.title.clone());
            let children = build_nodes(&item.children, &path);
            Rc::new(Node {
                title: item.title.clone(),
                dest: RefCell::new(item.dest.clone()),
                open: Cell::new(item.open),
                path,
                children,
            })
        })
        .collect()
}

/// True when `a` and `b` are trees of the same titles (whatever their destinations).
fn same_titles(a: &[OutlineItem], b: &[OutlineItem]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(a, b)| a.title == b.title && same_titles(&a.children, &b.children))
}

/// Gives `nodes`, built from an outline with the same titles as `items`, the destinations and
/// `/Count` signs of `items`.
fn set_destinations(nodes: &[Rc<Node>], items: &[OutlineItem]) {
    for (node, item) in nodes.iter().zip(items) {
        node.dest.replace(item.dest.clone());
        node.open.set(item.open);
        set_destinations(&node.children, &item.children);
    }
}

fn row_node(row: &gtk::TreeListRow) -> Option<Rc<Node>> {
    let item = row.item()?.downcast::<glib::BoxedAnyObject>().ok()?;
    let node = item.try_borrow::<Rc<Node>>().ok()?.clone();
    Some(node)
}

fn strip_of(state: &WindowState) -> Option<Rc<Strip>> {
    state.pdf.get()?.strip().cloned()
}

/// A small icon, title and caption (a status page is too big for the strip).
fn placeholder(icon: &str, title: &str, subtitle: &str) -> gtk::Box {
    let empty = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .valign(gtk::Align::Center)
        .margin_start(12)
        .margin_end(12)
        .css_classes(["dim-label"])
        .build();
    empty.append(&gtk::Image::builder().icon_name(icon).pixel_size(32).build());
    empty.append(
        &gtk::Label::builder()
            .label(title)
            .wrap(true)
            .justify(gtk::Justification::Center)
            .css_classes(["caption-heading"])
            .build(),
    );
    empty.append(
        &gtk::Label::builder()
            .label(subtitle)
            .wrap(true)
            .justify(gtk::Justification::Center)
            .css_classes(["caption"])
            .build(),
    );
    empty
}

fn thumbnails_list(strip: &Weak<Strip>) -> (gtk::ListView, gtk::StringList, gtk::SingleSelection) {
    let model = gtk::StringList::new(&[]);
    let selection = gtk::SingleSelection::builder()
        .model(&model)
        .autoselect(false)
        .can_unselect(true)
        .build();
    let factory = gtk::SignalListItemFactory::new();
    let weak = strip.clone();
    factory.connect_setup(move |_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let picture = PagePicture::new();
        picture.set_halign(gtk::Align::Fill);
        let weak = weak.clone();
        picture.connect_resized(move |_| {
            if let Some(strip) = weak.upgrade() {
                strip.schedule_wants();
            }
        });
        let label = gtk::Label::builder()
            .halign(gtk::Align::Center)
            .css_classes(["caption", "numeric", "lemma-thumb-label"])
            .build();
        let row = gtk::Box::new(gtk::Orientation::Vertical, 0);
        row.append(&picture);
        row.append(&label);
        item.set_child(Some(&row));
    });
    let weak = strip.clone();
    factory.connect_bind(move |_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let (Some(strip), Some((picture, label))) = (weak.upgrade(), row_widgets(item)) else {
            return;
        };
        strip.bind_thumbnail(item.position(), &picture, &label);
    });
    let weak = strip.clone();
    factory.connect_unbind(move |_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let (Some(strip), Some((picture, _))) = (weak.upgrade(), row_widgets(item)) else {
            return;
        };
        strip.unbind_thumbnail(item.position(), &picture);
    });
    let list = gtk::ListView::builder()
        .model(&selection)
        .factory(&factory)
        .single_click_activate(true)
        .css_classes(["lemma-pdf-thumbs"])
        .build();
    list.update_property(&[gtk::accessible::Property::Label("Page Thumbnails")]);
    (list, model, selection)
}

/// The picture and label of a thumbnail row.
fn row_widgets(item: &gtk::ListItem) -> Option<(PagePicture, gtk::Label)> {
    let row = item.child()?;
    let picture = row.first_child()?.downcast::<PagePicture>().ok()?;
    let label = picture.next_sibling()?.downcast::<gtk::Label>().ok()?;
    Some((picture, label))
}

fn bookmarks_list(
    strip: &Weak<Strip>,
) -> (
    gtk::ListView,
    gio::ListStore,
    gtk::TreeListModel,
    gtk::SingleSelection,
) {
    let root = gio::ListStore::new::<glib::BoxedAnyObject>();
    let tree = gtk::TreeListModel::new(root.clone(), false, false, |item| {
        let node = item
            .downcast_ref::<glib::BoxedAnyObject>()?
            .try_borrow::<Rc<Node>>()
            .ok()?
            .clone();
        if node.children.is_empty() {
            return None;
        }
        let store = gio::ListStore::new::<glib::BoxedAnyObject>();
        for child in &node.children {
            store.append(&glib::BoxedAnyObject::new(child.clone()));
        }
        Some(store.upcast())
    });
    let selection = gtk::SingleSelection::builder()
        .model(&tree)
        .autoselect(false)
        .can_unselect(true)
        .build();
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let title = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        let page = gtk::Label::builder()
            .xalign(1.0)
            .css_classes(["dim-label", "caption", "numeric", "lemma-bookmark-page"])
            .build();
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        row.append(&title);
        row.append(&page);
        let expander = gtk::TreeExpander::builder()
            .child(&row)
            .indent_for_icon(true)
            .build();
        item.set_child(Some(&expander));
    });
    let weak = strip.clone();
    factory.connect_bind(move |_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(expander) = item.child().and_downcast::<gtk::TreeExpander>() else {
            return;
        };
        let row = item.item().and_downcast::<gtk::TreeListRow>();
        expander.set_list_row(row.as_ref());
        // Flat outlines need no room for expander arrows.
        expander.set_indent_for_icon(weak.upgrade().is_none_or(|s| s.nested.get()));
        let Some(node) = row.as_ref().and_then(row_node) else {
            return;
        };
        let Some(box_) = expander.child() else {
            return;
        };
        let (Some(title), Some(page)) = (
            box_.first_child().and_downcast::<gtk::Label>(),
            box_.last_child().and_downcast::<gtk::Label>(),
        ) else {
            return;
        };
        title.set_text(&node.title);
        title.set_tooltip_text(Some(&node.title));
        let label = match weak.upgrade() {
            Some(strip) => {
                // Its page label follows the page labels and the entry's destination.
                let mut rows = strip.bookmark_pages.borrow_mut();
                rows.retain(|(l, _)| l.upgrade().is_some_and(|l| l != page));
                rows.push((page.downgrade(), node.clone()));
                strip.bookmark_page(&node.dest.borrow())
            }
            None => match *node.dest.borrow() {
                LinkDest::Page { page, .. } => (page + 1).to_string(),
                _ => String::new(),
            },
        };
        page.set_text(&label);
    });
    let weak = strip.clone();
    factory.connect_unbind(move |_, item| {
        let Some(expander) = item
            .downcast_ref::<gtk::ListItem>()
            .and_then(|i| i.child())
            .and_downcast::<gtk::TreeExpander>()
        else {
            return;
        };
        expander.set_list_row(None);
        if let Some(strip) = weak.upgrade()
            && let Some(label) = expander.child().and_then(|b| b.last_child())
        {
            strip.bookmark_pages.borrow_mut().retain(|(l, _)| {
                l.upgrade()
                    .is_some_and(|l| l.upcast_ref::<gtk::Widget>() != &label)
            });
        }
    });
    let list = gtk::ListView::builder()
        .model(&selection)
        .factory(&factory)
        .single_click_activate(true)
        .css_classes(["navigation-sidebar", "lemma-pdf-bookmarks"])
        .build();
    list.update_property(&[gtk::accessible::Property::Label("Bookmarks")]);
    (list, root, tree, selection)
}

fn matches_index_query(item: &MathItem, tokens: &[String]) -> bool {
    if tokens.is_empty() {
        return true;
    }
    let title = item.title.to_lowercase();
    let number = item.number.to_lowercase();
    let name = item.name.as_deref().unwrap_or("").to_lowercase();
    let kind_display = item.kind.display_name().to_lowercase();
    let kind_short = item.kind.short_name().to_lowercase();
    let snippet = item.snippet.to_lowercase();
    tokens.iter().all(|tok| {
        title.contains(tok)
            || number.contains(tok)
            || name.contains(tok)
            || kind_display.contains(tok)
            || kind_short.contains(tok)
            || snippet.contains(tok)
    })
}

fn index_list(strip: &Weak<Strip>) -> (gtk::ListView, gio::ListStore, gtk::SingleSelection) {
    let store = gio::ListStore::new::<glib::BoxedAnyObject>();
    let selection = gtk::SingleSelection::builder()
        .model(&store)
        .autoselect(false)
        .can_unselect(true)
        .build();
    let factory = gtk::SignalListItemFactory::new();
    let weak = strip.clone();
    factory.connect_setup(move |_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let kind = gtk::Label::builder()
            .valign(gtk::Align::Center)
            .css_classes(["caption", "lemma-index-kind"])
            .build();
        let title = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(pango::EllipsizeMode::End)
            .css_classes(["lemma-index-title"])
            .build();
        let page = gtk::Label::builder()
            .xalign(1.0)
            .valign(gtk::Align::Center)
            .css_classes(["dim-label", "caption", "numeric", "lemma-index-page"])
            .build();
        let pin = gtk::Button::builder()
            .icon_name("view-pin-symbolic")
            .has_frame(false)
            .focus_on_click(false)
            .valign(gtk::Align::Center)
            .tooltip_text("Pin to Pinned References")
            .css_classes(["flat", "lemma-index-pin"])
            .build();
        pin.update_property(&[gtk::accessible::Property::Label("Pin Reference")]);
        let weak_pin = weak.clone();
        let item_weak = item.downgrade();
        pin.connect_clicked(move |_| {
            if let Some(strip) = weak_pin.upgrade()
                && let Some(math_item) = item_weak
                    .upgrade()
                    .and_then(|li| li.item())
                    .and_downcast::<glib::BoxedAnyObject>()
                    .and_then(|b| b.try_borrow::<Rc<MathItem>>().ok().map(|r| Rc::clone(&r)))
            {
                strip.pin_math_item(&math_item);
            }
        });
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        top.append(&kind);
        top.append(&title);
        top.append(&page);
        top.append(&pin);

        let snippet = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(pango::EllipsizeMode::End)
            .single_line_mode(true)
            .css_classes(["dim-label", "caption", "lemma-index-snippet"])
            .visible(false)
            .build();

        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .css_classes(["lemma-index-row"])
            .build();
        root.append(&top);
        root.append(&snippet);
        item.set_child(Some(&root));
    });
    let weak = strip.clone();
    factory.connect_bind(move |_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some((kind, title, page, snippet)) = index_row_widgets(item) else {
            return;
        };
        let Some(math_item) = item
            .item()
            .and_downcast::<glib::BoxedAnyObject>()
            .and_then(|b| b.try_borrow::<Rc<MathItem>>().ok().map(|r| r.clone()))
        else {
            return;
        };
        kind.set_text(math_item.kind.short_name());
        kind.set_tooltip_text(Some(math_item.kind.display_name()));
        title.set_text(&math_item.title);
        title.set_tooltip_text(Some(&math_item.title));
        let page_text = match weak.upgrade() {
            Some(strip) => {
                let mut rows = strip.index_pages.borrow_mut();
                rows.retain(|(l, _)| l.upgrade().is_some_and(|l| l != page));
                rows.push((page.downgrade(), math_item.page));
                strip.page_label(math_item.page)
            }
            None => (math_item.page + 1).to_string(),
        };
        page.set_text(&page_text);
        let excerpt = math_item.snippet.trim();
        if excerpt.is_empty() {
            snippet.set_visible(false);
            snippet.set_text("");
        } else {
            snippet.set_text(excerpt);
            snippet.set_tooltip_text(Some(excerpt));
            snippet.set_visible(true);
        }
    });
    let weak = strip.clone();
    factory.connect_unbind(move |_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        if let Some(strip) = weak.upgrade()
            && let Some((_, _, page, _)) = index_row_widgets(item)
        {
            strip
                .index_pages
                .borrow_mut()
                .retain(|(l, _)| l.upgrade().is_some_and(|l| l != page));
        }
    });
    let list = gtk::ListView::builder()
        .model(&selection)
        .factory(&factory)
        .single_click_activate(true)
        .css_classes(["navigation-sidebar", "lemma-pdf-index"])
        .build();
    list.update_property(&[gtk::accessible::Property::Label("Theorems & Definitions")]);
    (list, store, selection)
}

fn index_row_widgets(
    item: &gtk::ListItem,
) -> Option<(gtk::Label, gtk::Label, gtk::Label, gtk::Label)> {
    let root = item.child()?;
    let top = root.first_child()?;
    let kind = top.first_child()?.downcast::<gtk::Label>().ok()?;
    let title = kind.next_sibling()?.downcast::<gtk::Label>().ok()?;
    let page = title.next_sibling()?.downcast::<gtk::Label>().ok()?;
    let snippet = top.next_sibling()?.downcast::<gtk::Label>().ok()?;
    Some((kind, title, page, snippet))
}

fn notes_list(strip: &Weak<Strip>) -> (gtk::ListView, gio::ListStore, gtk::SingleSelection) {
    let store = gio::ListStore::new::<glib::BoxedAnyObject>();
    let selection = gtk::SingleSelection::builder()
        .model(&store)
        .autoselect(false)
        .can_unselect(true)
        .build();
    let factory = gtk::SignalListItemFactory::new();
    let weak = strip.clone();
    factory.connect_setup(move |_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let swatch = gtk::DrawingArea::builder()
            .content_width(4)
            .vexpand(true)
            .valign(gtk::Align::Fill)
            .css_classes(["lemma-note-swatch"])
            .build();
        let swatch_item_weak = item.downgrade();
        swatch.set_draw_func(move |_area, cr, w, h| {
            let Some((r, g, b, a)) = swatch_item_weak
                .upgrade()
                .and_then(|li| li.item())
                .and_downcast::<glib::BoxedAnyObject>()
                .and_then(|boxed| boxed.try_borrow::<Rc<NoteRow>>().ok().map(|n| n.color_rgba))
            else {
                return;
            };
            let w = f64::from(w);
            let h = f64::from(h);
            if w <= 0.0 || h <= 0.0 {
                return;
            }
            let radius = (w / 2.0).min(h / 2.0);
            let alpha = if a > 0.0 { f64::from(a).max(0.85) } else { 0.0 };
            cr.new_sub_path();
            cr.arc(
                w - radius,
                radius,
                radius,
                -std::f64::consts::FRAC_PI_2,
                0.0,
            );
            cr.arc(
                w - radius,
                h - radius,
                radius,
                0.0,
                std::f64::consts::FRAC_PI_2,
            );
            cr.arc(
                radius,
                h - radius,
                radius,
                std::f64::consts::FRAC_PI_2,
                std::f64::consts::PI,
            );
            cr.arc(
                radius,
                radius,
                radius,
                std::f64::consts::PI,
                3.0 * std::f64::consts::FRAC_PI_2,
            );
            cr.close_path();
            cr.set_source_rgba(f64::from(r), f64::from(g), f64::from(b), alpha);
            let _ = cr.fill();
        });

        let page = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .valign(gtk::Align::Center)
            .css_classes(["dim-label", "caption", "numeric", "lemma-note-page"])
            .build();
        let delete = gtk::Button::builder()
            .icon_name("edit-delete-symbolic")
            .has_frame(false)
            .focus_on_click(false)
            .valign(gtk::Align::Center)
            .tooltip_text("Remove Highlight")
            .css_classes(["flat", "lemma-note-delete"])
            .build();
        delete.update_property(&[gtk::accessible::Property::Label("Remove Highlight")]);
        let weak_del = weak.clone();
        let del_item_weak = item.downgrade();
        delete.connect_clicked(move |_| {
            if let Some(strip) = weak_del.upgrade()
                && let Some(id) = del_item_weak
                    .upgrade()
                    .and_then(|li| li.item())
                    .and_downcast::<glib::BoxedAnyObject>()
                    .and_then(|b| b.try_borrow::<Rc<NoteRow>>().ok().map(|r| r.id))
            {
                strip.delete_note(id);
            }
        });
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        header.append(&page);
        header.append(&delete);

        let quote = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .lines(2)
            .ellipsize(pango::EllipsizeMode::End)
            .css_classes(["lemma-note-quote"])
            .build();
        let note = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .lines(2)
            .ellipsize(pango::EllipsizeMode::End)
            .css_classes(["caption", "lemma-note-body"])
            .visible(false)
            .build();

        let body = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .hexpand(true)
            .build();
        body.append(&header);
        body.append(&quote);
        body.append(&note);

        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(8)
            .css_classes(["lemma-note-row"])
            .build();
        root.append(&swatch);
        root.append(&body);
        item.set_child(Some(&root));
    });
    let weak = strip.clone();
    factory.connect_bind(move |_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some((swatch, page, quote, note)) = note_row_widgets(item) else {
            return;
        };
        let Some(note_row) = item
            .item()
            .and_downcast::<glib::BoxedAnyObject>()
            .and_then(|b| b.try_borrow::<Rc<NoteRow>>().ok().map(|r| r.clone()))
        else {
            return;
        };
        swatch.queue_draw();
        let page_text = match weak.upgrade() {
            Some(strip) => {
                let mut rows = strip.note_pages.borrow_mut();
                rows.retain(|(l, _)| l.upgrade().is_some_and(|l| l != page));
                rows.push((page.downgrade(), note_row.page));
                strip.page_label(note_row.page)
            }
            None => (note_row.page + 1).to_string(),
        };
        page.set_text(&format!("p. {page_text}"));
        let text = note_row.text.trim();
        if text.is_empty() {
            quote.set_visible(false);
            quote.set_text("");
        } else {
            quote.set_text(text);
            quote.set_tooltip_text(Some(text));
            quote.set_visible(true);
        }
        let body_text = note_row.note.trim();
        if body_text.is_empty() {
            note.set_visible(false);
            note.set_text("");
        } else {
            note.set_text(body_text);
            note.set_tooltip_text(Some(body_text));
            note.set_visible(true);
        }
    });
    let weak = strip.clone();
    factory.connect_unbind(move |_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        if let Some(strip) = weak.upgrade()
            && let Some((_, page, _, _)) = note_row_widgets(item)
        {
            strip
                .note_pages
                .borrow_mut()
                .retain(|(l, _)| l.upgrade().is_some_and(|l| l != page));
        }
    });
    let list = gtk::ListView::builder()
        .model(&selection)
        .factory(&factory)
        .single_click_activate(true)
        .css_classes(["navigation-sidebar", "lemma-pdf-notes"])
        .build();
    list.update_property(&[gtk::accessible::Property::Label("Highlights & Notes")]);
    (list, store, selection)
}

fn note_row_widgets(
    item: &gtk::ListItem,
) -> Option<(gtk::DrawingArea, gtk::Label, gtk::Label, gtk::Label)> {
    let root = item.child()?;
    let swatch = root.first_child()?.downcast::<gtk::DrawingArea>().ok()?;
    let body = swatch.next_sibling()?;
    let header = body.first_child()?;
    let page = header.first_child()?.downcast::<gtk::Label>().ok()?;
    let quote = header.next_sibling()?.downcast::<gtk::Label>().ok()?;
    let note = quote.next_sibling()?.downcast::<gtk::Label>().ok()?;
    Some((swatch, page, quote, note))
}

/// Called once per window after the M2 install hooks: hooks the split view so the strip
/// widgets are built lazily on first show (or immediately if `[pdf] thumbnails = true`).
pub fn install(state: &Rc<WindowState>) {
    if state.pdf.get().is_none() {
        return;
    }
    let weak = Rc::downgrade(state);
    state
        .pdf_sidebar
        .split
        .connect_show_sidebar_notify(move |split| {
            let Some(state) = weak.upgrade() else {
                return;
            };
            if split.shows_sidebar() {
                if let Some(strip) = ensure(&state) {
                    strip.shown_changed();
                }
            } else if let Some(strip) = strip_of(&state) {
                strip.shown_changed();
            }
        });
    if state.pdf_sidebar.split.shows_sidebar() {
        ensure(state);
    }
}

/// Builds the strip on first show, fills `state.pdf_sidebar.slot`, and seeds it from any
/// already-loaded PDF.
fn ensure(state: &Rc<WindowState>) -> Option<Rc<Strip>> {
    let pdf = state.pdf.get()?;
    if let Some(existing) = pdf.strip() {
        return Some(existing.clone());
    }
    install_css_once("pdf-strip", CSS);
    let view = pdf.view().clone();
    let total = (state.config.pdf.cache_mib as usize).max(1) << 20;
    let strip = Rc::new_cyclic(|weak: &Weak<Strip>| {
        let (thumbs, thumbs_model, thumbs_selection) = thumbnails_list(weak);
        let (bookmarks, outline_root, tree, bookmarks_selection) = bookmarks_list(weak);
        let (index_list, index_store, index_selection) = index_list(weak);
        let (notes_list, notes_store, notes_selection) = notes_list(weak);

        let bookmarks_stack = gtk::Stack::new();
        bookmarks_stack.add_named(
            &gtk::ScrolledWindow::builder()
                .child(&bookmarks)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .vexpand(true)
                .build(),
            Some("list"),
        );
        bookmarks_stack.add_named(
            &placeholder(
                "view-list-bullet-symbolic",
                "No Bookmarks",
                "Load hyperref to include PDF bookmarks",
            ),
            Some("empty"),
        );
        bookmarks_stack.add_named(
            &adw::Spinner::builder()
                .width_request(24)
                .height_request(24)
                .halign(gtk::Align::Center)
                .valign(gtk::Align::Center)
                .build(),
            Some("loading"),
        );
        bookmarks_stack.set_visible_child_name("loading");

        let index_search = gtk::SearchEntry::builder()
            .placeholder_text("Filter theorems, defs…")
            .hexpand(true)
            .css_classes(["lemma-pdf-index-search"])
            .build();
        let index_stack = gtk::Stack::builder().vexpand(true).build();
        index_stack.add_named(
            &gtk::ScrolledWindow::builder()
                .child(&index_list)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .vexpand(true)
                .build(),
            Some("list"),
        );
        index_stack.add_named(
            &adw::StatusPage::builder()
                .icon_name("applications-science-symbolic")
                .title("No Indexed Items")
                .description("Theorems, definitions, equations and references appear here.")
                .css_classes(["compact"])
                .vexpand(true)
                .build(),
            Some("empty"),
        );
        index_stack.add_named(
            &adw::StatusPage::builder()
                .icon_name("edit-find-symbolic")
                .title("No Matches")
                .description("Try a different filter.")
                .css_classes(["compact"])
                .vexpand(true)
                .build(),
            Some("no-matches"),
        );
        index_stack.add_named(
            &adw::StatusPage::builder()
                .title("Indexing Document…")
                .child(
                    &adw::Spinner::builder()
                        .width_request(24)
                        .height_request(24)
                        .halign(gtk::Align::Center)
                        .valign(gtk::Align::Center)
                        .build(),
                )
                .css_classes(["compact"])
                .vexpand(true)
                .build(),
            Some("loading"),
        );
        index_stack.set_visible_child_name("loading");
        let index_page = gtk::Box::new(gtk::Orientation::Vertical, 0);
        index_page.append(&index_search);
        index_page.append(&index_stack);

        let notes_stack = gtk::Stack::builder().vexpand(true).build();
        notes_stack.add_named(
            &gtk::ScrolledWindow::builder()
                .child(&notes_list)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .vexpand(true)
                .build(),
            Some("list"),
        );
        notes_stack.add_named(
            &adw::StatusPage::builder()
                .icon_name("document-edit-symbolic")
                .title("No Highlights Yet")
                .description("Select text in the PDF to highlight or add a note.")
                .css_classes(["compact"])
                .vexpand(true)
                .build(),
            Some("empty"),
        );
        notes_stack.set_visible_child_name("empty");

        let stack = adw::ViewStack::new();
        let page = stack.add_titled_with_icon(
            &gtk::ScrolledWindow::builder()
                .child(&thumbs)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .vexpand(true)
                .build(),
            Some(Page::Thumbnails.name()),
            "Thumbnails",
            "view-grid-symbolic",
        );
        page.set_use_underline(false);
        let page = stack.add_titled_with_icon(
            &bookmarks_stack,
            Some(Page::Bookmarks.name()),
            "Bookmarks",
            "user-bookmarks-symbolic",
        );
        page.set_use_underline(false);
        let page = stack.add_titled_with_icon(
            &index_page,
            Some(Page::Index.name()),
            "Theorems & Definitions",
            "applications-science-symbolic",
        );
        page.set_use_underline(false);
        let page = stack.add_titled_with_icon(
            &notes_stack,
            Some(Page::Notes.name()),
            "Highlights & Notes",
            "document-edit-symbolic",
        );
        page.set_use_underline(false);
        Strip {
            state: Rc::downgrade(state),
            view: view.clone(),
            split: state.pdf_sidebar.split.clone(),
            stack,
            total,
            thumbs,
            thumbs_model,
            thumbs_selection,
            bound: RefCell::new(HashMap::new()),
            cache: RefCell::new(ByteLru::new(thumbnail_budget(total))),
            arrived: Cell::new(0),
            generation: Cell::new(0),
            dark: Cell::new(view.is_dark()),
            sizes: RefCell::new(Vec::new()),
            labels: RefCell::new(Vec::new()),
            labels_generation: Cell::new(0),
            wants_scheduled: Cell::new(false),
            syncing: Cell::new(false),
            active: Cell::new(false),
            chosen: Cell::new(None),
            just_selected_thumb: Cell::new(None),
            just_selected_bookmark: Cell::new(None),
            just_selected_index: Cell::new(None),
            just_selected_note: Cell::new(None),
            bookmarks,
            bookmarks_stack,
            outline_root,
            tree,
            bookmarks_selection,
            outline_generation: Cell::new(0),
            outline_requested: Cell::new(0),
            outline_items: RefCell::new(Vec::new()),
            outline_builds: Cell::new(0),
            expanded: RefCell::new(HashSet::new()),
            bookmark_pages: RefCell::new(Vec::new()),
            outline_seen: Cell::new(false),
            nested: Cell::new(false),
            row_dests: RefCell::new(None),
            index_list,
            index_stack,
            index_search,
            index_store,
            index_selection,
            math_index_generation: Cell::new(0),
            index_requested: Cell::new(0),
            index_seen: Cell::new(false),
            math_index_items: RefCell::new(Arc::new(MathIndex::default())),
            index_pages: RefCell::new(Vec::new()),
            on_pin: RefCell::new(None),
            notes_list,
            notes_stack,
            notes_store,
            notes_selection,
            note_pages: RefCell::new(Vec::new()),
            on_delete_note: RefCell::new(None),
        }
    });
    let switcher = adw::InlineViewSwitcher::builder()
        .stack(&strip.stack)
        .display_mode(adw::InlineViewSwitcherDisplayMode::Icons)
        .homogeneous(true)
        .css_classes(["lemma-pdf-strip-switcher"])
        .build();
    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.add_css_class("lemma-pdf-strip");
    root.append(&switcher);
    root.append(&strip.stack);
    state.pdf_sidebar.slot.set_child(Some(&root));
    pdf.set_strip(strip.clone());

    // Rows expanded, collapsed or replaced: where they point is read again.
    let weak = Rc::downgrade(&strip);
    strip.tree.connect_items_changed(move |_, _, _, _| {
        if let Some(strip) = weak.upgrade() {
            strip.row_dests.replace(None);
        }
    });
    let weak = Rc::downgrade(&strip);
    strip
        .thumbs_selection
        .connect_selected_notify(move |selection| {
            if let Some(strip) = weak.upgrade()
                && !strip.syncing.get()
            {
                let pos = selection.selected();
                strip.just_selected_thumb.set(Some(pos));
                let weak_clear = Rc::downgrade(&strip);
                glib::idle_add_local_once(move || {
                    if let Some(strip) = weak_clear.upgrade() {
                        strip.just_selected_thumb.set(None);
                    }
                });
                strip.thumbnail_selected(pos, false);
            }
        });
    let weak = Rc::downgrade(&strip);
    strip
        .bookmarks_selection
        .connect_selected_notify(move |selection| {
            if let Some(strip) = weak.upgrade()
                && !strip.syncing.get()
            {
                let pos = selection.selected();
                strip.just_selected_bookmark.set(Some(pos));
                let weak_clear = Rc::downgrade(&strip);
                glib::idle_add_local_once(move || {
                    if let Some(strip) = weak_clear.upgrade() {
                        strip.just_selected_bookmark.set(None);
                    }
                });
                strip.bookmark_selected(pos);
            }
        });
    // Clicking (including an already-selected row) or pressing Enter jumps to the row and returns
    // keyboard focus to the view.
    let weak = Rc::downgrade(&strip);
    strip.thumbs.connect_activate(move |_, pos| {
        if let Some(strip) = weak.upgrade() {
            if strip.just_selected_thumb.take() != Some(pos) {
                strip.thumbnail_selected(pos, true);
            }
            strip.view.grab_focus();
        }
    });
    let weak = Rc::downgrade(&strip);
    strip.bookmarks.connect_activate(move |_, pos| {
        if let Some(strip) = weak.upgrade() {
            if strip.just_selected_bookmark.take() != Some(pos) {
                strip.bookmark_selected(pos);
            }
            strip.view.grab_focus();
        }
    });
    let weak = Rc::downgrade(&strip);
    strip
        .index_selection
        .connect_selected_notify(move |selection| {
            if let Some(strip) = weak.upgrade()
                && !strip.syncing.get()
            {
                let pos = selection.selected();
                strip.just_selected_index.set(Some(pos));
                let weak_clear = Rc::downgrade(&strip);
                glib::idle_add_local_once(move || {
                    if let Some(strip) = weak_clear.upgrade() {
                        strip.just_selected_index.set(None);
                    }
                });
                strip.index_selected(pos);
            }
        });
    let weak = Rc::downgrade(&strip);
    strip.index_list.connect_activate(move |_, pos| {
        if let Some(strip) = weak.upgrade() {
            if strip.just_selected_index.take() != Some(pos) {
                strip.index_selected(pos);
            }
            strip.view.grab_focus();
        }
    });
    let weak = Rc::downgrade(&strip);
    strip.index_search.connect_search_changed(move |_| {
        if let Some(strip) = weak.upgrade() {
            strip.rebuild_index_list();
        }
    });
    let weak = Rc::downgrade(&strip);
    strip.index_search.connect_activate(move |_| {
        if let Some(strip) = weak.upgrade()
            && strip.index_store.n_items() > 0
        {
            strip.index_selected(0);
            strip.view.grab_focus();
        }
    });
    let weak = Rc::downgrade(&strip);
    strip.index_search.connect_stop_search(move |entry| {
        if !entry.text().is_empty() {
            entry.set_text("");
        } else if let Some(strip) = weak.upgrade() {
            strip.view.grab_focus();
        }
    });
    let weak = Rc::downgrade(&strip);
    strip
        .notes_selection
        .connect_selected_notify(move |selection| {
            if let Some(strip) = weak.upgrade()
                && !strip.syncing.get()
            {
                let pos = selection.selected();
                strip.just_selected_note.set(Some(pos));
                let weak_clear = Rc::downgrade(&strip);
                glib::idle_add_local_once(move || {
                    if let Some(strip) = weak_clear.upgrade() {
                        strip.just_selected_note.set(None);
                    }
                });
                strip.note_selected(pos);
            }
        });
    let weak = Rc::downgrade(&strip);
    strip.notes_list.connect_activate(move |_, pos| {
        if let Some(strip) = weak.upgrade() {
            if strip.just_selected_note.take() != Some(pos) {
                strip.note_selected(pos);
            }
            strip.view.grab_focus();
        }
    });
    let weak = Rc::downgrade(&strip);
    strip.stack.connect_visible_child_name_notify(move |_| {
        if let Some(strip) = weak.upgrade() {
            strip.fit_width();
            strip.refresh_page();
        }
    });
    strip.fit_width();
    let weak = Rc::downgrade(&strip);
    view.connect_changed(move |view| {
        if let Some(strip) = weak.upgrade() {
            strip.shown_changed();
            strip.follow_view();
            strip.dark_changed(view.is_dark());
        }
    });
    let weak = Rc::downgrade(&strip);
    strip.thumbs.connect_map(move |_| {
        if let Some(strip) = weak.upgrade() {
            strip.schedule_wants();
        }
    });
    // Seed from any PDF already opened before the strip was first shown.
    if let Some(generation) = view.generation()
        && view.page_count() > 0
    {
        strip.document_changed(generation, false);
    }
    strip.shown_changed();
    Some(strip)
}

// ----- for tests and the demo -----

/// Shows `page` of the strip (the strip itself is shown with `win.toggle-pdf-sidebar`).
pub fn show_page(state: &WindowState, page: Page) {
    if let Some(strip) = strip_of(state) {
        strip.stack.set_visible_child_name(page.name());
    }
}

/// The page of the strip shown.
pub fn visible_page(state: &WindowState) -> Option<Page> {
    strip_of(state).map(|s| s.page())
}

/// Bytes of the cached thumbnails, and their budget (more are cached only while the bound rows
/// need more).
pub fn thumbnail_bytes(state: &WindowState) -> Option<(usize, usize)> {
    match strip_of(state) {
        Some(strip) => Some((strip.cache.borrow().used(), thumbnail_budget(strip.total))),
        None => {
            state.pdf.get()?;
            let total = (state.config.pdf.cache_mib as usize).max(1) << 20;
            Some((0, thumbnail_budget(total)))
        }
    }
}

/// The thumbnails that have arrived from the PDF thread since the window opened.
pub fn thumbnails_arrived(state: &WindowState) -> usize {
    strip_of(state).map_or(0, |s| s.arrived.get())
}

/// The pages whose thumbnail rows are bound and laid out, with whether each shows a thumbnail of
/// the current generation at its width in the view's mode, which the cache holds too.
pub fn thumbnail_rows(state: &WindowState) -> Vec<(u32, bool)> {
    let Some(strip) = strip_of(state) else {
        return Vec::new();
    };
    let generation = strip.generation.get();
    let dark = strip.dark.get();
    let scale = super::surface_scale(&strip.thumbs);
    let mut cache = strip.cache.borrow_mut();
    let mut rows: Vec<(u32, bool)> = strip
        .bound
        .borrow()
        .iter()
        .filter(|(_, row)| row.picture.width() > 0)
        .map(|(&page, row)| {
            let ready = render_width(row.picture.width(), scale).is_some_and(|w| {
                let current = |(g, width, d): Shown| g == generation && width >= w && d == dark;
                row.shows.is_some_and(current)
                    && cache
                        .get(&page)
                        .is_some_and(|t| current((t.generation, t.width, t.dark)))
            }) && row.picture.texture().is_some();
            (page, ready)
        })
        .collect();
    rows.sort_unstable();
    rows
}

/// The page size (bp) each bound thumbnail row is laid out for.
pub fn thumbnail_page_sizes(state: &WindowState) -> Vec<(u32, (f64, f64))> {
    let Some(strip) = strip_of(state) else {
        return Vec::new();
    };
    let mut rows: Vec<(u32, (f64, f64))> = strip
        .bound
        .borrow()
        .iter()
        .map(|(&page, row)| (page, row.picture.page_size()))
        .collect();
    rows.sort_by_key(|(page, _)| *page);
    rows
}

/// The thumbnail list (tests select rows and scroll it).
pub fn thumbnail_list(state: &WindowState) -> Option<(gtk::ListView, gtk::SingleSelection)> {
    strip_of(state).map(|s| (s.thumbs.clone(), s.thumbs_selection.clone()))
}

/// The label under each thumbnail.
pub fn thumbnail_labels(state: &WindowState) -> Vec<String> {
    strip_of(state).map_or(Vec::new(), |s| s.labels.borrow().clone())
}

/// The bookmark rows shown (expanded entries' children included), as `(depth, title, page)`
/// with 0-based pages, and the selected row.
pub fn bookmark_rows(state: &WindowState) -> (Vec<BookmarkRow>, Option<u32>) {
    let Some(strip) = strip_of(state) else {
        return (Vec::new(), None);
    };
    let rows = (0..strip.tree.n_items())
        .filter_map(|i| {
            let row = strip.tree.row(i)?;
            let node = row_node(&row)?;
            let page = match *node.dest.borrow() {
                LinkDest::Page { page, .. } => Some(page),
                _ => None,
            };
            Some((row.depth(), node.title.clone(), page))
        })
        .collect();
    let selected = strip.bookmarks_selection.selected();
    (
        rows,
        (selected != gtk::INVALID_LIST_POSITION).then_some(selected),
    )
}

/// Expands or collapses bookmark row `row`.
pub fn set_bookmark_expanded(state: &WindowState, row: u32, expanded: bool) {
    if let Some(strip) = strip_of(state)
        && let Some(r) = strip.tree.row(row)
    {
        r.set_expanded(expanded);
    }
}

/// Selects bookmark row `row`, as a click does.
pub fn select_bookmark(state: &WindowState, row: u32) {
    if let Some(strip) = strip_of(state) {
        strip.bookmarks_selection.select_item(row, true);
    }
}

/// How many times the bookmark tree was built since the window opened (a rebuild whose outline
/// has the same titles keeps the tree).
pub fn bookmark_builds(state: &WindowState) -> usize {
    strip_of(state).map_or(0, |s| s.outline_builds.get())
}

/// The page label each bookmark row shows (empty for a row whose entry points elsewhere), for
/// the rows that are bound.
pub fn bookmark_page_labels(state: &WindowState) -> Vec<(String, String)> {
    let Some(strip) = strip_of(state) else {
        return Vec::new();
    };
    let mut rows = strip.bookmark_pages.borrow_mut();
    rows.retain(|(label, _)| label.upgrade().is_some());
    rows.iter()
        .filter_map(|(label, node)| Some((node.title.clone(), label.upgrade()?.text().into())))
        .collect()
}

/// True when the outline of the shown generation has been loaded.
pub fn bookmarks_loaded(state: &WindowState) -> bool {
    strip_of(state).is_some_and(|s| {
        s.outline_generation.get() == s.generation.get() && s.generation.get() != 0
    })
}

/// True when the math index of the shown generation has been loaded.
pub fn index_loaded(state: &WindowState) -> bool {
    strip_of(state).is_some_and(|s| {
        s.math_index_generation.get() == s.generation.get() && s.generation.get() != 0
    })
}

/// True when the strip's visible page is complete: every bound thumbnail is drawn from a
/// current thumbnail, or the bookmarks / index are loaded.
pub fn is_ready(state: &WindowState) -> bool {
    match visible_page(state) {
        Some(Page::Thumbnails) => {
            let rows = thumbnail_rows(state);
            !rows.is_empty() && rows.iter().all(|(_, ready)| *ready)
        }
        Some(Page::Bookmarks) => bookmarks_loaded(state),
        Some(Page::Index) => index_loaded(state),
        Some(Page::Notes) => true,
        None => false,
    }
}

/// A line for the demo's report.
pub fn describe(state: &WindowState) -> String {
    match visible_page(state) {
        Some(Page::Thumbnails) => {
            let rows = thumbnail_rows(state);
            let (used, cap) = thumbnail_bytes(state).unwrap_or_default();
            format!(
                "thumbnails of pages {}–{} ({:.1} of {:.0} MiB)",
                rows.first().map_or(0, |r| r.0 + 1),
                rows.last().map_or(0, |r| r.0 + 1),
                used as f64 / f64::from(1 << 20),
                cap as f64 / f64::from(1 << 20)
            )
        }
        Some(Page::Bookmarks) => format!("{} bookmark rows", bookmark_rows(state).0.len()),
        Some(Page::Index) => format!(
            "{} index items",
            strip_of(state).map_or(0, |s| s.index_store.n_items())
        ),
        Some(Page::Notes) => format!(
            "{} notes",
            strip_of(state).map_or(0, |s| s.notes_store.n_items())
        ),
        None => "none".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemma_pdf::MathItemKind;

    #[test]
    fn render_widths_round_up_to_the_step() {
        assert_eq!(render_width(0, 1.0), None);
        assert_eq!(render_width(1, 1.0), Some(32));
        assert_eq!(render_width(150, 1.0), Some(160));
        assert_eq!(render_width(160, 1.0), Some(160));
        assert_eq!(render_width(150, 2.0), Some(320));
        assert_eq!(render_width(150, 1.25), Some(192));
        assert_eq!(render_width(5000, 1.0), Some(2048));
    }

    #[test]
    fn the_budget_is_an_eighth() {
        assert_eq!(thumbnail_budget(48 << 20), 6 << 20);
    }

    #[test]
    fn index_query_matches_multi_token_fields() {
        let item = MathItem {
            kind: MathItemKind::Theorem,
            number: "8.3".into(),
            name: Some("Yoneda Lemma".into()),
            title: "Theorem 8.3 (Yoneda Lemma)".into(),
            page: 12,
            y_start_bp: 120.0,
            y_end_bp: 190.0,
            bbox_bp: (72.0, 120.0, 468.0, 70.0),
            snippet: "Every representable functor is determined by its universal element.".into(),
        };
        assert!(matches_index_query(&item, &[]));
        assert!(matches_index_query(&item, &["thm".into(), "yoneda".into()]));
        assert!(matches_index_query(
            &item,
            &["theorem".into(), "8.3".into(), "universal".into()]
        ));
        assert!(!matches_index_query(
            &item,
            &["definition".into(), "8.3".into()]
        ));
    }
}
