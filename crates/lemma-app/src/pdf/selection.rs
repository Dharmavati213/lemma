//! Interactive text selection, quick highlights, and context menu for [`PdfView`].
//!
//! - **Page text cache:** keeps extracted [`PageText`] for at most [`MAX_CACHED_PAGES`] (8)
//!   recently used pages in an LRU cache so scrolling through large textbooks stays low-memory.
//! - **Selection:** left-click drag selects characters smoothly across lines; double-click
//!   selects a word; triple-click selects a line; `Ctrl+C` copies clean text (with hyphenated
//!   line breaks joined); `Escape` clears the selection. Pointer hits over PDF links or
//!   interactive references are yielded back so drag-select never hijacks link clicks.
//! - **Context menu:** right-click opens one reusable `gtk::Popover` parented to the [`PdfView`]
//!   (cleaned up automatically by `PdfView::dispose`) with context-sensitive actions for copying,
//!   highlighting (4-colour swatches or with a note), editing/removing existing highlights,
//!   searching in the PDF, jumping to / pinning detected math references, citing in the editor,
//!   and importing BibTeX from detected DOIs or arXiv IDs.

use super::pdf_view::{PageRect, PdfView};
use crate::build_ui::install_css_once;
use crate::references::annotations::HighlightColor;
use crate::window::WindowState;
use adw::prelude::*;
use gtk::{gdk, glib};
use lemma_pdf::{DetectedRef, PageText};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::{Rc, Weak};
use std::sync::Arc;

/// Maximum number of pages whose [`PageText`] is kept in memory at once.
pub const MAX_CACHED_PAGES: usize = 8;

/// Minimum pointer movement (logical pixels) before a press becomes a drag selection.
const DRAG_THRESHOLD: f64 = 3.0;

const CSS: &str = "
popover.lemma-pdf-context-menu > contents { padding: 6px; }
.lemma-pdf-context-box { min-width: 190px; }
.lemma-pdf-context-item {
    padding: 4px 10px;
    min-height: 28px;
    border-radius: 6px;
    font-weight: normal;
}
.lemma-pdf-context-swatch-row { padding: 4px 10px; }
.lemma-pdf-swatch {
    min-width: 20px;
    min-height: 20px;
    padding: 0;
    border-radius: 999px;
    border: 1px solid color-mix(in srgb, currentColor 25%, transparent);
}
.lemma-pdf-swatch-yellow { background-color: rgba(250, 217, 64, 0.88); }
.lemma-pdf-swatch-green  { background-color: rgba(92, 209, 115, 0.88); }
.lemma-pdf-swatch-blue   { background-color: rgba(89, 166, 250, 0.88); }
.lemma-pdf-swatch-pink   { background-color: rgba(245, 122, 173, 0.88); }
.lemma-pdf-swatch:checked {
    box-shadow: 0 0 0 2px var(--accent-bg-color);
}
";

