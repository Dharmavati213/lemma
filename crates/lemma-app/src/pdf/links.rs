//! Smart math reference and hyperlink hover preview engine for the PDF pane.
//!
//! Combines PDF hyperlinks (`PdfCmd::Links`, fetched once per page and generation) with plain-text
//! mathematical cross-references and bibliography citations detected via `lemma_pdf::MathIndex`
//! and `lemma_pdf::find_reference_at` (so hovering `Theorem 8.3`, `(3.2)`, or `[Har77]` works even
//! in PDFs compiled without `hyperref`).
//!
//! - **Pointer:** over a PDF link or a resolvable plain-text math reference, the pointer becomes a
//!   hand (and plain-text references show a subtle underline via `PdfView::set_hovered_ref`).
//!   Resting for `[preview] delay_ms` opens a sioyek-style popover showing the destination: either
//!   the target `MathItem`'s exact statement bounding box or about a quarter of the target page
//!   around the destination (`preview_region`), rendered crisply via `PdfCmd::RenderCrop` (or
//!   borrowed directly from `PdfView`'s page texture cache when already crisp). A compact footer
//!   below the preview displays the title/page label with one-click **Pin** and **Cite** buttons.
//!   The popover closes after [`LEAVE_GRACE`] once the pointer leaves the target and popover, or on
//!   scrolling, zooming, clicking, key presses, or hiding the view. Web links show their address
//!   as a tooltip.
//! - **Click:** an internal link or resolved plain-text reference scrolls its destination to near
//!   the top of the view ([`JUMP_MARGIN`]) and records where the view was. A web link asks first
//!   ("Open Link?") and then opens with `gtk::UriLauncher`; runs that quit by themselves refuse
//!   (tests route it with [`set_uri_hook`]). Ctrl+click stays inverse search.
//! - **Back:** Alt+Left (`win.goto-back`, through `editor::goto::add_back_handler`) returns from
//!   link jumps while the PDF has the focus, also in a detached PDF window; so do Backspace in
//!   the view and the mouse's back button (forward: the mouse's forward button). The history is
//!   the PDF's: a rebuild keeps it, another PDF starts a new one.
//!
//! Hooks: [`install`] once per window (after `pdf_controller::install`).

use super::page_picture::PagePicture;
use super::pdf_controller::ThumbClient;
use super::pdf_view::PdfView;
use super::portal::PinnedSpec;
use crate::build_ui::install_css_once;
use crate::editor::goto;
use crate::window::WindowState;
use adw::prelude::*;
use gtk::gdk;
use lemma_pdf::{
    Anchor, CropReq, DetectedRef, Link, LinkDest, MathIndex, MathItem, PageText, PdfCmd, ThumbReq,
    find_reference_at,
};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

/// How far below the top of the view a link's destination lands, in logical pixels.
pub const JUMP_MARGIN: f64 = 24.0;
/// The preview is never drawn larger than this zoom (it renders a whole page at it).
pub const MAX_PREVIEW_ZOOM: f64 = 2.0;
/// The largest preview, in logical pixels.
pub const MAX_PREVIEW_SIZE: (f64, f64) = (640.0, 300.0);
/// How long the preview stays after the pointer left the link (and the popover).
pub const LEAVE_GRACE: Duration = Duration::from_millis(250);
/// Most entries of the link history.
pub const MAX_HISTORY: usize = 100;
/// The pointer may move this far (logical pixels) between press and release of a link click.
const CLICK_SLOP: f64 = 4.0;
/// Vertical distance (bp) within which a detected reference on the same page as its target is
/// treated as the item's own heading rather than a cross-reference.
const SELF_DEF_Y_TOLERANCE_BP: f64 = 22.0;
/// Maximum [`CropReq::id`] allocated by [`Links`], strictly below `portal::PORTAL_CROP_ID_BASE`
/// (`1u64 << 62`) so `PdfController` can route crop responses unambiguously.
const MAX_LINK_CROP_ID: u64 = (1u64 << 62) - 1;

const CSS: &str = "
popover.lemma-pdf-link-preview > contents { padding: 6px; }
popover.lemma-pdf-link-preview pagepicture { border-radius: 4px; }
popover.lemma-pdf-link-preview pagepicture.dark-pages { box-shadow: 0 0 0 1px alpha(white, 0.12); }
popover.lemma-pdf-link-preview .lemma-pdf-link-footer { margin-top: 4px; }
popover.lemma-pdf-link-preview .lemma-pdf-link-caption { margin-top: 0; }
popover.lemma-pdf-link-preview button.lemma-pdf-link-action {
    min-height: 22px;
    min-width: 22px;
    padding: 2px;
}
";

/// Opens a web address instead of `gtk::UriLauncher` (see [`set_uri_hook`]); returns whether it
/// did.
pub type UriHook = dyn Fn(&str) -> bool;

type PageTextProvider = Rc<dyn Fn(u32) -> Option<Arc<PageText>>>;
type PinHandler = Rc<dyn Fn(PinnedSpec)>;
type CiteHandler = Rc<dyn Fn(String)>;

/// A link under the pointer: page, index in that page's links, and the link.
#[derive(Clone, Debug, PartialEq)]
struct Hit {
    page: u32,
    index: usize,
    link: Link,
}

/// A plain-text mathematical reference or bibliography citation under the pointer, resolved
/// against the current document's [`MathIndex`].
#[derive(Clone, Debug, PartialEq)]
struct MathRefHit {
    page: u32,
    detected: DetectedRef,
    item: MathItem,
}

/// Unified interactive hover target under the pointer in [`PdfView`].
#[derive(Clone, Debug, PartialEq)]
enum HoverTarget {
    Link(Hit),
    MathRef(MathRefHit),
}

impl HoverTarget {
    fn page(&self) -> u32 {
        match self {
            Self::Link(hit) => hit.page,
            Self::MathRef(mref) => mref.page,
        }
    }

    fn index(&self) -> usize {
        match self {
            Self::Link(hit) => hit.index,
            Self::MathRef(mref) => mref.detected.char_range.0,
        }
    }

    fn is_previewable(&self) -> bool {
        match self {
            Self::Link(hit) => matches!(hit.link.dest, LinkDest::Page { .. }),
            Self::MathRef(_) => true,
        }
    }
}

