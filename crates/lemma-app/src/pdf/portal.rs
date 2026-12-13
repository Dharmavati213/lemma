//! Pinned theorem / definition / equation portal strip for the PDF pane.
//!
//! A collapsible horizontal tray tucked above the PDF view that stays hidden while empty. Each
//! pinned item renders a crisp, cropped [`gdk::Texture`] via [`lemma_pdf::CropReq`] and provides
//! one-click jump, cite, and unpin actions.

use super::page_picture::PagePicture;
use crate::build_ui::install_css_once;
use adw::prelude::*;
use gtk::{gdk, glib, graphene};
use lemma_pdf::CropReq;
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::Duration;

/// Maximum number of pinned items kept in the portal strip at once (oldest is evicted when full).
pub const MAX_PINNED: usize = 6;

/// Base ID for [`CropReq::id`] allocated by [`Portal`], keeping portal crop responses cleanly
/// separated from link/hover crop IDs when routing [`lemma_pdf::PdfEvent::RenderedCrop`].
pub const PORTAL_CROP_ID_BASE: u64 = 1u64 << 62;

/// Maximum logical width of a pinned card's crop area (keeps cards under ~380 px total width).
const MAX_CROP_WIDTH: f64 = 364.0;
/// Maximum logical height of a pinned card's crop area (keeps crop area under ~170 px tall).
const MAX_CROP_HEIGHT: f64 = 160.0;
/// Upper bound on logical magnification so tiny equations are not blown up excessively.
const MAX_LOGICAL_SCALE: f64 = 1.25;
/// Maximum simultaneous crop requests sent to the worker (leaves headroom inside the worker's
/// `MAX_PENDING_CROPS = 4` queue for interactive hover previews).
const MAX_IN_FLIGHT_CROPS: usize = 3;
/// Duration of the subtle attention highlight when re-pinning an already pinned item.
const ATTENTION_DURATION: Duration = Duration::from_millis(550);
/// Safety fallback delay before dispatching additional queued crops if an in-flight crop was
/// silently skipped by the worker (e.g. a page removed after a rebuild).
const CROP_FALLBACK_DELAY: Duration = Duration::from_millis(400);

const CSS: &str = "
.lemma-portal {
  background-color: var(--window-bg-color);
  border-bottom: 1px solid var(--border-color);
}
.lemma-portal-header {
  padding: 2px 6px;
  min-height: 26px;
}
.lemma-portal-toggle {
  min-height: 22px;
  padding: 1px 6px;
  font-size: 0.85em;
  font-weight: 600;
}
.lemma-portal-clear {
  min-height: 22px;
  padding: 1px 8px;
  font-size: 0.82em;
}
.lemma-portal-cards {
  padding: 4px 8px 8px 8px;
}
.lemma-portal-card {
  border: 1px solid var(--border-color);
  border-radius: 8px;
  background-color: var(--card-bg-color);
  padding: 4px 6px 6px 6px;
  transition: box-shadow 200ms ease, border-color 200ms ease;
}
.lemma-portal-card.attention {
  border-color: var(--accent-color);
  box-shadow: 0 0 0 2px color-mix(in srgb, var(--accent-color) 35%, transparent);
}
.lemma-portal-card-header {
  margin-bottom: 4px;
}
.lemma-portal-card-title {
  font-weight: 600;
  font-size: 0.86em;
}
.lemma-portal-card-page {
  margin-left: 2px;
  margin-right: 4px;
}
.lemma-portal-card-header button {
  min-height: 22px;
  min-width: 22px;
  padding: 2px;
}
.lemma-portal-crop-frame {
  border-radius: 4px;
  background-color: white;
  border: 1px solid alpha(black, 0.08);
  padding: 2px;
}
.lemma-portal.dark-pages .lemma-portal-crop-frame {
  background-color: #1c1c1e;
  border: 1px solid alpha(white, 0.12);
}
.lemma-portal-card pagepicture {
  border-radius: 3px;
}
";

/// Returns `true` if `id` belongs to the [`Portal`] crop ID range (`>= PORTAL_CROP_ID_BASE`).
#[inline]
pub fn is_portal_crop_id(id: u64) -> bool {
    id >= PORTAL_CROP_ID_BASE
}