/// Callbacks wired by `PdfController` to decouple text selection from the PDF worker,
/// annotation store, math reference resolver, and citation importer.
#[allow(clippy::type_complexity)]
pub struct SelectionCallbacks {
    /// Requests character layout for a 0-based page (`PdfCmd::PageText { page }`).
    pub on_request_text: Rc<dyn Fn(u32)>,
    /// Creates a highlight on `page` with `(rects, text, color, note)`.
    pub on_highlight: Rc<dyn Fn(u32, Vec<PageRect>, String, HighlightColor, String)>,
    /// Searches the PDF for the selected text.
    pub on_search_selection: Rc<dyn Fn(String)>,
    /// Inserts a citation in the active editor for `page` and optional reference label.
    pub on_cite_selection: Rc<dyn Fn(u32, Option<String>)>,
    /// Jumps to a detected math reference or citation.
    pub on_jump_ref: Rc<dyn Fn(&DetectedRef)>,
    /// Pins a detected math reference or citation.
    pub on_pin_ref: Rc<dyn Fn(&DetectedRef)>,
    /// Returns true if widget point `(x, y)` is over a PDF link or interactive reference so
    /// drag-select does not hijack clicks.
    pub on_hit_link: Rc<dyn Fn(f64, f64) -> bool>,
    /// Detects a mathematical reference or citation on `page` at `char_idx`.
    pub on_detect_ref: Rc<dyn Fn(u32, usize) -> Option<DetectedRef>>,
    /// Returns an existing highlight id when `(x_bp, y_bp)` on `page` hits a highlight.
    pub on_hit_highlight: Rc<dyn Fn(u32, f64, f64) -> Option<u64>>,
    /// Opens the editor for an existing highlight id.
    pub on_edit_highlight: Rc<dyn Fn(u64)>,
    /// Removes an existing highlight id.
    pub on_remove_highlight: Rc<dyn Fn(u64)>,
    /// Returns the first detected DOI or arXiv identifier for the current PDF, if any.
    pub on_import_citation: Rc<dyn Fn() -> Option<String>>,
    /// Runs BibTeX citation import for the given DOI or arXiv identifier.
    pub on_run_import_citation: Rc<dyn Fn(String)>,
}

/// Interactive text selection and context-menu controller for one [`PdfView`].
pub struct Selection {
    state: Weak<WindowState>,
    view: PdfView,
    generation: Cell<u64>,
    texts: RefCell<HashMap<u32, Arc<PageText>>>,
    text_order: RefCell<VecDeque<u32>>,
    requested: RefCell<HashSet<u32>>,
    /// Active drag gesture anchor: `(page, anchor_char_idx)`.
    dragging: Cell<Option<(u32, usize)>>,
    /// Starting widget coordinates of the active drag gesture.
    drag_start: Cell<(f64, f64)>,
    /// True once the active drag moved past [`DRAG_THRESHOLD`].
    drag_moved: Cell<bool>,
    /// Current selection span: `(page, start_char, end_char)` (inclusive).
    active: RefCell<Option<(u32, usize, usize)>>,
    /// Single reusable context-menu popover parented to `view`.
    context_popover: RefCell<Option<gtk::Popover>>,
    callbacks: SelectionCallbacks,
}