/// Metadata used by the popover's Pin and Cite footer buttons while a preview is shown.
#[derive(Clone, Debug)]
struct PreviewAction {
    pin_spec: PinnedSpec,
    cite_label: Option<String>,
}

/// The links and smart math-reference previews of one window's PDF view (registered with the
/// controller).
pub struct Links {
    state: Weak<WindowState>,
    view: PdfView,
    generation: Cell<u64>,
    links: RefCell<HashMap<u32, Vec<Link>>>,
    requested: RefCell<HashSet<u32>>,
    math_index: RefCell<Option<(u64, Arc<MathIndex>)>>,
    page_text_provider: RefCell<Option<PageTextProvider>>,
    on_pin: RefCell<Option<PinHandler>>,
    on_cite: RefCell<Option<CiteHandler>>,
    crop_seq: Cell<u64>,
    hovered: RefCell<Option<HoverTarget>>,
    hover_timer: RefCell<Option<glib::SourceId>>,
    leave_timer: RefCell<Option<glib::SourceId>>,
    in_popover: Cell<bool>,
    preview: RefCell<Option<Preview>>,
    /// Where the view was before each link jump (most recent last), and after each Back.
    back: RefCell<Vec<Anchor>>,
    forward: RefCell<Vec<Anchor>>,
    /// The button and point of the press a release may complete into a click.
    press: Cell<Option<(u32, f64, f64)>>,
    uri_hook: RefCell<Option<Box<UriHook>>>,
    uri_dialog: RefCell<Option<adw::AlertDialog>>,
}

/// The preview popover (created on the first hover).
struct Preview {
    popover: gtk::Popover,
    picture: PagePicture,
    caption: gtk::Label,
    cite_button: gtk::Button,
    /// The link or plain-text reference currently shown.
    shown: RefCell<Option<HoverTarget>>,
    /// Metadata for the Pin and Cite buttons while shown.
    shown_action: RefCell<Option<PreviewAction>>,
    /// The thumbnail asked for, until it arrives (fallback / backward-compatible path).
    want: Cell<Option<ThumbReq>>,
    /// The cropped region asked for via `PdfCmd::RenderCrop`, until it arrives.
    want_crop: Cell<Option<CropReq>>,
    /// The view's scroll position when it was shown (scrolling hides it).
    scroll: Cell<(f64, f64)>,
    /// The view's zoom when it was shown (zooming hides it).
    zoom: Cell<f64>,
}

impl Links {
    fn state(&self) -> Option<Rc<WindowState>> {
        self.state.upgrade()
    }

    fn send(&self, cmd: PdfCmd) {
        if let Some(state) = self.state()
            && let Some(pdf) = state.pdf.get()
        {
            pdf.send(cmd);
        }
    }

    fn alloc_crop_id(&self) -> u64 {
        let next = self.crop_seq.get().wrapping_add(1) & MAX_LINK_CROP_ID;
        let id = if next == 0 { 1 } else { next };
        self.crop_seq.set(id);
        id
    }

    fn current_math_index(&self) -> Option<Arc<MathIndex>> {
        let current_gen = self.generation.get();
        let guard = self.math_index.borrow();
        let (index_gen, index) = guard.as_ref()?;
        (*index_gen == current_gen).then(|| Arc::clone(index))
    }

    fn page_label(&self, page: u32) -> String {
        self.state()
            .and_then(|s| {
                s.pdf
                    .get()
                    .and_then(|p| p.strip().map(|s| s.page_label(page)))
            })
            .unwrap_or_else(|| (page + 1).to_string())
    }

    /// Registers a provider returning cached [`PageText`] for a 0-based page (wired by
    /// `PdfController` to `Selection::page_text` so both share the same bounded cache).
    pub(super) fn set_page_text_provider(
        &self,
        f: impl Fn(u32) -> Option<Arc<PageText>> + 'static,
    ) {
        self.page_text_provider.replace(Some(Rc::new(f)));
    }

    /// Registers the handler called when the user clicks the preview popover's **Pin** button.
    pub(super) fn set_pin_handler(&self, f: impl Fn(PinnedSpec) + 'static) {
        self.on_pin.replace(Some(Rc::new(f)));
    }

    /// Registers the handler called when the user clicks the preview popover's **Cite** button.
    pub(super) fn set_cite_handler(&self, f: impl Fn(String) + 'static) {
        self.on_cite.replace(Some(Rc::new(f)));
    }

    /// Stores the document-wide [`MathIndex`] built by the worker (`PdfEvent::MathIndex`).
    pub(super) fn math_index_arrived(&self, generation: u64, index: Arc<MathIndex>) {
        if generation != self.generation.get() {
            return;
        }
        self.math_index.replace(Some((generation, index)));
    }

    /// Delivers a crisp cropped preview texture (`PdfEvent::RenderedCrop`).
    pub(super) fn crop_arrived(&self, req: CropReq, texture: &gdk::Texture) {
        if req.generation != self.generation.get() {
            return;
        }
        let preview = self.preview.borrow();
        let Some(preview) = preview.as_ref() else {
            return;
        };
        let matches = preview
            .want_crop
            .get()
            .is_some_and(|wanted| wanted.id == req.id && wanted.generation == req.generation);
        if !matches {
            return;
        }
        preview.want_crop.set(None);
        preview.picture.set_region(None);
        preview
            .picture
            .set_page_size((req.region_bp.2.max(1.0), req.region_bp.3.max(1.0)));
        preview.picture.set_page_texture(Some(texture), req.dark);
    }

    /// True if widget coordinates `(x, y)` hit a PDF hyperlink or a resolvable plain-text math
    /// reference (used by `selection.rs` so clicks on references jump instead of drag-selecting).
    pub(super) fn has_interactive_hit(&self, x: f64, y: f64) -> bool {
        self.hover_target(x, y).is_some()
    }

    /// Detects and resolves a mathematical cross-reference or citation at `(page, char_idx)`,
    /// excluding self-definitions on the item's own heading line.
    pub(super) fn detected_ref_at(
        &self,
        page: u32,
        char_idx: usize,
    ) -> Option<(DetectedRef, MathItem)> {
        let index = self.current_math_index()?;
        let provider = self.page_text_provider.borrow().clone()?;
        let page_text = provider(page)?;
        let detected = find_reference_at(&page_text, char_idx)?;
        let item = resolve_detected_ref(&index, &detected)?;
        let ref_y = detected
            .span_rects
            .first()
            .map(|r| r.1)
            .or_else(|| page_text.boxes.get(char_idx).map(|b| b.1));
        if is_self_definition(item, page, ref_y, None) {
            return None;
        }
        Some((detected, item.clone()))
    }