/// Serializable description of a pinned region in a PDF, storable per PDF tab.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PinnedSpec {
    /// 0-based page index.
    pub page: u32,
    /// Human-readable page label (e.g. `"4"` or `"iv"`).
    pub page_label: String,
    /// Display title (e.g. `"Theorem 2.3"` or `"Eq. (14)"`).
    pub label: String,
    /// `(x, y, width, height)` in bp, top-left origin.
    pub region_bp: (f64, f64, f64, f64),
}

/// Callbacks connecting [`Portal`] to the PDF controller and editor.
pub struct PortalCallbacks {
    /// Sends a [`CropReq`] to the PDF render thread.
    pub request_crop: Rc<dyn Fn(CropReq)>,
    /// Jumps the PDF view to `(page, y_bp)`.
    pub on_jump: Rc<dyn Fn(u32, f64)>,
    /// Inserts or copies a citation/reference for `label`.
    pub on_cite: Rc<dyn Fn(String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CropState {
    Pending,
    InFlight(u64),
    Ready,
}

struct PinnedCard {
    id: u64,
    spec: PinnedSpec,
    crop_state: CropState,
    root: gtk::Box,
    page_label_widget: gtk::Label,
    picture: PagePicture,
    attention_timer: Option<glib::SourceId>,
}

/// Collapsible strip of pinned theorem / definition / equation crops above the PDF view.
pub struct Portal {
    self_weak: Weak<Self>,
    callbacks: PortalCallbacks,
    root: gtk::Box,
    toggle_button: gtk::Button,
    toggle_icon: gtk::Image,
    header_label: gtk::Label,
    revealer: gtk::Revealer,
    scroller: gtk::ScrolledWindow,
    cards_box: gtk::Box,
    collapsed: Cell<bool>,
    generation: Cell<u64>,
    dark: Cell<bool>,
    device_scale: Cell<f64>,
    next_card_id: Cell<u64>,
    next_crop_seq: Cell<u64>,
    cards: RefCell<Vec<PinnedCard>>,
    fallback_timer: RefCell<Option<glib::SourceId>>,
}

impl Portal {
    /// Creates a new [`Portal`] strip (initially empty and hidden).
    pub fn new(callbacks: PortalCallbacks) -> Rc<Self> {
        install_css_once("pdf-portal", CSS);

        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(0)
            .visible(false)
            .css_classes(["lemma-portal"])
            .build();

        // Compact header bar: chevron + "Pinned References (N)" on left, "Clear All" on right.
        let header = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .css_classes(["lemma-portal-header"])
            .build();

        let toggle_icon = gtk::Image::from_icon_name("pan-down-symbolic");
        let header_label = gtk::Label::builder()
            .label("Pinned References (0)")
            .xalign(0.0)
            .build();
        let toggle_content = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(4)
            .build();
        toggle_content.append(&toggle_icon);
        toggle_content.append(&header_label);

        let toggle_button = gtk::Button::builder()
            .child(&toggle_content)
            .css_classes(["flat", "lemma-portal-toggle"])
            .tooltip_text("Collapse pinned references")
            .build();
        toggle_button.update_property(&[gtk::accessible::Property::Label(
            "Collapse pinned references",
        )]);

        let spacer = gtk::Box::builder().hexpand(true).build();

        let clear_button = gtk::Button::builder()
            .label("Clear All")
            .css_classes(["flat", "lemma-portal-clear"])
            .tooltip_text("Unpin all references")
            .build();
        clear_button.update_property(&[gtk::accessible::Property::Label(
            "Clear all pinned references",
        )]);

        header.append(&toggle_button);
        header.append(&spacer);
        header.append(&clear_button);

        // Horizontally scrollable card strip inside a smooth Revealer.
        let cards_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(8)
            .css_classes(["lemma-portal-cards"])
            .build();

        let scroller = gtk::ScrolledWindow::builder()
            .vscrollbar_policy(gtk::PolicyType::Never)
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .propagate_natural_height(true)
            .child(&cards_box)
            .css_classes(["lemma-portal-scroller"])
            .build();

        let revealer = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideDown)
            .transition_duration(150)
            .reveal_child(true)
            .child(&scroller)
            .build();

        root.append(&header);
        root.append(&revealer);

        Rc::new_cyclic(|weak: &Weak<Self>| {
            let weak_toggle = weak.clone();
            toggle_button.connect_clicked(move |_| {
                if let Some(portal) = weak_toggle.upgrade() {
                    portal.set_collapsed(!portal.collapsed.get());
                }
            });

            let weak_clear = weak.clone();
            clear_button.connect_clicked(move |_| {
                if let Some(portal) = weak_clear.upgrade() {
                    portal.unpin_all();
                }
            });

            Self {
                self_weak: weak.clone(),
                callbacks,
                root,
                toggle_button,
                toggle_icon,
                header_label,
                revealer,
                scroller,
                cards_box,
                collapsed: Cell::new(false),
                generation: Cell::new(0),
                dark: Cell::new(false),
                device_scale: Cell::new(1.0),
                next_card_id: Cell::new(1),
                next_crop_seq: Cell::new(0),
                cards: RefCell::new(Vec::new()),
                fallback_timer: RefCell::new(None),
            }
        })
    }

    /// Returns the outer container widget (hidden whenever zero items are pinned).
    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    /// Updates the current document generation, dark-page mode, and HiDPI scale, and re-requests
    /// crops for all currently pinned items.
    pub fn set_document(&self, generation: u64, dark: bool, device_scale: f64) {
        self.generation.set(generation);
        self.device_scale.set(sanitize_scale(device_scale));
        self.apply_dark_style(dark);
        self.requeue_all_crops();
    }

    /// Updates dark-page styling on the strip and its cards, re-requesting crops in the new mode.
    pub fn set_dark(&self, dark: bool) {
        let changed = self.dark.get() != dark;
        self.apply_dark_style(dark);
        if changed {
            self.requeue_all_crops();
        }
    }

    /// Pins `spec` into the strip.
    ///
    /// If an item with the same `(page, label)` is already pinned, expands the strip, brings the
    /// existing card into view with a brief highlight, and updates its region if changed.
    /// Otherwise appends a new card, evicting the oldest card if [`MAX_PINNED`] would be exceeded.
    pub fn pin(&self, spec: PinnedSpec) {
        self.set_collapsed(false);

        // Deduplicate on `(page, label)`.
        let existing_id = {
            let mut cards = self.cards.borrow_mut();
            if let Some(card) = cards
                .iter_mut()
                .find(|c| c.spec.page == spec.page && c.spec.label == spec.label)
            {
                let region_changed = card.spec.region_bp != spec.region_bp;
                if card.spec.page_label != spec.page_label {
                    card.page_label_widget
                        .set_text(&format!("p. {}", spec.page_label));
                }
                card.spec = spec.clone();
                if region_changed {
                    let (rw, rh, display_w, _) =
                        crop_metrics(card.spec.region_bp, self.device_scale.get());
                    card.picture.set_page_size((rw, rh));
                    card.picture.set_fixed_width(Some(display_w));
                    card.picture.set_texture(None);
                    card.crop_state = CropState::Pending;
                }
                Some((card.id, region_changed))
            } else {
                None
            }
        };

        if let Some((card_id, region_changed)) = existing_id {
            self.highlight_card(card_id);
            if region_changed {
                self.drain_crop_queue(false);
            }
            return;
        }

        // Enforce MAX_PINNED by dropping the oldest card when full.
        {
            let mut cards = self.cards.borrow_mut();
            while cards.len() >= MAX_PINNED {
                let mut oldest = cards.remove(0);
                cancel_timer(&mut oldest.attention_timer);
                self.cards_box.remove(&oldest.root);
            }
            let card = self.build_card(spec);
            self.cards_box.append(&card.root);
            cards.push(card);
        }

        self.sync_header_and_visibility();
        self.drain_crop_queue(false);
    }

    /// Delivers a rendered crop texture from [`lemma_pdf::PdfEvent::RenderedCrop`] to its card.
    pub fn crop_arrived(&self, req: CropReq, texture: &gdk::Texture) {
        if req.generation != self.generation.get() {
            return;
        }
        let matched = {
            let mut cards = self.cards.borrow_mut();
            if let Some(card) = cards
                .iter_mut()
                .find(|c| c.crop_state == CropState::InFlight(req.id))
            {
                card.picture.set_page_texture(Some(texture), req.dark);
                card.crop_state = CropState::Ready;
                true
            } else {
                false
            }
        };
        if matched {
            self.drain_crop_queue(false);
        }
    }

    /// Unpins every item and hides the strip.
    pub fn unpin_all(&self) {
        stop_timer(&self.fallback_timer);
        {
            let mut cards = self.cards.borrow_mut();
            for mut card in cards.drain(..) {
                cancel_timer(&mut card.attention_timer);
                self.cards_box.remove(&card.root);
            }
        }
        self.sync_header_and_visibility();
    }

    /// Snapshots all currently pinned specs in order (for saving per PDF tab).
    pub fn snapshot_specs(&self) -> Vec<PinnedSpec> {
        self.cards.borrow().iter().map(|c| c.spec.clone()).collect()
    }

    /// Replaces the strip's contents with `specs` (for restoring when switching PDF tabs).
    pub fn restore_specs(&self, specs: Vec<PinnedSpec>) {
        stop_timer(&self.fallback_timer);
        {
            let mut cards = self.cards.borrow_mut();
            for mut card in cards.drain(..) {
                cancel_timer(&mut card.attention_timer);
                self.cards_box.remove(&card.root);
            }
            for spec in dedup_and_cap_specs(specs, MAX_PINNED) {
                let card = self.build_card(spec);
                self.cards_box.append(&card.root);
                cards.push(card);
            }
        }
        self.sync_header_and_visibility();
        self.drain_crop_queue(false);
    }

    /// Returns the number of currently pinned items.
    pub fn count(&self) -> usize {
        self.cards.borrow().len()
    }

    // ----- internal helpers -----

    fn apply_dark_style(&self, dark: bool) {
        self.dark.set(dark);
        if dark {
            self.root.add_css_class("dark-pages");
        } else {
            self.root.remove_css_class("dark-pages");
        }
        for card in self.cards.borrow().iter() {
            card.picture.set_dark(dark);
        }
    }

    fn set_collapsed(&self, collapsed: bool) {
        if self.collapsed.replace(collapsed) == collapsed {
            return;
        }
        self.revealer.set_reveal_child(!collapsed);
        let (icon, tip) = if collapsed {
            ("pan-end-symbolic", "Expand pinned references")
        } else {
            ("pan-down-symbolic", "Collapse pinned references")
        };
        self.toggle_icon.set_icon_name(Some(icon));
        self.toggle_button.set_tooltip_text(Some(tip));
        self.toggle_button
            .update_property(&[gtk::accessible::Property::Label(tip)]);
    }

    fn sync_header_and_visibility(&self) {
        let count = self.cards.borrow().len();
        self.header_label
            .set_text(&format!("Pinned References ({count})"));
        self.root.set_visible(count > 0);
    }

    fn alloc_card_id(&self) -> u64 {
        let id = self.next_card_id.get();
        self.next_card_id.set(id.wrapping_add(1).max(1));
        id
    }

    fn alloc_crop_id(&self) -> u64 {
        let seq = self.next_crop_seq.get();
        let next = seq.wrapping_add(1) & (PORTAL_CROP_ID_BASE - 1);
        self.next_crop_seq.set(next);
        PORTAL_CROP_ID_BASE | seq
    }

    fn build_card(&self, spec: PinnedSpec) -> PinnedCard {
        let card_id = self.alloc_card_id();
        let dark = self.dark.get();
        let (rw, rh, display_w, _) = crop_metrics(spec.region_bp, self.device_scale.get());

        let card_root = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(0)
            .valign(gtk::Align::Start)
            .css_classes(["card", "lemma-portal-card"])
            .build();

        // Card header: bold label + dim page label + Jump + Cite + Close buttons.
        let header = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(2)
            .css_classes(["lemma-portal-card-header"])
            .build();

        let title_label = gtk::Label::builder()
            .label(&spec.label)
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(pango::EllipsizeMode::End)
            .max_width_chars(26)
            .tooltip_text(&spec.label)
            .css_classes(["lemma-portal-card-title"])
            .build();

        let page_label_widget = gtk::Label::builder()
            .label(format!("p. {}", spec.page_label))
            .css_classes(["caption", "dim-label", "lemma-portal-card-page"])
            .build();

        let jump_button = gtk::Button::builder()
            .icon_name("go-jump-symbolic")
            .css_classes(["flat"])
            .tooltip_text("Jump to location")
            .build();
        jump_button.update_property(&[gtk::accessible::Property::Label(&format!(
            "Jump to {}",
            spec.label
        ))]);
        {
            let weak = self.self_weak.clone();
            jump_button.connect_clicked(move |_| {
                if let Some(portal) = weak.upgrade() {
                    portal.trigger_jump(card_id);
                }
            });
        }

        let cite_button = gtk::Button::builder()
            .icon_name("edit-copy-symbolic")
            .css_classes(["flat"])
            .tooltip_text("Insert or copy reference")
            .build();
        cite_button.update_property(&[gtk::accessible::Property::Label(&format!(
            "Cite {}",
            spec.label
        ))]);
        {
            let weak = self.self_weak.clone();
            cite_button.connect_clicked(move |_| {
                if let Some(portal) = weak.upgrade() {
                    portal.trigger_cite(card_id);
                }
            });
        }

        let close_button = gtk::Button::builder()
            .icon_name("window-close-symbolic")
            .css_classes(["flat"])
            .tooltip_text("Unpin")
            .build();
        close_button.update_property(&[gtk::accessible::Property::Label(&format!(
            "Unpin {}",
            spec.label
        ))]);
        {
            let weak = self.self_weak.clone();
            close_button.connect_clicked(move |_| {
                if let Some(portal) = weak.upgrade() {
                    portal.unpin_card(card_id);
                }
            });
        }

        header.append(&title_label);
        header.append(&page_label_widget);
        header.append(&jump_button);
        header.append(&cite_button);
        header.append(&close_button);

        // Crop area: PagePicture displaying the rendered crop texture.
        let picture = PagePicture::new();
        picture.set_page_size((rw, rh));
        picture.set_fixed_width(Some(display_w));
        picture.set_dark(dark);
        picture.set_halign(gtk::Align::Center);
        picture.set_valign(gtk::Align::Center);

        let crop_frame = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .halign(gtk::Align::Fill)
            .valign(gtk::Align::Center)
            .tooltip_text("Click to jump to location")
            .css_classes(["lemma-portal-crop-frame"])
            .build();
        crop_frame.set_overflow(gtk::Overflow::Hidden);
        crop_frame.set_cursor_from_name(Some("pointer"));
        crop_frame.append(&picture);

        let click = gtk::GestureClick::builder().button(1).build();
        {
            let weak = self.self_weak.clone();
            click.connect_released(move |gesture, _, _, _| {
                if let Some(portal) = weak.upgrade() {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    portal.trigger_jump(card_id);
                }
            });
        }
        crop_frame.add_controller(click);

        card_root.append(&header);
        card_root.append(&crop_frame);

        PinnedCard {
            id: card_id,
            spec,
            crop_state: CropState::Pending,
            root: card_root,
            page_label_widget,
            picture,
            attention_timer: None,
        }
    }

    fn trigger_jump(&self, card_id: u64) {
        let target = self
            .cards
            .borrow()
            .iter()
            .find(|c| c.id == card_id)
            .map(|c| (c.spec.page, c.spec.region_bp.1));
        if let Some((page, y_bp)) = target {
            (self.callbacks.on_jump)(page, y_bp);
        }
    }

    fn trigger_cite(&self, card_id: u64) {
        let label = self
            .cards
            .borrow()
            .iter()
            .find(|c| c.id == card_id)
            .map(|c| c.spec.label.clone());
        if let Some(label) = label {
            (self.callbacks.on_cite)(label);
        }
    }

    fn unpin_card(&self, card_id: u64) {
        let removed = {
            let mut cards = self.cards.borrow_mut();
            if let Some(pos) = cards.iter().position(|c| c.id == card_id) {
                let mut card = cards.remove(pos);
                cancel_timer(&mut card.attention_timer);
                self.cards_box.remove(&card.root);
                true
            } else {
                false
            }
        };
        if removed {
            self.sync_header_and_visibility();
            self.drain_crop_queue(false);
        }
    }

    fn highlight_card(&self, card_id: u64) {
        let card_root = {
            let mut cards = self.cards.borrow_mut();
            let Some(card) = cards.iter_mut().find(|c| c.id == card_id) else {
                return;
            };
            cancel_timer(&mut card.attention_timer);
            card.root.add_css_class("attention");

            let weak = self.self_weak.clone();
            let timer = glib::timeout_add_local_once(ATTENTION_DURATION, move || {
                if let Some(portal) = weak.upgrade() {
                    let mut cards = portal.cards.borrow_mut();
                    if let Some(card) = cards.iter_mut().find(|c| c.id == card_id) {
                        card.attention_timer = None;
                        card.root.remove_css_class("attention");
                    }
                }
            });
            card.attention_timer = Some(timer);
            card.root.clone()
        };

        // Scroll the horizontal strip so the highlighted card is visible.
        if let Some(pt) = card_root.compute_point(&self.cards_box, &graphene::Point::zero()) {
            let adj = self.scroller.hadjustment();
            let left = f64::from(pt.x());
            let right = left + f64::from(card_root.width());
            let view_left = adj.value();
            let view_right = view_left + adj.page_size();
            if left < view_left {
                adj.set_value(left);
            } else if right > view_right && adj.page_size() > 0.0 {
                adj.set_value((right - adj.page_size()).max(0.0));
            }
        }
    }

    fn requeue_all_crops(&self) {
        stop_timer(&self.fallback_timer);
        let scale = self.device_scale.get();
        {
            let mut cards = self.cards.borrow_mut();
            for card in cards.iter_mut() {
                let (rw, rh, display_w, _) = crop_metrics(card.spec.region_bp, scale);
                card.picture.set_page_size((rw, rh));
                card.picture.set_fixed_width(Some(display_w));
                card.crop_state = CropState::Pending;
            }
        }
        self.drain_crop_queue(false);
    }

    /// Dispatches queued crop requests without overflowing the worker's pending-crop bound.
    fn drain_crop_queue(&self, force_one: bool) {
        let generation = self.generation.get();
        if generation == 0 {
            stop_timer(&self.fallback_timer);
            return;
        }
        let dark = self.dark.get();
        let device_scale = self.device_scale.get();

        let (requests, has_pending) = {
            let mut cards = self.cards.borrow_mut();
            let mut in_flight = cards
                .iter()
                .filter(|c| matches!(c.crop_state, CropState::InFlight(_)))
                .count();
            let limit = if force_one {
                in_flight.saturating_add(1)
            } else {
                MAX_IN_FLIGHT_CROPS
            };

            let mut requests = Vec::new();
            for card in cards.iter_mut() {
                if in_flight >= limit {
                    break;
                }
                if card.crop_state == CropState::Pending {
                    let crop_id = self.alloc_crop_id();
                    let (_, _, _, render_scale) = crop_metrics(card.spec.region_bp, device_scale);
                    card.crop_state = CropState::InFlight(crop_id);
                    requests.push(CropReq {
                        id: crop_id,
                        generation,
                        page: card.spec.page,
                        region_bp: card.spec.region_bp,
                        scale: render_scale,
                        dark,
                    });
                    in_flight += 1;
                }
            }
            let has_pending = cards.iter().any(|c| c.crop_state == CropState::Pending);
            (requests, has_pending)
        };

        if has_pending {
            self.arm_fallback_timer();
        } else {
            stop_timer(&self.fallback_timer);
        }

        for req in requests {
            (self.callbacks.request_crop)(req);
        }
    }

    fn arm_fallback_timer(&self) {
        if self.fallback_timer.borrow().is_some() {
            return;
        }
        let weak = self.self_weak.clone();
        let timer = glib::timeout_add_local_once(CROP_FALLBACK_DELAY, move || {
            if let Some(portal) = weak.upgrade() {
                portal.fallback_timer.take();
                portal.drain_crop_queue(true);
            }
        });
        self.fallback_timer.replace(Some(timer));
    }
}

/// Computes `(clamped_rw_bp, clamped_rh_bp, display_width_px, render_scale_px_per_bp)` for a crop
/// region so it fits cleanly within [`MAX_CROP_WIDTH`] × [`MAX_CROP_HEIGHT`] at crisp HiDPI scale.
fn crop_metrics(region_bp: (f64, f64, f64, f64), device_scale: f64) -> (f64, f64, i32, f64) {
    let rw = if region_bp.2.is_finite() && region_bp.2 > 1.0 {
        region_bp.2
    } else {
        1.0
    };
    let rh = if region_bp.3.is_finite() && region_bp.3 > 1.0 {
        region_bp.3
    } else {
        1.0
    };
    let logical_scale = (MAX_CROP_WIDTH / rw)
        .min(MAX_CROP_HEIGHT / rh)
        .min(MAX_LOGICAL_SCALE);
    let display_w = (rw * logical_scale).round().clamp(16.0, MAX_CROP_WIDTH) as i32;
    let render_scale = (logical_scale * sanitize_scale(device_scale)).clamp(0.5, 4.0);
    (rw, rh, display_w, render_scale)
}

fn sanitize_scale(scale: f64) -> f64 {
    if scale.is_finite() && scale >= 1.0 {
        scale.min(4.0)
    } else {
        1.0
    }
}

/// Deduplicates `specs` by `(page, label)` (keeping the latest occurrence in order) and caps at
/// `max_items` by keeping the most recent entries.
fn dedup_and_cap_specs(specs: Vec<PinnedSpec>, max_items: usize) -> Vec<PinnedSpec> {
    let mut out: Vec<PinnedSpec> = Vec::with_capacity(specs.len().min(max_items));
    for spec in specs {
        if let Some(existing) = out
            .iter_mut()
            .find(|s| s.page == spec.page && s.label == spec.label)
        {
            *existing = spec;
        } else {
            if out.len() >= max_items {
                out.remove(0);
            }
            out.push(spec);
        }
    }
    out
}

fn cancel_timer(slot: &mut Option<glib::SourceId>) {
    if let Some(id) = slot.take() {
        id.remove();
    }
}

fn stop_timer(slot: &RefCell<Option<glib::SourceId>>) {
    if let Some(id) = slot.take() {
        id.remove();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(page: u32, label: &str) -> PinnedSpec {
        PinnedSpec {
            page,
            page_label: (page + 1).to_string(),
            label: label.to_string(),
            region_bp: (72.0, 120.0, 400.0, 100.0),
        }
    }

    #[test]
    fn crop_id_range_check() {
        assert!(!is_portal_crop_id(0));
        assert!(!is_portal_crop_id(42));
        assert!(!is_portal_crop_id(PORTAL_CROP_ID_BASE - 1));
        assert!(is_portal_crop_id(PORTAL_CROP_ID_BASE));
        assert!(is_portal_crop_id(PORTAL_CROP_ID_BASE | 17));
    }

    #[test]
    fn crop_metrics_fit_within_card_bounds() {
        // Wide theorem
        let (_, _, w, s) = crop_metrics((50.0, 100.0, 420.0, 120.0), 2.0);
        assert!(w <= MAX_CROP_WIDTH as i32);
        assert!((f64::from(w) * (120.0 / 420.0)) <= MAX_CROP_HEIGHT + 1.0);
        assert!(s > 1.5 && s <= 4.0);

        // Tall theorem constrained by height
        let (_, _, w_tall, _) = crop_metrics((50.0, 100.0, 400.0, 320.0), 1.0);
        assert!((f64::from(w_tall) * (320.0 / 400.0)) <= MAX_CROP_HEIGHT + 1.0);

        // Small inline formula capped at MAX_LOGICAL_SCALE
        let (_, _, w_small, _) = crop_metrics((50.0, 100.0, 100.0, 30.0), 1.0);
        assert_eq!(w_small, 125);

        // Degenerate zero/NaN region does not panic
        let (rw, rh, w_bad, s_bad) = crop_metrics((0.0, 0.0, f64::NAN, -5.0), f64::NAN);
        assert_eq!((rw, rh), (1.0, 1.0));
        assert!(w_bad >= 16);
        assert!(s_bad.is_finite() && s_bad >= 0.5);
    }

    #[test]
    fn dedup_and_cap_preserves_latest_and_evicts_oldest() {
        let mut items: Vec<PinnedSpec> = (0..8).map(|i| spec(i, &format!("Theorem {i}"))).collect();
        // Duplicate of Theorem 7 with updated page_label
        let mut updated = spec(7, "Theorem 7");
        updated.page_label = "vii".to_string();
        items.push(updated);

        let kept = dedup_and_cap_specs(items, MAX_PINNED);
        assert_eq!(kept.len(), MAX_PINNED);
        assert_eq!(kept[0].label, "Theorem 2");
        assert_eq!(kept[MAX_PINNED - 1].label, "Theorem 7");
        assert_eq!(kept[MAX_PINNED - 1].page_label, "vii");
    }
}