impl Selection {
    /// Installs selection gestures, keyboard shortcuts (`Ctrl+C`, `Escape`), right-click
    /// context menu, and visible-page text prefetching on `view`.
    pub fn new(state: &Rc<WindowState>, view: &PdfView, callbacks: SelectionCallbacks) -> Rc<Self> {
        install_css_once("pdf-selection", CSS);
        let sel = Rc::new(Self {
            state: Rc::downgrade(state),
            view: view.clone(),
            generation: Cell::new(0),
            texts: RefCell::new(HashMap::new()),
            text_order: RefCell::new(VecDeque::new()),
            requested: RefCell::new(HashSet::new()),
            dragging: Cell::new(None),
            drag_start: Cell::new((0.0, 0.0)),
            drag_moved: Cell::new(false),
            active: RefCell::new(None),
            context_popover: RefCell::new(None),
            callbacks,
        });

        // Primary-button drag selection.
        let drag = gtk::GestureDrag::builder().button(1).build();
        let weak = Rc::downgrade(&sel);
        drag.connect_drag_begin(move |gesture, start_x, start_y| {
            let Some(sel) = weak.upgrade() else {
                return;
            };
            sel.hide_context_menu();
            let mods = gesture.current_event_state()
                & (gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK);
            if !mods.is_empty() {
                sel.dragging.set(None);
                sel.drag_moved.set(false);
                return;
            }
            if (sel.callbacks.on_hit_link)(start_x, start_y) {
                sel.dragging.set(None);
                sel.drag_moved.set(false);
                return;
            }
            let Some((page, x_bp, y_bp)) = sel.view.page_point(start_x, start_y) else {
                sel.dragging.set(None);
                sel.drag_moved.set(false);
                return;
            };
            let Some(text) = sel.page_text(page) else {
                sel.dragging.set(None);
                sel.drag_moved.set(false);
                return;
            };
            if let Some(anchor) = text.hit_char(x_bp, y_bp) {
                sel.dragging.set(Some((page, anchor)));
                sel.drag_start.set((start_x, start_y));
                sel.drag_moved.set(false);
            } else {
                sel.dragging.set(None);
                sel.drag_moved.set(false);
            }
        });

        let weak = Rc::downgrade(&sel);
        drag.connect_drag_update(move |gesture, offset_x, offset_y| {
            let Some(sel) = weak.upgrade() else {
                return;
            };
            let Some((page, anchor)) = sel.dragging.get() else {
                return;
            };
            if !sel.drag_moved.get() {
                if offset_x.hypot(offset_y) < DRAG_THRESHOLD {
                    return;
                }
                sel.drag_moved.set(true);
                gesture.set_state(gtk::EventSequenceState::Claimed);
            }
            let (sx, sy) = sel.drag_start.get();
            let (cur_x, cur_y) = (sx + offset_x, sy + offset_y);
            let Some((hit_page, x_bp, y_bp)) = sel.view.page_point(cur_x, cur_y) else {
                return;
            };
            if hit_page != page {
                return;
            }
            let Some(text) = sel.page_text(page) else {
                return;
            };
            let Some(end) = text
                .hit_char(x_bp, y_bp)
                .or_else(|| nearest_char_for_drag(&text, x_bp, y_bp))
            else {
                return;
            };
            sel.set_active(page, anchor, end, &text);
        });

        let weak = Rc::downgrade(&sel);
        drag.connect_drag_end(move |_, _, _| {
            if let Some(sel) = weak.upgrade() {
                sel.dragging.set(None);
                sel.drag_moved.set(false);
            }
        });
        view.add_controller(drag);

        // Single-click clear, double-click word, triple-click line, right-click context menu.
        let click = gtk::GestureClick::builder().button(0).build();
        let weak = Rc::downgrade(&sel);
        click.connect_pressed(move |gesture, presses, x, y| {
            let Some(sel) = weak.upgrade() else {
                return;
            };
            let button = gesture.current_button();
            if button == 3 && presses == 1 {
                sel.view.grab_focus();
                gesture.set_state(gtk::EventSequenceState::Claimed);
                sel.show_context_menu(x, y);
                return;
            }
            if button != 1 {
                return;
            }
            sel.hide_context_menu();
            let mods = gesture.current_event_state()
                & (gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK);
            if !mods.is_empty() {
                return;
            }
            if presses == 1 {
                if !(sel.callbacks.on_hit_link)(x, y) {
                    sel.clear();
                }
                return;
            }
            if (sel.callbacks.on_hit_link)(x, y) {
                return;
            }
            let Some((page, x_bp, y_bp)) = sel.view.page_point(x, y) else {
                return;
            };
            let Some(text) = sel.page_text(page) else {
                return;
            };
            let Some(idx) = text.hit_char(x_bp, y_bp) else {
                return;
            };
            let (start, end) = match presses {
                2 => text.word_span_at(idx),
                _ => text.line_span_at(idx),
            };
            sel.set_active(page, start, end, &text);
            gesture.set_state(gtk::EventSequenceState::Claimed);
        });
        view.add_controller(click);

        // Keyboard: Ctrl+C copies selection, Escape closes popover or clears selection.
        let keys = gtk::EventControllerKey::new();
        let weak = Rc::downgrade(&sel);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            let Some(sel) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let masked = modifiers
                & (gdk::ModifierType::CONTROL_MASK
                    | gdk::ModifierType::ALT_MASK
                    | gdk::ModifierType::SUPER_MASK
                    | gdk::ModifierType::META_MASK);
            if masked == gdk::ModifierType::CONTROL_MASK
                && matches!(key, gdk::Key::c | gdk::Key::C)
                && sel.copy_selection()
            {
                return glib::Propagation::Stop;
            }
            if key == gdk::Key::Escape && masked.is_empty() {
                if sel.hide_context_menu() {
                    return glib::Propagation::Stop;
                }
                if sel.active.borrow().is_some() || sel.view.has_selection() {
                    sel.clear();
                    return glib::Propagation::Stop;
                }
            }
            glib::Propagation::Proceed
        });
        view.add_controller(keys);

        // Prefetch visible pages' text on scroll/zoom/document change.
        let weak = Rc::downgrade(&sel);
        view.connect_changed(move |_| {
            if let Some(sel) = weak.upgrade() {
                sel.hide_context_menu();
                sel.request_visible();
            }
        });

        let weak = Rc::downgrade(&sel);
        view.connect_unmap(move |_| {
            if let Some(sel) = weak.upgrade() {
                sel.hide_context_menu();
            }
        });

        sel
    }

    /// Resets cached page text, pending requests, and active selection for a new document
    /// generation, then prefetches the visible pages.
    pub fn document_changed(&self, generation: u64) {
        self.generation.set(generation);
        self.texts.borrow_mut().clear();
        self.text_order.borrow_mut().clear();
        self.requested.borrow_mut().clear();
        self.dragging.set(None);
        self.drag_moved.set(false);
        self.active.replace(None);
        self.view.clear_selection();
        self.hide_context_menu();
        self.request_visible();
    }

    /// Stores extracted [`PageText`] for `page` in the bounded LRU cache, evicting the oldest
    /// page when the cache exceeds [`MAX_CACHED_PAGES`].
    pub fn page_text_arrived(&self, generation: u64, page: u32, text: Arc<PageText>) {
        if generation != self.generation.get() {
            return;
        }
        let mut texts = self.texts.borrow_mut();
        let mut order = self.text_order.borrow_mut();
        if let Some(pos) = order.iter().position(|&p| p == page) {
            order.remove(pos);
        }
        order.push_back(page);
        texts.insert(page, text);

        let active_page = self.active.borrow().map(|(p, _, _)| p);
        while texts.len() > MAX_CACHED_PAGES {
            // Prefer evicting the oldest page that does not hold the active selection.
            let evict_idx = order
                .iter()
                .position(|&p| Some(p) != active_page)
                .unwrap_or(0);
            let Some(evicted) = order.remove(evict_idx) else {
                break;
            };
            texts.remove(&evicted);
            self.requested.borrow_mut().remove(&evicted);
        }
    }

    /// Returns cached [`PageText`] for `page`, requesting it asynchronously if missing.
    pub fn page_text(&self, page: u32) -> Option<Arc<PageText>> {
        if let Some(text) = self.texts.borrow().get(&page).cloned() {
            let mut order = self.text_order.borrow_mut();
            if let Some(pos) = order.iter().position(|&p| p == page) {
                order.remove(pos);
                order.push_back(page);
            }
            return Some(text);
        }
        if self.generation.get() != 0
            && page < self.view.page_count()
            && self.requested.borrow_mut().insert(page)
        {
            (self.callbacks.on_request_text)(page);
        }
        None
    }

    /// The currently selected `(page, rects_bp, clean_text)`, if any.
    pub fn selected_text(&self) -> Option<(u32, Vec<PageRect>, String)> {
        let (page, start, end) = (*self.active.borrow())?;
        let text = self.texts.borrow().get(&page).cloned()?;
        let selected = text.selected_text(start, end);
        if selected.is_empty() {
            return None;
        }
        let rects = text.selection_rects(start, end);
        Some((page, rects, selected))
    }

    /// Copies the active selection to the clipboard and shows a confirmation toast.
    pub fn copy_selection(&self) -> bool {
        let Some((_, _, text)) = self.selected_text() else {
            return false;
        };
        if let Some(display) = gdk::Display::default() {
            display.clipboard().set_text(&text);
        } else {
            self.view.clipboard().set_text(&text);
        }
        if let Some(state) = self.state.upgrade() {
            state.toast("Copied to clipboard");
        }
        true
    }

    /// Clears the active selection and any in-progress drag.
    pub fn clear(&self) {
        self.dragging.set(None);
        self.drag_moved.set(false);
        self.active.replace(None);
        self.view.clear_selection();
    }

    // ----- internals -----

    fn set_active(&self, page: u32, a: usize, b: usize, text: &PageText) {
        let (start, end) = (a.min(b), a.max(b));
        self.active.replace(Some((page, start, end)));
        let rects = text.selection_rects(start, end);
        self.view.set_selection_rects(page, rects);
    }

    fn request_visible(&self) {
        if self.view.page_count() == 0 || self.generation.get() == 0 {
            return;
        }
        let mut to_request = Vec::new();
        {
            let texts = self.texts.borrow();
            let mut requested = self.requested.borrow_mut();
            for page in self.view.visible_pages().take(MAX_CACHED_PAGES) {
                if !texts.contains_key(&page) && requested.insert(page) {
                    to_request.push(page);
                }
            }
        }
        for page in to_request {
            (self.callbacks.on_request_text)(page);
        }
    }

    fn ensure_context_popover(&self) -> gtk::Popover {
        if let Some(popover) = self.context_popover.borrow().as_ref() {
            return popover.clone();
        }
        let popover = gtk::Popover::builder()
            .has_arrow(false)
            .autohide(true)
            .halign(gtk::Align::Start)
            .css_classes(["menu", "lemma-pdf-context-menu"])
            .build();
        popover.set_parent(&self.view);
        self.context_popover.replace(Some(popover.clone()));
        popover
    }

    fn hide_context_menu(&self) -> bool {
        if let Some(popover) = self.context_popover.borrow().as_ref()
            && popover.is_visible()
        {
            popover.popdown();
            return true;
        }
        false
    }

    fn show_context_menu(self: &Rc<Self>, x: f64, y: f64) {
        let page_pt = self.view.page_point(x, y);
        let selection = self.selected_text();
        let hit_highlight = page_pt
            .and_then(|(page, x_bp, y_bp)| (self.callbacks.on_hit_highlight)(page, x_bp, y_bp));
        let detected_ref = page_pt.and_then(|(page, x_bp, y_bp)| {
            let text = self.page_text(page)?;
            let idx = text.hit_char(x_bp, y_bp)?;
            (self.callbacks.on_detect_ref)(page, idx)
        });
        let import_id = (self.callbacks.on_import_citation)();

        let menu_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .css_classes(["lemma-pdf-context-box"])
            .build();

        let mut sections = 0usize;
        let add_separator_if_needed = |menu_box: &gtk::Box, sections: &mut usize| {
            if *sections > 0 {
                let sep = gtk::Separator::new(gtk::Orientation::Horizontal);
                sep.set_margin_top(4);
                sep.set_margin_bottom(4);
                menu_box.append(&sep);
            }
            *sections += 1;
        };

        // Section 1: Active text selection actions.
        if let Some((sel_page, sel_rects, sel_text)) = selection {
            add_separator_if_needed(&menu_box, &mut sections);

            let weak = Rc::downgrade(self);
            menu_box.append(&menu_button("Copy", move || {
                if let Some(sel) = weak.upgrade() {
                    sel.hide_context_menu();
                    sel.copy_selection();
                }
            }));

            // Compact 4-colour highlight swatch row.
            let swatch_row = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .spacing(6)
                .css_classes(["lemma-pdf-context-swatch-row"])
                .build();
            let swatch_label = gtk::Label::builder()
                .label("Highlight")
                .xalign(0.0)
                .hexpand(true)
                .build();
            swatch_row.append(&swatch_label);
            for color in HighlightColor::ALL {
                let btn = gtk::Button::builder()
                    .tooltip_text(format!("Highlight {}", color.label()))
                    .valign(gtk::Align::Center)
                    .css_classes(["flat", "lemma-pdf-swatch", swatch_css_class(color)])
                    .build();
                let weak = Rc::downgrade(self);
                let rects = sel_rects.clone();
                let text = sel_text.clone();
                btn.connect_clicked(move |_| {
                    if let Some(sel) = weak.upgrade() {
                        sel.hide_context_menu();
                        (sel.callbacks.on_highlight)(
                            sel_page,
                            rects.clone(),
                            text.clone(),
                            color,
                            String::new(),
                        );
                        sel.clear();
                    }
                });
                swatch_row.append(&btn);
            }
            menu_box.append(&swatch_row);

            let weak = Rc::downgrade(self);
            let rects = sel_rects.clone();
            let text = sel_text.clone();
            menu_box.append(&menu_button("Highlight with Note…", move || {
                if let Some(sel) = weak.upgrade() {
                    sel.hide_context_menu();
                    sel.prompt_highlight_note(sel_page, rects.clone(), text.clone());
                }
            }));

            let weak = Rc::downgrade(self);
            let search_query = sel_text.clone();
            menu_box.append(&menu_button("Search in PDF", move || {
                if let Some(sel) = weak.upgrade() {
                    sel.hide_context_menu();
                    (sel.callbacks.on_search_selection)(search_query.clone());
                }
            }));
        }

        // Section 2: Existing highlight under pointer.
        if let Some(hl_id) = hit_highlight {
            add_separator_if_needed(&menu_box, &mut sections);

            let weak = Rc::downgrade(self);
            menu_box.append(&menu_button("Edit Highlight Note…", move || {
                if let Some(sel) = weak.upgrade() {
                    sel.hide_context_menu();
                    (sel.callbacks.on_edit_highlight)(hl_id);
                }
            }));

            let weak = Rc::downgrade(self);
            let remove_btn = menu_button("Remove Highlight", move || {
                if let Some(sel) = weak.upgrade() {
                    sel.hide_context_menu();
                    (sel.callbacks.on_remove_highlight)(hl_id);
                }
            });
            remove_btn.add_css_class("destructive-action");
            menu_box.append(&remove_btn);
        }

        // Section 3: Detected math reference or citation under pointer.
        if let Some(dref) = &detected_ref {
            add_separator_if_needed(&menu_box, &mut sections);

            let weak = Rc::downgrade(self);
            let jump_ref = dref.clone();
            menu_box.append(&menu_button(&format!("Go to {}", dref.label), move || {
                if let Some(sel) = weak.upgrade() {
                    sel.hide_context_menu();
                    (sel.callbacks.on_jump_ref)(&jump_ref);
                }
            }));

            let weak = Rc::downgrade(self);
            let pin_ref = dref.clone();
            menu_box.append(&menu_button(&format!("Pin {}", dref.label), move || {
                if let Some(sel) = weak.upgrade() {
                    sel.hide_context_menu();
                    (sel.callbacks.on_pin_ref)(&pin_ref);
                }
            }));
        }

        // Section 4: Editor citation & BibTeX import actions.
        let cite_page = page_pt
            .map(|(p, _, _)| p)
            .or_else(|| self.active.borrow().map(|(p, _, _)| p));
        if cite_page.is_some() || import_id.is_some() {
            add_separator_if_needed(&menu_box, &mut sections);

            if let Some(page) = cite_page {
                let ref_label = detected_ref.as_ref().map(|r| r.label.clone());
                let title = match &ref_label {
                    Some(label) => format!("Cite {label} in Editor"),
                    None => "Cite in Editor".to_string(),
                };
                let weak = Rc::downgrade(self);
                menu_box.append(&menu_button(&title, move || {
                    if let Some(sel) = weak.upgrade() {
                        sel.hide_context_menu();
                        (sel.callbacks.on_cite_selection)(page, ref_label.clone());
                    }
                }));
            }

            if let Some(id) = import_id {
                let short = truncate_label(&id, 28);
                let weak = Rc::downgrade(self);
                menu_box.append(&menu_button(
                    &format!("Import BibTeX ({short})"),
                    move || {
                        if let Some(sel) = weak.upgrade() {
                            sel.hide_context_menu();
                            (sel.callbacks.on_run_import_citation)(id.clone());
                        }
                    },
                ));
            }
        }

        if sections == 0 {
            return;
        }

        let popover = self.ensure_context_popover();
        popover.set_child(Some(&menu_box));
        popover.set_pointing_to(Some(&gdk::Rectangle::new(
            x.round() as i32,
            y.round() as i32,
            1,
            1,
        )));
        popover.popup();
    }

    fn prompt_highlight_note(
        self: &Rc<Self>,
        page: u32,
        rects: Vec<PageRect>,
        selected_text: String,
    ) {
        let chosen = Rc::new(Cell::new(HighlightColor::Yellow));
        let swatch_row = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(8)
            .halign(gtk::Align::Center)
            .build();
        let mut first: Option<gtk::ToggleButton> = None;
        for color in HighlightColor::ALL {
            let toggle = gtk::ToggleButton::builder()
                .tooltip_text(color.label())
                .active(color == HighlightColor::Yellow)
                .css_classes(["flat", "lemma-pdf-swatch", swatch_css_class(color)])
                .build();
            if let Some(group) = &first {
                toggle.set_group(Some(group));
            } else {
                first = Some(toggle.clone());
            }
            let chosen_ref = chosen.clone();
            toggle.connect_toggled(move |btn| {
                if btn.is_active() {
                    chosen_ref.set(color);
                }
            });
            swatch_row.append(&toggle);
        }

        let entry = gtk::Entry::builder()
            .placeholder_text("Optional note…")
            .hexpand(true)
            .build();

        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(10)
            .build();
        content.append(&swatch_row);
        content.append(&entry);

        let dialog = adw::AlertDialog::builder()
            .heading("Highlight with Note")
            .close_response("cancel")
            .default_response("save")
            .build();
        dialog.add_responses(&[("cancel", "_Cancel"), ("save", "_Highlight")]);
        dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
        dialog.set_extra_child(Some(&content));
        dialog.set_focus(Some(&entry));

        let weak = Rc::downgrade(self);
        let entry_ref = entry.clone();
        dialog.connect_response(None, move |_, response| {
            if response == "save"
                && let Some(sel) = weak.upgrade()
            {
                let note = entry_ref.text().trim().to_string();
                (sel.callbacks.on_highlight)(
                    page,
                    rects.clone(),
                    selected_text.clone(),
                    chosen.get(),
                    note,
                );
                sel.clear();
            }
        });

        let parent: Option<gtk::Widget> = self
            .view
            .root()
            .map(|r| r.upcast())
            .or_else(|| self.state.upgrade().map(|s| s.window.clone().upcast()));
        dialog.present(parent.as_ref());
    }
}