    /// Snapshots `(back, forward)` link jump history for saving per PDF tab.
    pub(super) fn history_snapshot(&self) -> (Vec<Anchor>, Vec<Anchor>) {
        (self.back.borrow().clone(), self.forward.borrow().clone())
    }

    /// Restores `(back, forward)` link jump history when switching PDF tabs.
    pub(super) fn restore_history(&self, mut back: Vec<Anchor>, mut forward: Vec<Anchor>) {
        if back.len() > MAX_HISTORY {
            let excess = back.len() - MAX_HISTORY;
            back.drain(..excess);
        }
        if forward.len() > MAX_HISTORY {
            let excess = forward.len() - MAX_HISTORY;
            forward.drain(..excess);
        }
        self.back.replace(back);
        self.forward.replace(forward);
    }

    /// A new generation (or another PDF, unless `rebuilt`): its links are fetched anew. Another
    /// PDF (the root document of another tab) also starts a new history: Back would go to a
    /// page of the old one's numbering.
    pub(super) fn document_changed(&self, generation: u64, rebuilt: bool) {
        self.generation.set(generation);
        if !rebuilt {
            self.back.borrow_mut().clear();
            self.forward.borrow_mut().clear();
        }
        self.links.borrow_mut().clear();
        self.requested.borrow_mut().clear();
        self.math_index.replace(None);
        self.hovered.replace(None);
        self.view.set_cursor(None);
        self.view.set_hovered_ref(None);
        self.hide_preview();
        self.request_visible();
    }

    /// The links of `page` (`PdfEvent::Links`).
    pub(super) fn links_arrived(&self, generation: u64, page: u32, links: Vec<Link>) {
        if generation != self.generation.get() {
            return;
        }
        self.links.borrow_mut().insert(page, links);
    }

    /// Asks for the links of the pages on screen not asked for yet.
    fn request_visible(&self) {
        if self.view.page_count() == 0 || self.generation.get() == 0 {
            return;
        }
        let mut pages: Vec<u32> = Vec::new();
        {
            let mut requested = self.requested.borrow_mut();
            for page in self.view.visible_pages() {
                if requested.insert(page) {
                    pages.push(page);
                }
            }
        }
        for page in pages {
            self.send(PdfCmd::Links { page });
        }
    }

    /// The PDF hyperlink at a point of the view (widget coordinates).
    fn hit(&self, x: f64, y: f64) -> Option<Hit> {
        let (page, x_bp, y_bp) = self.view.page_point(x, y)?;
        let links = self.links.borrow();
        let Some(page_links) = links.get(&page) else {
            drop(links);
            // Not fetched yet (the page just came on screen).
            if self.requested.borrow_mut().insert(page) {
                self.send(PdfCmd::Links { page });
            }
            return None;
        };
        page_links
            .iter()
            .enumerate()
            .rev()
            .find(|(_, l)| {
                let (lx, ly, lw, lh) = l.area;
                x_bp >= lx && x_bp <= lx + lw && y_bp >= ly && y_bp <= ly + lh
            })
            .map(|(index, link)| Hit {
                page,
                index,
                link: link.clone(),
            })
    }

    /// Unified hit test: prefers PDF hyperlinks, falling back to plain-text mathematical
    /// references resolved via [`MathIndex`].
    fn hover_target(&self, x: f64, y: f64) -> Option<HoverTarget> {
        if let Some(hit) = self.hit(x, y) {
            return Some(HoverTarget::Link(hit));
        }
        let (page, x_bp, y_bp) = self.view.page_point(x, y)?;
        let index = self.current_math_index()?;
        let provider = self.page_text_provider.borrow().clone()?;
        let page_text = provider(page)?;
        let char_idx = page_text.hit_char(x_bp, y_bp)?;
        let detected = find_reference_at(&page_text, char_idx)?;
        let item = resolve_detected_ref(&index, &detected)?;
        let ref_y = detected
            .span_rects
            .first()
            .map(|r| r.1)
            .or_else(|| page_text.boxes.get(char_idx).map(|b| b.1));
        if is_self_definition(item, page, ref_y, Some(y_bp)) {
            return None;
        }
        Some(HoverTarget::MathRef(MathRefHit {
            page,
            detected,
            item: item.clone(),
        }))
    }

    /// The rectangle of `hit`'s link in widget coordinates.
    fn hit_rect(&self, hit: &Hit) -> Option<gdk::Rectangle> {
        self.page_rect_to_widget(hit.page, hit.link.area)
    }

    /// The anchor rectangle of `target` in widget coordinates (for positioning the popover).
    fn target_rect(&self, target: &HoverTarget) -> Option<gdk::Rectangle> {
        match target {
            HoverTarget::Link(hit) => self.hit_rect(hit),
            HoverTarget::MathRef(mref) => {
                let rect = *mref.detected.span_rects.first()?;
                self.page_rect_to_widget(mref.page, rect)
            }
        }
    }

    fn page_rect_to_widget(
        &self,
        page: u32,
        (x, y, w, h): (f64, f64, f64, f64),
    ) -> Option<gdk::Rectangle> {
        let (x0, y0) = self.view.widget_point(page, x, y)?;
        let (x1, y1) = self.view.widget_point(page, x + w, y + h)?;
        Some(gdk::Rectangle::new(
            x0.floor() as i32,
            y0.floor() as i32,
            ((x1 - x0).ceil() as i32).max(1),
            ((y1 - y0).ceil() as i32).max(1),
        ))
    }

    // ----- the pointer -----

    fn pointer_moved(self: &Rc<Self>, x: f64, y: f64) {
        let target = self.hover_target(x, y);
        let same = *self.hovered.borrow() == target;
        if same {
            return;
        }
        stop(&self.hover_timer);
        self.view
            .set_cursor_from_name(target.as_ref().map(|_| "pointer"));
        match &target {
            Some(HoverTarget::MathRef(mref)) => {
                self.view
                    .set_hovered_ref(Some((mref.page, mref.detected.span_rects.clone())));
            }
            _ => {
                self.view.set_hovered_ref(None);
            }
        }
        let shown_same = self
            .preview
            .borrow()
            .as_ref()
            .is_some_and(|p| p.shown.borrow().as_ref() == target.as_ref());
        if shown_same {
            stop(&self.leave_timer);
        } else if self.preview_visible() {
            self.start_leave_grace();
        }
        if let Some(t) = &target
            && t.is_previewable()
            && !shown_same
        {
            let delay = self
                .state()
                .map_or(300, |s| u64::from(s.config.preview.delay_ms));
            let weak = Rc::downgrade(self);
            let wanted = t.clone();
            let timer = glib::timeout_add_local_once(Duration::from_millis(delay), move || {
                if let Some(links) = weak.upgrade() {
                    links.hover_timer.take();
                    if links.hovered.borrow().as_ref() == Some(&wanted) {
                        links.show_preview(&wanted);
                    }
                }
            });
            self.hover_timer.replace(Some(timer));
        }
        self.hovered.replace(target);
    }

    fn pointer_left(self: &Rc<Self>) {
        stop(&self.hover_timer);
        self.hovered.replace(None);
        self.view.set_cursor(None);
        self.view.set_hovered_ref(None);
        if self.preview_visible() {
            self.start_leave_grace();
        }
    }

    fn start_leave_grace(self: &Rc<Self>) {
        if self.leave_timer.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        let timer = glib::timeout_add_local_once(LEAVE_GRACE, move || {
            if let Some(links) = weak.upgrade() {
                links.leave_timer.take();
                let on_target = links.hovered.borrow().is_some()
                    && links
                        .preview
                        .borrow()
                        .as_ref()
                        .is_some_and(|p| *p.shown.borrow() == *links.hovered.borrow());
                if !links.in_popover.get() && !on_target {
                    links.hide_preview();
                }
            }
        });
        self.leave_timer.replace(Some(timer));
    }

    fn preview_visible(&self) -> bool {
        self.preview
            .borrow()
            .as_ref()
            .is_some_and(|p| p.popover.is_visible())
    }

    // ----- the preview -----

    fn ensure_preview(self: &Rc<Self>) {
        if self.preview.borrow().is_some() {
            return;
        }
        let picture = PagePicture::new();
        picture.set_cursor_from_name(Some("pointer"));

        let caption = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(pango::EllipsizeMode::End)
            .width_chars(1)
            .css_classes(["caption", "dim-label", "lemma-pdf-link-caption"])
            .build();
        caption.set_cursor_from_name(Some("pointer"));

        let cite_button = gtk::Button::builder()
            .icon_name("edit-copy-symbolic")
            .tooltip_text("Cite or Copy Reference")
            .can_focus(false)
            .focusable(false)
            .visible(false)
            .css_classes(["flat", "lemma-pdf-link-action"])
            .build();
        cite_button.update_property(&[gtk::accessible::Property::Label("Cite Reference")]);
        {
            let weak = Rc::downgrade(self);
            cite_button.connect_clicked(move |_| {
                if let Some(links) = weak.upgrade() {
                    let cite_label = links.preview.borrow().as_ref().and_then(|p| {
                        p.shown_action
                            .borrow()
                            .as_ref()
                            .and_then(|a| a.cite_label.clone())
                    });
                    let handler = links.on_cite.borrow().clone();
                    links.hide_preview();
                    if let (Some(handler), Some(label)) = (handler, cite_label) {
                        handler(label);
                    }
                }
            });
        }

        let pin_button = gtk::Button::builder()
            .icon_name("view-pin-symbolic")
            .tooltip_text("Pin Theorem / Reference")
            .can_focus(false)
            .focusable(false)
            .css_classes(["flat", "lemma-pdf-link-action"])
            .build();
        pin_button.update_property(&[gtk::accessible::Property::Label("Pin Reference")]);
        {
            let weak = Rc::downgrade(self);
            pin_button.connect_clicked(move |_| {
                if let Some(links) = weak.upgrade() {
                    let pin_spec =
                        links.preview.borrow().as_ref().and_then(|p| {
                            p.shown_action.borrow().as_ref().map(|a| a.pin_spec.clone())
                        });
                    let handler = links.on_pin.borrow().clone();
                    links.hide_preview();
                    if let (Some(handler), Some(spec)) = (handler, pin_spec) {
                        handler(spec);
                    }
                }
            });
        }

        let footer = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(4)
            .css_classes(["lemma-pdf-link-footer"])
            .build();
        footer.append(&caption);
        footer.append(&cite_button);
        footer.append(&pin_button);

        // Attach click-to-follow directly to `picture` and `caption` so clicking Pin or Cite
        // never triggers a jump.
        fn attach_follow(links: &Rc<Links>, widget: &impl WidgetExt) {
            let click = gtk::GestureClick::builder().button(1).build();
            let weak = Rc::downgrade(links);
            click.connect_released(move |gesture, _, _, _| {
                if let Some(links) = weak.upgrade() {
                    let shown = links
                        .preview
                        .borrow()
                        .as_ref()
                        .and_then(|p| p.shown.borrow().clone());
                    if let Some(target) = shown {
                        gesture.set_state(gtk::EventSequenceState::Claimed);
                        links.follow_target(&target);
                    }
                }
            });
            widget.add_controller(click);
        }
        attach_follow(self, &picture);
        attach_follow(self, &caption);

        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&picture);
        content.append(&footer);

        let popover = gtk::Popover::builder()
            .child(&content)
            .autohide(false)
            .has_arrow(true)
            .position(gtk::PositionType::Bottom)
            .can_focus(false)
            .focusable(false)
            .css_classes(["lemma-pdf-link-preview"])
            .build();
        popover.set_parent(&self.view);

        let motion = gtk::EventControllerMotion::new();
        let weak = Rc::downgrade(self);
        motion.connect_enter(move |_, _, _| {
            if let Some(links) = weak.upgrade() {
                links.in_popover.set(true);
                stop(&links.leave_timer);
            }
        });
        let weak = Rc::downgrade(self);
        motion.connect_leave(move |_| {
            if let Some(links) = weak.upgrade() {
                links.in_popover.set(false);
                links.start_leave_grace();
            }
        });
        popover.add_controller(motion);