fn menu_button(label: &str, on_click: impl Fn() + 'static) -> gtk::Button {
    let lbl = gtk::Label::builder()
        .label(label)
        .xalign(0.0)
        .hexpand(true)
        .build();
    let btn = gtk::Button::builder()
        .child(&lbl)
        .css_classes(["flat", "lemma-pdf-context-item"])
        .build();
    btn.connect_clicked(move |_| on_click());
    btn
}

fn swatch_css_class(color: HighlightColor) -> &'static str {
    match color {
        HighlightColor::Yellow => "lemma-pdf-swatch-yellow",
        HighlightColor::Green => "lemma-pdf-swatch-green",
        HighlightColor::Blue => "lemma-pdf-swatch-blue",
        HighlightColor::Pink => "lemma-pdf-swatch-pink",
    }
}

fn truncate_label(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// Nearest character index on `text` for drag selection when the pointer leaves the tight
/// [`PageText::hit_char`] tolerance (for instance into page margins or gaps between paragraphs).
fn nearest_char_for_drag(text: &PageText, x_bp: f64, y_bp: f64) -> Option<usize> {
    if !text.has_boxes() || text.lines.is_empty() || !x_bp.is_finite() || !y_bp.is_finite() {
        return None;
    }
    let best_line = text
        .lines
        .iter()
        .filter(|l| l.bbox.2 > l.bbox.0 && l.bbox.3 > l.bbox.1)
        .min_by(|a, b| {
            let dy_a = interval_dist(y_bp, a.bbox.1, a.bbox.3);
            let dy_b = interval_dist(y_bp, b.bbox.1, b.bbox.3);
            let dx_a = interval_dist(x_bp, a.bbox.0, a.bbox.2);
            let dx_b = interval_dist(x_bp, b.bbox.0, b.bbox.2);
            dy_a.total_cmp(&dy_b).then_with(|| dx_a.total_cmp(&dx_b))
        })?;
    if x_bp <= best_line.bbox.0 {
        return Some(best_line.start);
    }
    if x_bp >= best_line.bbox.2 {
        return Some(best_line.end.saturating_sub(1).max(best_line.start));
    }
    (best_line.start..best_line.end)
        .filter(|&i| {
            let b = text.boxes[i];
            b.2 > b.0 || b.3 > b.1
        })
        .min_by(|&i, &j| {
            let bi = text.boxes[i];
            let bj = text.boxes[j];
            let ci = 0.5 * (bi.0 + bi.2);
            let cj = 0.5 * (bj.0 + bj.2);
            (x_bp - ci).abs().total_cmp(&(x_bp - cj).abs())
        })
        .or(Some(best_line.start))
}

fn interval_dist(v: f64, lo: f64, hi: f64) -> f64 {
    if v < lo {
        lo - v
    } else if v > hi {
        v - hi
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_page_text() -> PageText {
        let mut chars = Vec::new();
        let mut boxes = Vec::new();
        for (row, line) in ["Hello world", "Second line"].iter().enumerate() {
            let y1 = 100.0 + row as f64 * 20.0;
            let y2 = y1 + 10.0;
            for (col, ch) in line.chars().enumerate() {
                let x1 = 50.0 + col as f64 * 6.0;
                chars.push(ch);
                boxes.push((x1, y1, x1 + 6.0, y2));
            }
            if row == 0 {
                chars.push('\n');
                boxes.push((0.0, 0.0, 0.0, 0.0));
            }
        }
        PageText::from_parts(chars, boxes)
    }

    #[test]
    fn nearest_char_for_drag_handles_margins_and_gaps() {
        let text = sample_page_text();
        // Far left margin of line 0 -> first char of line 0 ('H', index 0).
        assert_eq!(nearest_char_for_drag(&text, 5.0, 105.0), Some(0));
        // Far right margin of line 0 -> last char of line 0 ('d', index 10).
        assert_eq!(nearest_char_for_drag(&text, 500.0, 105.0), Some(10));
        // Below line 1, right margin -> last char of line 1 ('e', index 22).
        assert_eq!(nearest_char_for_drag(&text, 500.0, 200.0), Some(22));
        // Left margin of line 1 -> first char of line 1 ('S', index 12).
        assert_eq!(nearest_char_for_drag(&text, 10.0, 125.0), Some(12));
    }

    #[test]
    fn truncate_label_respects_char_limit() {
        assert_eq!(truncate_label("arXiv:2301.01234", 28), "arXiv:2301.01234");
        assert_eq!(
            truncate_label("10.1007/very-long-doi-identifier-string", 12),
            "10.1007/ver…"
        );
    }
}