        self.preview.replace(Some(Preview {
            popover,
            picture,
            caption,
            cite_button,
            shown: RefCell::new(None),
            shown_action: RefCell::new(None),
            want: Cell::new(None),
            want_crop: Cell::new(None),
            scroll: Cell::new((0.0, 0.0)),
            zoom: Cell::new(1.0),
        }));
    }

    /// Shows the destination of `target` (an internal PDF link or resolved math reference) in the
    /// preview popover.
    fn show_preview(self: &Rc<Self>, target: &HoverTarget) {
        let (page, y_bp, matched_item) = match target {
            HoverTarget::Link(hit) => {
                let LinkDest::Page { page, y_bp } = hit.link.dest else {
                    return;
                };
                let item = self
                    .current_math_index()
                    .and_then(|idx| idx.item_near(page, y_bp.unwrap_or(0.0)).cloned());
                (page, y_bp, item)
            }
            HoverTarget::MathRef(mref) => (
                mref.item.page,
                Some(mref.item.y_start_bp),
                Some(mref.item.clone()),
            ),
        };
        let Some((pw, ph)) = self.view.page_size(page) else {
            return;
        };
        let Some(rect) = self.target_rect(target) else {
            return;
        };
        self.ensure_preview();

        let (raw_region, width) = match &matched_item {
            Some(item) if has_valid_bbox(item.bbox_bp) => item_preview_region(
                (pw, ph),
                item.bbox_bp,
                self.view.zoom(),
                f64::from(self.view.width()),
            ),
            _ => preview_region(
                (pw, ph),
                y_bp,
                self.view.zoom(),
                f64::from(self.view.width()),
            ),
        };
        let region = clamp_region_to_page((pw, ph), raw_region);

        let page_label = self.page_label(page);
        let (caption_text, pin_label, cite_label) = match &matched_item {
            Some(item) => (
                format!("{} · Page {page_label}", item.title),
                item.title.clone(),
                Some(item.title.clone()),
            ),
            None => (
                format!("Page {page_label}"),
                format!("Page {page_label}"),
                None,
            ),
        };

        let dark = self.view.is_dark();
        let display_zoom = (width / region.2.max(1.0)).max(0.1);
        let surface_scale = super::surface_scale(&self.view).max(1.0);
        let cached = self.view.page_texture(page);
        let view_zoom = self.view.zoom();

        let crop_req = {
            let preview = self.preview.borrow();
            let Some(preview) = preview.as_ref() else {
                return;
            };
            let picture = &preview.picture;
            picture.set_page_size((pw, ph));
            picture.set_region(Some(region));
            picture.set_fixed_width(Some(width.round().max(1.0) as i32));
            picture.set_dark(dark);
            preview.caption.set_text(&caption_text);
            preview.caption.set_tooltip_text(Some(&caption_text));
            preview.cite_button.set_visible(cite_label.is_some());
            preview.shown_action.replace(Some(PreviewAction {
                pin_spec: PinnedSpec {
                    page,
                    page_label,
                    label: pin_label,
                    region_bp: region,
                },
                cite_label,
            }));
            preview.want.set(None);

            let need_crop = match cached {
                Some((texture, tex_dark)) => {
                    picture.set_page_texture(Some(&texture), tex_dark);
                    !(tex_dark == dark && display_zoom <= view_zoom * 1.15)
                }
                None => {
                    picture.set_texture(None);
                    true
                }
            };

            let req = if need_crop {
                let req = CropReq {
                    id: self.alloc_crop_id(),
                    generation: self.generation.get(),
                    page,
                    region_bp: region,
                    scale: (display_zoom * surface_scale).clamp(1.0, 4.0),
                    dark,
                };
                preview.want_crop.set(Some(req));
                Some(req)
            } else {
                preview.want_crop.set(None);
                None
            };

            preview.shown.replace(Some(target.clone()));
            preview.scroll.set(self.view.scroll_position());
            preview.zoom.set(view_zoom);
            preview.popover.set_pointing_to(Some(&rect));
            preview.popover.popup();
            req
        };

        self.want_thumbnail(None);
        if let Some(req) = crop_req {
            self.send(PdfCmd::RenderCrop(req));
        }
    }

    fn want_thumbnail(&self, req: Option<ThumbReq>) {
        if let Some(state) = self.state()
            && let Some(pdf) = state.pdf.get()
        {
            pdf.set_thumbnail_wants(ThumbClient::Preview, req.into_iter().collect());
        }
    }

    /// A page rendered for a thumbnail request (`PdfEvent::Thumbnail`).
    pub(super) fn thumbnail(&self, req: ThumbReq, texture: &gdk::Texture) {
        let delivered = self.preview.borrow().as_ref().is_some_and(|preview| {
            let wanted = preview.want.get() == Some(req);
            if wanted {
                preview.want.set(None);
                preview.picture.set_page_texture(Some(texture), req.dark);
            }
            wanted
        });
        if delivered {
            self.want_thumbnail(None);
        }
    }

    fn hide_preview(&self) {
        stop(&self.leave_timer);
        stop(&self.hover_timer);
        let had_want = {
            let preview = self.preview.borrow();
            let Some(preview) = preview.as_ref() else {
                return;
            };
            if preview.popover.is_visible() {
                preview.popover.popdown();
            }
            preview.shown.replace(None);
            preview.shown_action.replace(None);
            preview.want_crop.set(None);
            preview.picture.set_texture(None);
            preview.want.take().is_some()
        };
        self.in_popover.set(false);
        if had_want {
            self.want_thumbnail(None);
        }
    }

    // ----- following links -----

    /// Follows a unified hover target: either a PDF hyperlink or a resolved plain-text reference.
    fn follow_target(self: &Rc<Self>, target: &HoverTarget) {
        match target {
            HoverTarget::Link(hit) => self.follow(&hit.link),
            HoverTarget::MathRef(mref) => {
                self.hide_preview();
                self.jump(mref.item.page, Some(mref.item.y_start_bp));
            }
        }
    }

    /// Follows `link`: jumps to an internal destination, asks before opening a web address.
    fn follow(self: &Rc<Self>, link: &Link) {
        self.hide_preview();
        match &link.dest {
            LinkDest::Page { page, y_bp } => self.jump(*page, *y_bp),
            LinkDest::Uri(uri) => self.confirm_uri(uri),
            LinkDest::Other => {
                if let Some(state) = self.state() {
                    state.toast("This kind of link is not supported");
                }
            }
        }
    }

    /// Scrolls to `y_bp` of the 0-based `page` (its top when `None`), recording where the view
    /// was for Back.
    pub(super) fn jump(&self, page: u32, y_bp: Option<f64>) {
        if page >= self.view.page_count() {
            return;
        }
        self.view.set_hovered_ref(None);
        if let Some(anchor) = self.view.anchor() {
            let mut back = self.back.borrow_mut();
            back.push(anchor);
            if back.len() > MAX_HISTORY {
                back.remove(0);
            }
            self.forward.borrow_mut().clear();
        }
        match y_bp {
            Some(y) => self.view.scroll_to_point(page, y, JUMP_MARGIN),
            None => self.view.goto_page(page),
        }
    }

    /// Returns to where the view was before the last link jump.
    fn go_back(&self) -> bool {
        let Some(anchor) = self.back.borrow_mut().pop() else {
            return false;
        };
        if let Some(here) = self.view.anchor() {
            self.forward.borrow_mut().push(here);
        }
        self.hide_preview();
        self.view.set_hovered_ref(None);
        self.view.set_anchor(anchor);
        true
    }

    fn go_forward(&self) -> bool {
        let Some(anchor) = self.forward.borrow_mut().pop() else {
            return false;
        };
        if let Some(here) = self.view.anchor() {
            self.back.borrow_mut().push(here);
        }
        self.hide_preview();
        self.view.set_hovered_ref(None);
        self.view.set_anchor(anchor);
        true
    }

    /// True when the keyboard focus is in the PDF pane's content (in whichever window holds it)
    /// and that window is the one in use.
    fn pdf_has_focus(&self, state: &WindowState) -> bool {
        let Some(root) = self.view.root() else {
            return false;
        };
        let Some(window) = root.downcast_ref::<gtk::Window>() else {
            return false;
        };
        let main = window == state.window.upcast_ref::<gtk::Window>();
        if !main && !window.is_active() {
            return false;
        }
        let Some(focus) = gtk::prelude::GtkWindowExt::focus(window) else {
            return false;
        };
        let content = state
            .pdf
            .get()
            .map(|p| p.content().clone().upcast::<gtk::Widget>());
        focus == *self.view.upcast_ref::<gtk::Widget>()
            || content.is_some_and(|c| focus.is_ancestor(&c))
    }

    /// Asks before opening `uri`; opens it with the system's handler on "Open".
    fn confirm_uri(self: &Rc<Self>, uri: &str) {
        let Some(state) = self.state() else {
            return;
        };
        if state.scripted && self.uri_hook.borrow().is_none() {
            state.toast("Links are not opened in runs that quit by themselves");
            return;
        }
        let dialog = adw::AlertDialog::builder()
            .heading("Open Link?")
            .body(uri)
            .close_response("cancel")
            .default_response("open")
            .build();
        dialog.add_responses(&[("cancel", "_Cancel"), ("open", "_Open Link")]);
        dialog.set_response_appearance("open", adw::ResponseAppearance::Suggested);
        let weak = Rc::downgrade(self);
        let target = uri.to_string();
        dialog.connect_response(None, move |dialog, response| {
            let Some(links) = weak.upgrade() else {
                return;
            };
            if links.uri_dialog.borrow().as_ref() == Some(dialog) {
                links.uri_dialog.replace(None);
            }
            if response == "open" {
                links.open_uri(&target);
            }
        });
        self.uri_dialog.replace(Some(dialog.clone()));
        let parent: gtk::Widget = match self.view.root() {
            Some(root) => root.upcast(),
            None => state.window.clone().upcast(),
        };
        dialog.present(Some(&parent));
    }

    fn open_uri(&self, uri: &str) {
        if let Some(hook) = self.uri_hook.borrow().as_ref() {
            hook(uri);
            return;
        }
        let Some(state) = self.state() else {
            return;
        };
        let parent = self
            .view
            .root()
            .and_then(|r| r.downcast::<gtk::Window>().ok());
        let weak = Rc::downgrade(&state);
        gtk::UriLauncher::new(uri).launch(
            parent.as_ref(),
            None::<&gio::Cancellable>,
            move |result| {
                if let (Err(e), Some(state)) = (result, weak.upgrade())
                    && !e.matches(gtk::DialogError::Dismissed)
                {
                    state.toast(&format!("Could not open the link: {e}"));
                }
            },
        );
    }
}

fn resolve_detected_ref<'a>(index: &'a MathIndex, detected: &DetectedRef) -> Option<&'a MathItem> {
    if detected.is_bib {
        index.resolve_bib(&detected.number)
    } else {
        index.resolve(detected.kind, &detected.number)
    }
}

fn is_self_definition(
    item: &MathItem,
    page: u32,
    ref_y: Option<f64>,
    pointer_y: Option<f64>,
) -> bool {
    if item.page != page {
        return false;
    }
    pointer_y.is_some_and(|y| (y - item.y_start_bp).abs() < SELF_DEF_Y_TOLERANCE_BP)
        || ref_y.is_some_and(|y| (y - item.y_start_bp).abs() < SELF_DEF_Y_TOLERANCE_BP)
}

fn has_valid_bbox((x, y, w, h): (f64, f64, f64, f64)) -> bool {
    x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite() && w > 1.0 && h > 1.0
}

fn clamp_region_to_page(
    (pw, ph): (f64, f64),
    (x, y, w, h): (f64, f64, f64, f64),
) -> (f64, f64, f64, f64) {
    let pw = pw.max(1.0);
    let ph = ph.max(1.0);
    let rx = x.clamp(0.0, pw);
    let ry = y.clamp(0.0, ph);
    let rx2 = (x + w).clamp(rx, pw);
    let ry2 = (y + h).clamp(ry, ph);
    (rx, ry, (rx2 - rx).max(1.0), (ry2 - ry).max(1.0))
}

/// Computes the clamped crop region and logical preview width for an indexed [`MathItem`]'s
/// statement bounding box so it fits within [`MAX_PREVIEW_SIZE`] and 90 % of `view_width`.
fn item_preview_region(
    size: (f64, f64),
    bbox_bp: (f64, f64, f64, f64),
    zoom: f64,
    view_width: f64,
) -> ((f64, f64, f64, f64), f64) {
    let region = clamp_region_to_page(size, bbox_bp);
    let (_, _, rw, rh) = region;
    let max_width = MAX_PREVIEW_SIZE.0.min((view_width * 0.9).max(160.0));
    let max_height = MAX_PREVIEW_SIZE.1;
    let desired_zoom = zoom.clamp(0.85, MAX_PREVIEW_ZOOM);
    let scale = desired_zoom.min(max_width / rw).min(max_height / rh);
    let width = (rw * scale).max(1.0);
    (region, width)
}

/// The region of a page of `size` (bp) the preview shows for a destination at `y_bp`, and the
/// preview's width in logical pixels: the page's width at the view's `zoom` (at most
/// [`MAX_PREVIEW_ZOOM`]), within [`MAX_PREVIEW_SIZE`] and 90 % of the view's width, and about a
/// quarter of the page's height with the destination a quarter of the way down.
pub fn preview_region(
    size: (f64, f64),
    y_bp: Option<f64>,
    zoom: f64,
    view_width: f64,
) -> ((f64, f64, f64, f64), f64) {
    let (pw, ph) = (size.0.max(1.0), size.1.max(1.0));
    let zoom = zoom.clamp(0.1, MAX_PREVIEW_ZOOM);
    let max_width = MAX_PREVIEW_SIZE.0.min((view_width * 0.9).max(160.0));
    let width = (pw * zoom).min(max_width);
    let height = (ph * zoom / 4.0).min(MAX_PREVIEW_SIZE.1);
    let (rw, rh) = (width / zoom, (height / zoom).min(ph));
    let rx = ((pw - rw) / 2.0).max(0.0);
    let ry = match y_bp {
        Some(y) => (y - rh / 4.0).clamp(0.0, (ph - rh).max(0.0)),
        None => 0.0,
    };
    ((rx, ry, rw, rh), width)
}

fn stop(timer: &RefCell<Option<glib::SourceId>>) {
    if let Some(id) = timer.take() {
        id.remove();
    }
}

fn links_of(state: &WindowState) -> Option<Rc<Links>> {
    state.pdf.get()?.links().cloned()
}

/// Called once per window after the M2 install hooks (after `pdf_controller::install`).
pub fn install(state: &Rc<WindowState>) {
    let Some(pdf) = state.pdf.get() else {
        return;
    };
    install_css_once("pdf-links", CSS);
    let view = pdf.view().clone();
    let links = Rc::new(Links {
        state: Rc::downgrade(state),
        view: view.clone(),
        generation: Cell::new(0),
        links: RefCell::new(HashMap::new()),
        requested: RefCell::new(HashSet::new()),
        math_index: RefCell::new(None),
        page_text_provider: RefCell::new(None),
        on_pin: RefCell::new(None),
        on_cite: RefCell::new(None),
        crop_seq: Cell::new(0),
        hovered: RefCell::new(None),
        hover_timer: RefCell::new(None),
        leave_timer: RefCell::new(None),
        in_popover: Cell::new(false),
        preview: RefCell::new(None),
        back: RefCell::new(Vec::new()),
        forward: RefCell::new(Vec::new()),
        press: Cell::new(None),
        uri_hook: RefCell::new(None),
        uri_dialog: RefCell::new(None),
    });
    pdf.set_links(links.clone());

    let motion = gtk::EventControllerMotion::new();
    let weak = Rc::downgrade(&links);
    motion.connect_motion(move |_, x, y| {
        if let Some(links) = weak.upgrade() {
            links.pointer_moved(x, y);
        }
    });
    let weak = Rc::downgrade(&links);
    motion.connect_leave(move |_| {
        if let Some(links) = weak.upgrade() {
            links.pointer_left();
        }
    });
    view.add_controller(motion);

    // Clicks: any button, so the mouse's back and forward buttons work too.
    let click = gtk::GestureClick::builder().button(0).build();
    let weak = Rc::downgrade(&links);
    click.connect_pressed(move |gesture, presses, x, y| {
        let Some(links) = weak.upgrade() else {
            return;
        };
        let button = gesture.current_button();
        links.hide_preview();
        match button {
            8 => {
                links.go_back();
                gesture.set_state(gtk::EventSequenceState::Claimed);
            }
            9 => {
                links.go_forward();
                gesture.set_state(gtk::EventSequenceState::Claimed);
            }
            _ => {
                let modifiers = gesture.current_event_state()
                    & (gdk::ModifierType::CONTROL_MASK
                        | gdk::ModifierType::SHIFT_MASK
                        | gdk::ModifierType::ALT_MASK);
                let plain = button == 1 && presses == 1 && modifiers.is_empty();
                links.press.set(plain.then_some((button, x, y)));
            }
        }
    });
    let weak = Rc::downgrade(&links);
    click.connect_released(move |gesture, _, x, y| {
        let Some(links) = weak.upgrade() else {
            return;
        };
        let Some((_, px, py)) = links.press.take() else {
            return;
        };
        if (x - px).hypot(y - py) > CLICK_SLOP {
            return;
        }
        if let Some(target) = links.hover_target(x, y) {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            links.follow_target(&target);
        }
    });
    view.add_controller(click);

    // Keys hide the preview; Backspace goes back.
    let keys = gtk::EventControllerKey::new();
    let weak = Rc::downgrade(&links);
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        let Some(links) = weak.upgrade() else {
            return glib::Propagation::Proceed;
        };
        links.hide_preview();
        if key == gdk::Key::BackSpace && modifiers.is_empty() && links.go_back() {
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    view.add_controller(keys);

    // Web links show their address.
    view.set_has_tooltip(true);
    let weak = Rc::downgrade(&links);
    view.connect_query_tooltip(move |_, x, y, keyboard, tooltip| {
        let Some(links) = weak.upgrade() else {
            return false;
        };
        if keyboard {
            return false;
        }
        let Some(hit) = links.hit(f64::from(x), f64::from(y)) else {
            return false;
        };
        let LinkDest::Uri(uri) = &hit.link.dest else {
            return false;
        };
        tooltip.set_text(Some(uri));
        if let Some(rect) = links.hit_rect(&hit) {
            tooltip.set_tip_area(&rect);
        }
        true
    });

    let weak = Rc::downgrade(&links);
    view.connect_changed(move |view| {
        if let Some(links) = weak.upgrade() {
            links.request_visible();
            // Scrolling or zooming moves the link away from the preview.
            let moved = links.preview.borrow().as_ref().is_some_and(|p| {
                p.popover.is_visible()
                    && (p.scroll.get() != view.scroll_position()
                        || (p.zoom.get() - view.zoom()).abs() > 1e-9)
            });
            if moved {
                links.hide_preview();
            }
            if let Some(p) = links.preview.borrow().as_ref() {
                p.picture.set_dark(view.is_dark());
            }
        }
    });
    let weak = Rc::downgrade(&links);
    view.connect_unmap(move |_| {
        if let Some(links) = weak.upgrade() {
            links.hide_preview();
        }
    });

    let weak = Rc::downgrade(&links);
    goto::add_back_handler(state, move |state| {
        weak.upgrade()
            .filter(|links| links.pdf_has_focus(state))
            .is_some_and(|links| links.go_back())
    });
}

// ----- for tests -----

/// Routes opening web links to `hook` (with the address; it returns whether it "opened" it)
/// instead of `gtk::UriLauncher`; the confirmation is still asked. `None` restores the
/// launcher.
pub fn set_uri_hook(state: &WindowState, hook: Option<Box<UriHook>>) {
    if let Some(links) = links_of(state) {
        links.uri_hook.replace(hook);
    }
}

/// The "Open Link?" dialog while it is shown.
pub fn uri_dialog(state: &WindowState) -> Option<adw::AlertDialog> {
    links_of(state)?.uri_dialog.borrow().clone()
}

/// Answers the "Open Link?" dialog with `response` (`"open"` or `"cancel"`), as its buttons do.
pub fn answer_uri_dialog(state: &WindowState, response: &str) -> bool {
    let Some(dialog) = uri_dialog(state) else {
        return false;
    };
    dialog.emit_by_name::<()>("response", &[&response]);
    dialog.force_close();
    true
}

/// The links of `page` fetched so far (`None`: not fetched yet).
pub fn page_links(state: &WindowState, page: u32) -> Option<Vec<Link>> {
    links_of(state)?.links.borrow().get(&page).cloned()
}

/// What the pointer at `(x, y)` (view coordinates) does: moves over the view.
pub fn pointer_moved(state: &WindowState, x: f64, y: f64) {
    if let Some(links) = links_of(state) {
        links.pointer_moved(x, y);
    }
}

/// The pointer left the view.
pub fn pointer_left(state: &WindowState) {
    if let Some(links) = links_of(state) {
        links.pointer_left();
    }
}

/// A plain left click at `(x, y)` (view coordinates): follows the link or resolved math reference
/// there; false when there is none.
pub fn click(state: &WindowState, x: f64, y: f64) -> bool {
    let Some(links) = links_of(state) else {
        return false;
    };
    match links.hover_target(x, y) {
        Some(target) => {
            links.follow_target(&target);
            true
        }
        None => false,
    }
}

/// Back from the last link jump (what Alt+Left does while the PDF has the focus).
pub fn back(state: &WindowState) -> bool {
    links_of(state).is_some_and(|l| l.go_back())
}

/// The number of link jumps Back can undo.
pub fn history_len(state: &WindowState) -> usize {
    links_of(state).map_or(0, |l| l.back.borrow().len())
}

/// The preview popover, its picture and the target (page and index) it shows, while shown.
pub fn preview(state: &WindowState) -> Option<(gtk::Popover, PagePicture, u32, usize)> {
    let links = links_of(state)?;
    let preview = links.preview.borrow();
    let preview = preview.as_ref()?;
    let shown = preview.shown.borrow().clone()?;
    preview.popover.is_visible().then(|| {
        (
            preview.popover.clone(),
            preview.picture.clone(),
            shown.page(),
            shown.index(),
        )
    })
}

/// True when the PDF has the keyboard focus in the window in use (Back then goes to the link
/// history).
pub fn pdf_has_focus(state: &WindowState) -> bool {
    links_of(state).is_some_and(|l| l.pdf_has_focus(state))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemma_pdf::MathItemKind;

    #[test]
    fn item_preview_region_clamps_to_page_and_max_size() {
        let ((rx, ry, rw, rh), width) =
            item_preview_region((468.0, 648.0), (56.0, 200.0, 356.0, 96.0), 1.25, 800.0);
        assert_eq!((rx, ry, rw, rh), (56.0, 200.0, 356.0, 96.0));
        assert!((width - 445.0).abs() < 1e-6);
        assert!(width <= MAX_PREVIEW_SIZE.0);
        assert!(width * (rh / rw) <= MAX_PREVIEW_SIZE.1 + 1e-6);

        // Tall statement is scaled down so preview height never exceeds MAX_PREVIEW_SIZE.1.
        let ((_, _, rw2, rh2), width2) =
            item_preview_region((612.0, 792.0), (50.0, 100.0, 420.0, 280.0), 1.5, 900.0);
        assert!(width2 <= MAX_PREVIEW_SIZE.0 + 1e-6);
        assert!(width2 * (rh2 / rw2) <= MAX_PREVIEW_SIZE.1 + 1e-6);
    }

    #[test]
    fn self_definition_guard_blocks_same_heading_only() {
        let item = MathItem {
            kind: MathItemKind::Theorem,
            number: "8.3".to_string(),
            name: Some("Yoneda Lemma".to_string()),
            title: "Theorem 8.3 (Yoneda Lemma)".to_string(),
            page: 5,
            y_start_bp: 120.0,
            y_end_bp: 200.0,
            bbox_bp: (50.0, 114.0, 400.0, 92.0),
            snippet: "Theorem 8.3".to_string(),
        };
        assert!(is_self_definition(&item, 5, Some(122.0), Some(126.0)));
        assert!(!is_self_definition(&item, 5, Some(220.0), Some(224.0)));
        assert!(!is_self_definition(&item, 6, Some(122.0), Some(126.0)));
    }
}
