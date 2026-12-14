//! Smart math-reference & hyperlink hover previews, jumps, web links, and navigation history.

use super::page_picture::PagePicture;
use super::pdf_view::PdfView;
use super::portal::PinnedSpec;
use super::{
    alert, dialog_parent, ellip_lbl, flat_btn, hbox, install_pdf_css, send_cmd, stop_id,
    surface_scale, vbox, with,
};
use crate::editor::goto;
use crate::weak_cb;
use crate::window::WindowState;
use adw::prelude::*;
use gtk::gdk;
use lemma_pdf::{
    Anchor, CropReq, DetectedRef, Link, LinkDest, MathIndex, MathItem, PdfCmd, find_reference_at,
};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

pub const JUMP_MARGIN: f64 = 24.0;
pub const MAX_PREVIEW_ZOOM: f64 = 2.0;
pub const MAX_PREVIEW_SIZE: (f64, f64) = (640.0, 300.0);
pub const LEAVE_GRACE: Duration = Duration::from_millis(250);
pub const MAX_HISTORY: usize = 100;
const CLICK_SLOP: f64 = 4.0;
const SELF_DEF_Y_TOL: f64 = 22.0;
const MAX_LINK_CROP_ID: u64 = (1u64 << 62) - 1;

pub type UriHook = dyn Fn(&str) -> bool;

#[derive(Clone, Debug, PartialEq)]
enum Target {
    Link(u32, usize, Link),
    Ref(u32, DetectedRef, MathItem),
}
impl Target {
    methods! {
        fn page(&self) -> u32 = match self { Self::Link(p, ..) | Self::Ref(p, ..) => *p };
        fn index(&self) -> usize = match self { Self::Link(_, i, _) => *i, Self::Ref(_, d, _) => d.char_range.0 };
        fn previewable(&self) -> bool = matches!(self, Self::Ref(..) | Self::Link(_, _, Link { dest: LinkDest::Page { .. }, .. }));
    }
}

struct Preview {
    popover: gtk::Popover,
    picture: PagePicture,
    caption: gtk::Label,
    cite: gtk::Button,
    shown: Option<Target>,
    action: Option<(PinnedSpec, Option<String>)>,
    want_crop: Option<CropReq>,
    scroll: (f64, f64),
    zoom: f64,
}

#[derive(Default)]
struct LinksData {
    doc_gen: u64,
    links: HashMap<u32, Vec<Link>>,
    req: HashSet<u32>,
    math: Option<(u64, Arc<MathIndex>)>,
    crop_seq: u64,
    hovered: Option<Target>,
    hover_tm: Option<glib::SourceId>,
    leave_tm: Option<glib::SourceId>,
    in_pop: bool,
    preview: Option<Preview>,
    back: Vec<Anchor>,
    fwd: Vec<Anchor>,
    press: Option<(f64, f64)>,
    uri_dlg: Option<adw::AlertDialog>,
}

pub struct Links {
    state: Weak<WindowState>,
    view: PdfView,
    uri_hook: RefCell<Option<Box<UriHook>>>,
    d: RefCell<LinksData>,
}

impl Links {
    methods! {
        fn send(&self, cmd: PdfCmd) = send_cmd(&self.state, cmd);
        fn math_idx(&self) -> Option<Arc<MathIndex>> = { let d = self.d.borrow(); d.math.as_ref().filter(|(g, _)| *g == d.doc_gen).map(|(_, i)| Arc::clone(i)) };
        pub(super) fn math_index_arrived(&self, g: u64, idx: Arc<MathIndex>) = { let mut d = self.d.borrow_mut(); if g == d.doc_gen { d.math = Some((g, idx)); } };
        pub(super) fn links_arrived(&self, g: u64, p: u32, ls: Vec<Link>) = { let mut d = self.d.borrow_mut(); if g == d.doc_gen { d.links.insert(p, ls); } };
        pub(super) fn has_interactive_hit(&self, x: f64, y: f64) -> bool = self.hover_target(x, y).is_some();
        pub(super) fn detected_ref_at(&self, p: u32, idx: usize) -> Option<(DetectedRef, MathItem)> = self.find_math_ref(p, idx, None);
        pub(super) fn history_snapshot(&self) -> (Vec<Anchor>, Vec<Anchor>) = { let d = self.d.borrow(); (d.back.clone(), d.fwd.clone()) };
        pub(super) fn restore_history(&self, mut b: Vec<Anchor>, mut f: Vec<Anchor>) = {
            for v in [&mut b, &mut f] { if v.len() > MAX_HISTORY { v.drain(..v.len() - MAX_HISTORY); } }
            let mut d = self.d.borrow_mut();
            (d.back, d.fwd) = (b, f);
        };
        pub(super) fn document_changed(&self, g: u64, rebuilt: bool) = {
            {
                let mut d = self.d.borrow_mut();
                d.doc_gen = g;
                if !rebuilt { d.back.clear(); d.fwd.clear(); }
                d.links.clear();
                d.req.clear();
                (d.math, d.hovered) = (None, None);
            }
            set! { self.view => set_cursor(None), set_hovered_ref(None) };
            self.hide_preview();
            self.request_visible();
        };
        pub(super) fn crop_arrived(&self, req: CropReq, tex: &gdk::Texture) = {
            let pic = {
                let mut d = self.d.borrow_mut();
                if req.generation != d.doc_gen { return; }
                let Some(p) = d.preview.as_mut() else { return };
                if p.want_crop.is_none_or(|w| w.id != req.id || w.generation != req.generation) { return; }
                p.want_crop = None;
                p.picture.clone()
            };
            set! { pic => set_region(None), set_page_size((req.region_bp.2.max(1.0), req.region_bp.3.max(1.0))), set_page_texture(Some(tex), req.dark) };
        };
        fn find_math_ref(&self, p: u32, idx: usize, py: Option<f64>) -> Option<(DetectedRef, MathItem)> = {
            let (index, pt) = (self.math_idx()?, self.state.upgrade()?.pdf.get()?.inner.page_text(p)?);
            let det = find_reference_at(&pt, idx)?;
            let it = if det.is_bib { index.resolve_bib(&det.number)? } else { index.resolve(det.kind, &det.number)? };
            let ry = det.span_rects.first().map(|r| r.1).or_else(|| pt.boxes.get(idx).map(|b| b.1));
            (!is_self_def(it, p, ry, py)).then(|| (det, it.clone()))
        };
        fn request_visible(&self) = {
            let pages: Vec<u32> = {
                let mut d = self.d.borrow_mut();
                if self.view.page_count() == 0 || d.doc_gen == 0 { return; }
                self.view.visible_pages().filter(|&p| d.req.insert(p)).collect()
            };
            for page in pages { self.send(PdfCmd::Links { page }); }
        };
        fn hit(&self, x: f64, y: f64) -> Option<(u32, usize, Link)> = {
            let (p, xb, yb) = self.view.page_point(x, y)?;
            let mut d = self.d.borrow_mut();
            let Some(pl) = d.links.get(&p) else {
                let ask = d.req.insert(p);
                drop(d);
                if ask { self.send(PdfCmd::Links { page: p }); }
                return None;
            };
            pl.iter().enumerate().rev()
                .find(|(_, l)| { let (lx, ly, lw, lh) = l.area; xb >= lx && xb <= lx + lw && yb >= ly && yb <= ly + lh })
                .map(|(i, l)| (p, i, l.clone()))
        };
        fn hover_target(&self, x: f64, y: f64) -> Option<Target> = {
            if let Some((p, i, l)) = self.hit(x, y) { return Some(Target::Link(p, i, l)); }
            let (p, xb, yb) = self.view.page_point(x, y)?;
            let pt = self.state.upgrade()?.pdf.get()?.inner.page_text(p)?;
            let (det, it) = self.find_math_ref(p, pt.hit_char(xb, yb)?, Some(yb))?;
            Some(Target::Ref(p, det, it))
        };
        fn rect_to_widget(&self, p: u32, (x, y, w, h): (f64, f64, f64, f64)) -> Option<gdk::Rectangle> = {
            let ((x0, y0), (x1, y1)) = (self.view.widget_point(p, x, y)?, self.view.widget_point(p, x + w, y + h)?);
            Some(gdk::Rectangle::new(x0.floor() as i32, y0.floor() as i32, ((x1 - x0).ceil() as i32).max(1), ((y1 - y0).ceil() as i32).max(1)))
        };
        fn pointer_moved(self: &Rc<Self>, x: f64, y: f64) = {
            let target = self.hover_target(x, y);
            let (same, vis) = {
                let mut d = self.d.borrow_mut();
                if d.hovered == target { return; }
                stop_id(&mut d.hover_tm);
                let same = d.preview.as_ref().is_some_and(|p| p.shown == target);
                let vis = d.preview.as_ref().is_some_and(|p| p.popover.is_visible());
                if same { stop_id(&mut d.leave_tm); }
                d.hovered = target.clone();
                (same, vis)
            };
            self.view.set_cursor_from_name(target.as_ref().map(|_| "pointer"));
            self.view.set_hovered_ref(match &target { Some(Target::Ref(p, det, _)) => Some((*p, det.span_rects.clone())), _ => None });
            if !same && vis { self.start_leave_grace(); }
            if let Some(t) = target.filter(|t| t.previewable() && !same) {
                let ms = self.state.upgrade().map_or(300, |s| u64::from(s.config.preview.delay_ms));
                let w = Rc::downgrade(self);
                let id = glib::timeout_add_local_once(Duration::from_millis(ms), move || with(w.upgrade(), |l| {
                    let ok = { let mut d = l.d.borrow_mut(); d.hover_tm = None; d.hovered.as_ref() == Some(&t) };
                    if ok { l.show_preview(&t); }
                }));
                self.d.borrow_mut().hover_tm = Some(id);
            }
        };
        fn pointer_left(self: &Rc<Self>) = {
            let vis = {
                let mut d = self.d.borrow_mut();
                stop_id(&mut d.hover_tm);
                d.hovered = None;
                d.preview.as_ref().is_some_and(|p| p.popover.is_visible())
            };
            set! { self.view => set_cursor(None), set_hovered_ref(None) };
            if vis { self.start_leave_grace(); }
        };
        fn start_leave_grace(self: &Rc<Self>) = {
            let mut d = self.d.borrow_mut();
            if d.leave_tm.is_some() { return; }
            let w = Rc::downgrade(self);
            d.leave_tm = Some(glib::timeout_add_local_once(LEAVE_GRACE, move || with(w.upgrade(), |l| {
                let hide = {
                    let mut d = l.d.borrow_mut();
                    d.leave_tm = None;
                    let on = d.hovered.is_some() && d.preview.as_ref().is_some_and(|p| p.shown == d.hovered);
                    !d.in_pop && !on
                };
                if hide { l.hide_preview(); }
            })));
        };
        fn ensure_preview(self: &Rc<Self>) = {
            if self.d.borrow().preview.is_some() { return; }
            let (picture, caption) = (PagePicture::new(), ellip_lbl("", &["caption", "dim-label", "lemma-pdf-link-caption"]));
            picture.set_cursor_from_name(Some("pointer"));
            set! { caption => set_width_chars(1), set_cursor_from_name(Some("pointer")) };
            let mk = |icon, tip, a11y, vis| {
                let b = flat_btn(icon, tip, a11y, &["flat", "lemma-pdf-link-action"]);
                set! { b => set_can_focus(false), set_focusable(false), set_visible(vis) };
                b
            };
            let cite = mk("edit-copy-symbolic", "Cite or Copy Reference", "Cite Reference", false);
            cite.connect_clicked(weak_cb!(self, |l, _b| {
                let lbl = l.d.borrow().preview.as_ref().and_then(|p| p.action.as_ref()?.1.clone());
                l.hide_preview();
                if let (Some(lbl), Some(s)) = (lbl, l.state.upgrade()) && let Some(p) = s.pdf.get() { p.inner.cite_label(&lbl); }
            }));
            let pin = mk("view-pin-symbolic", "Pin Theorem / Reference", "Pin Reference", true);
            pin.connect_clicked(weak_cb!(self, |l, _b| {
                let sp = l.d.borrow().preview.as_ref().and_then(|p| p.action.as_ref().map(|(s, _)| s.clone()));
                l.hide_preview();
                if let (Some(sp), Some(s)) = (sp, l.state.upgrade()) && let Some(p) = s.pdf.get() && let Some(pt) = p.inner.portal.get() { pt.pin(sp); }
            }));
            let footer = hbox(4, &["lemma-pdf-link-footer"]);
            pack!(footer, caption, cite, pin);
            for w in [picture.upcast_ref::<gtk::Widget>(), caption.upcast_ref()] {
                let c = build! { gtk::GestureClick; button: 1 };
                c.connect_released(weak_cb!(self, |l, g, _n, _x, _y| {
                    let t = l.d.borrow().preview.as_ref().and_then(|p| p.shown.clone());
                    with(t, |t| { g.set_state(gtk::EventSequenceState::Claimed); l.follow(&t); });
                }));
                w.add_controller(c);
            }
            let content = vbox(0, &[]);
            pack!(content, picture, footer);
            let popover = build! { gtk::Popover; child: &content, autohide: false, has_arrow: true, position: gtk::PositionType::Bottom, can_focus: false, focusable: false, css_classes: ["lemma-pdf-link-preview"] };
            popover.set_parent(&self.view);
            let m = gtk::EventControllerMotion::new();
            m.connect_enter(weak_cb!(self, |l, _m, _x, _y| { let mut d = l.d.borrow_mut(); d.in_pop = true; stop_id(&mut d.leave_tm); }));
            m.connect_leave(weak_cb!(self, |l, _m| { l.d.borrow_mut().in_pop = false; l.start_leave_grace(); }));
            popover.add_controller(m);
            self.d.borrow_mut().preview = Some(Preview { popover, picture, caption, cite, shown: None, action: None, want_crop: None, scroll: (0.0, 0.0), zoom: 1.0 });
        };
        fn show_preview(self: &Rc<Self>, target: &Target) = {
            let (page, y_bp, matched, rect) = match target {
                Target::Link(hp, _, l) => {
                    let LinkDest::Page { page, y_bp } = l.dest else { return };
                    let it = self.math_idx().and_then(|i| i.item_near(page, y_bp.unwrap_or(0.0)).cloned());
                    (page, y_bp, it, self.rect_to_widget(*hp, l.area))
                }
                Target::Ref(hp, det, it) => (it.page, Some(it.y_start_bp), Some(it.clone()), det.span_rects.first().and_then(|&r| self.rect_to_widget(*hp, r))),
            };
            let (Some((pw, ph)), Some(rect)) = (self.view.page_size(page), rect) else { return };
            self.ensure_preview();
            let (vz, vw, dark) = (self.view.zoom(), f64::from(self.view.width()), self.view.is_dark());
            let (raw, width) = match &matched {
                Some(it) if has_valid_bbox(it.bbox_bp) => item_preview_region((pw, ph), it.bbox_bp, vz, vw),
                _ => preview_region((pw, ph), y_bp, vz, vw),
            };
            let region = clamp_region((pw, ph), raw);
            let pl = self.state.upgrade().and_then(|s| s.pdf.get().map(|p| p.inner.page_label(page))).unwrap_or_else(|| (page + 1).to_string());
            let (cap, pin_lbl, cite_lbl) = match &matched {
                Some(it) => (format!("{} · Page {pl}", it.title), it.title.clone(), Some(it.title.clone())),
                None => (format!("Page {pl}"), format!("Page {pl}"), None),
            };
            let (dz, cached) = ((width / region.2.max(1.0)).max(0.1), self.view.page_texture(page));
            let (pop, pic, cap_w, cite_w, req) = {
                let mut d = self.d.borrow_mut();
                let need = cached.as_ref().is_none_or(|(_, td)| !(*td == dark && dz <= vz * 1.15));
                let req = need.then(|| {
                    let id = (d.crop_seq.wrapping_add(1) & MAX_LINK_CROP_ID).max(1);
                    d.crop_seq = id;
                    CropReq { id, generation: d.doc_gen, page, region_bp: region, scale: (dz * surface_scale(&self.view).max(1.0)).clamp(1.0, 4.0), dark }
                });
                let Some(p) = d.preview.as_mut() else { return };
                p.action = Some((PinnedSpec { page, page_label: pl, label: pin_lbl, region_bp: region }, cite_lbl.clone()));
                (p.want_crop, p.shown, p.scroll, p.zoom) = (req, Some(target.clone()), self.view.scroll_position(), vz);
                (p.popover.clone(), p.picture.clone(), p.caption.clone(), p.cite.clone(), req)
            };
            set! { pic => set_page_size((pw, ph)), set_region(Some(region)), set_fixed_width(Some(width.round().max(1.0) as i32)), set_dark(dark) };
            match cached { Some((tex, td)) => pic.set_page_texture(Some(&tex), td), None => pic.set_texture(None) }
            set! { cap_w => set_text(&cap), set_tooltip_text(Some(&cap)) };
            cite_w.set_visible(cite_lbl.is_some());
            set! { pop => set_pointing_to(Some(&rect)), popup() };
            with(req, |r| self.send(PdfCmd::RenderCrop(r)));
        };
        fn hide_preview(&self) = {
            let widgets = {
                let mut d = self.d.borrow_mut();
                stop_id(&mut d.leave_tm);
                stop_id(&mut d.hover_tm);
                d.in_pop = false;
                d.preview.as_mut().map(|p| { (p.shown, p.action, p.want_crop) = (None, None, None); (p.popover.clone(), p.picture.clone()) })
            };
            if let Some((pop, pic)) = widgets {
                if pop.is_visible() { pop.popdown(); }
                pic.set_texture(None);
            }
        };
        fn follow(self: &Rc<Self>, t: &Target) = {
            self.hide_preview();
            match t {
                Target::Ref(_, _, it) => self.jump(it.page, Some(it.y_start_bp)),
                Target::Link(_, _, l) => match &l.dest {
                    LinkDest::Page { page, y_bp } => self.jump(*page, *y_bp),
                    LinkDest::Uri(u) => self.confirm_uri(u),
                    LinkDest::Other => with(self.state.upgrade(), |s| s.toast("This kind of link is not supported")),
                },
            }
        };
        pub(super) fn jump(&self, page: u32, y_bp: Option<f64>) = {
            if page >= self.view.page_count() { return; }
            self.view.set_hovered_ref(None);
            if let Some(a) = self.view.anchor() {
                let mut d = self.d.borrow_mut();
                d.back.push(a);
                if d.back.len() > MAX_HISTORY { d.back.remove(0); }
                d.fwd.clear();
            }
            match y_bp { Some(y) => self.view.scroll_to_point(page, y, JUMP_MARGIN), None => self.view.goto_page(page) }
        };
        fn navigate(&self, forward: bool) -> bool = {
            let a = {
                let mut d = self.d.borrow_mut();
                let a = if forward { d.fwd.pop() } else { d.back.pop() };
                let Some(a) = a else { return false };
                with(self.view.anchor(), |h| if forward { d.back.push(h) } else { d.fwd.push(h) });
                a
            };
            self.hide_preview();
            set! { self.view => set_hovered_ref(None), set_anchor(a) };
            true
        };
        fn pdf_has_focus(&self, state: &WindowState) -> bool = {
            let Some(win) = self.view.root().and_downcast::<gtk::Window>() else { return false };
            if win != *state.window.upcast_ref::<gtk::Window>() && !win.is_active() { return false; }
            let Some(f) = GtkWindowExt::focus(&win) else { return false };
            f == *self.view.upcast_ref::<gtk::Widget>() || state.pdf.get().is_some_and(|p| f.is_ancestor(p.content()))
        };
        fn confirm_uri(self: &Rc<Self>, uri: &str) = {
            let Some(state) = self.state.upgrade() else { return };
            if state.scripted && self.uri_hook.borrow().is_none() { return state.toast("Links are not opened in runs that quit by themselves"); }
            let dlg = alert("Open Link?", Some(uri), None::<&gtk::Widget>, &[("cancel", "_Cancel"), ("open", "_Open Link")], "open", "open", None);
            let target = uri.to_string();
            dlg.connect_response(None, weak_cb!(self, |l, d, resp| {
                { let mut ld = l.d.borrow_mut(); if ld.uri_dlg.as_ref() == Some(d) { ld.uri_dlg = None; } }
                if resp != "open" { return; }
                if let Some(h) = l.uri_hook.borrow().as_ref() { h(&target); return; }
                let Some(s) = l.state.upgrade() else { return };
                let (par, ws) = (l.view.root().and_downcast::<gtk::Window>(), Rc::downgrade(&s));
                gtk::UriLauncher::new(&target).launch(par.as_ref(), None::<&gio::Cancellable>, move |r| {
                    if let (Err(e), Some(s)) = (r, ws.upgrade()) && !e.matches(gtk::DialogError::Dismissed) {
                        s.toast(&format!("Could not open the link: {e}"));
                    }
                });
            }));
            self.d.borrow_mut().uri_dlg = Some(dlg.clone());
            dlg.present(Some(&dialog_parent(&self.view, &state.window)));
        };
    }
}

methods! {
    fn is_self_def(it: &MathItem, p: u32, ry: Option<f64>, py: Option<f64>) -> bool =
        it.page == p && (py.is_some_and(|y| (y - it.y_start_bp).abs() < SELF_DEF_Y_TOL) || ry.is_some_and(|y| (y - it.y_start_bp).abs() < SELF_DEF_Y_TOL));
    fn has_valid_bbox((x, y, w, h): (f64, f64, f64, f64)) -> bool = x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite() && w > 1.0 && h > 1.0;
    fn clamp_region((pw, ph): (f64, f64), (x, y, w, h): (f64, f64, f64, f64)) -> (f64, f64, f64, f64) = {
        let ((pw, ph), (rx, ry)) = ((pw.max(1.0), ph.max(1.0)), (x.clamp(0.0, pw.max(1.0)), y.clamp(0.0, ph.max(1.0))));
        (rx, ry, ((x + w).clamp(rx, pw) - rx).max(1.0), ((y + h).clamp(ry, ph) - ry).max(1.0))
    };
    fn item_preview_region(sz: (f64, f64), bbox: (f64, f64, f64, f64), zoom: f64, vw: f64) -> ((f64, f64, f64, f64), f64) = {
        let r = clamp_region(sz, bbox);
        let s = zoom.clamp(0.85, MAX_PREVIEW_ZOOM).min(MAX_PREVIEW_SIZE.0.min((vw * 0.9).max(160.0)) / r.2).min(MAX_PREVIEW_SIZE.1 / r.3);
        (r, (r.2 * s).max(1.0))
    };
    pub fn preview_region(sz: (f64, f64), y_bp: Option<f64>, zoom: f64, vw: f64) -> ((f64, f64, f64, f64), f64) = {
        let ((pw, ph), z) = ((sz.0.max(1.0), sz.1.max(1.0)), zoom.clamp(0.1, MAX_PREVIEW_ZOOM));
        let w = (pw * z).min(MAX_PREVIEW_SIZE.0.min((vw * 0.9).max(160.0)));
        let (rw, rh) = (w / z, ((ph * z / 4.0).min(MAX_PREVIEW_SIZE.1) / z).min(ph));
        let ry = y_bp.map_or(0.0, |y| (y - rh / 4.0).clamp(0.0, (ph - rh).max(0.0)));
        ((((pw - rw) / 2.0).max(0.0), ry, rw, rh), w)
    };
    fn links_of(s: &WindowState) -> Option<Rc<Links>> = s.pdf.get()?.inner.links.get().cloned();
    pub fn install(state: &Rc<WindowState>) = {
        let Some(pdf) = state.pdf.get() else { return };
        install_pdf_css();
        let view = pdf.view().clone();
        let links = Rc::new(Links { state: Rc::downgrade(state), view: view.clone(), uri_hook: RefCell::default(), d: RefCell::default() });
        let _ = pdf.inner.links.set(links.clone());

        let motion = gtk::EventControllerMotion::new();
        motion.connect_motion(weak_cb!(&links, |l, _m, x, y| l.pointer_moved(x, y)));
        motion.connect_leave(weak_cb!(&links, |l, _m| l.pointer_left()));
        view.add_controller(motion);

        let click = build! { gtk::GestureClick; button: 0 };
        click.connect_pressed(weak_cb!(&links, |l, g, n, x, y| {
            l.hide_preview();
            match g.current_button() {
                8 | 9 => { l.navigate(g.current_button() == 9); g.set_state(gtk::EventSequenceState::Claimed); }
                b => {
                    let m = g.current_event_state() & (gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK | gdk::ModifierType::ALT_MASK);
                    l.d.borrow_mut().press = (b == 1 && n == 1 && m.is_empty()).then_some((x, y));
                }
            }
        }));
        click.connect_released(weak_cb!(&links, |l, g, _n, x, y| {
            let p = l.d.borrow_mut().press.take();
            if let Some((px, py)) = p && (x - px).hypot(y - py) <= CLICK_SLOP && let Some(t) = l.hover_target(x, y) {
                g.set_state(gtk::EventSequenceState::Claimed);
                l.follow(&t);
            }
        }));
        view.add_controller(click);

        let (keys, w) = (gtk::EventControllerKey::new(), Rc::downgrade(&links));
        keys.connect_key_pressed(move |_, k, _, m| {
            let Some(l) = w.upgrade() else { return glib::Propagation::Proceed };
            l.hide_preview();
            if k == gdk::Key::BackSpace && m.is_empty() && l.navigate(false) { glib::Propagation::Stop } else { glib::Propagation::Proceed }
        });
        view.add_controller(keys);

        view.set_has_tooltip(true);
        let w = Rc::downgrade(&links);
        view.connect_query_tooltip(move |_, x, y, kb, tip| {
            if kb { return false; }
            let Some(l) = w.upgrade() else { return false };
            let Some((p, _, link)) = l.hit(f64::from(x), f64::from(y)) else { return false };
            let LinkDest::Uri(u) = &link.dest else { return false };
            tip.set_text(Some(u));
            with(l.rect_to_widget(p, link.area), |r| tip.set_tip_area(&r));
            true
        });
        view.connect_changed(weak_cb!(&links, |l, v| {
            l.request_visible();
            let (hide, pic) = {
                let d = l.d.borrow();
                let h = d.preview.as_ref().is_some_and(|p| p.popover.is_visible() && (p.scroll != v.scroll_position() || (p.zoom - v.zoom()).abs() > 1e-9));
                (h, d.preview.as_ref().map(|p| p.picture.clone()))
            };
            if hide { l.hide_preview(); }
            with(pic, |p| p.set_dark(v.is_dark()));
        }));
        view.connect_unmap(weak_cb!(&links, |l, _v| l.hide_preview()));
        let w = Rc::downgrade(&links);
        goto::add_back_handler(state, move |s| w.upgrade().filter(|l| l.pdf_has_focus(s)).is_some_and(|l| l.navigate(false)));
    };
    pub fn set_uri_hook(s: &WindowState, h: Option<Box<UriHook>>) = with(links_of(s), |l| { l.uri_hook.replace(h); });
    pub fn uri_dialog(s: &WindowState) -> Option<adw::AlertDialog> = links_of(s)?.d.borrow().uri_dlg.clone();
    pub fn page_links(s: &WindowState, p: u32) -> Option<Vec<Link>> = links_of(s)?.d.borrow().links.get(&p).cloned();
    pub fn pointer_moved(s: &WindowState, x: f64, y: f64) = with(links_of(s), |l| l.pointer_moved(x, y));
    pub fn pointer_left(s: &WindowState) = with(links_of(s), |l| l.pointer_left());
    pub fn click(s: &WindowState, x: f64, y: f64) -> bool = links_of(s).is_some_and(|l| l.hover_target(x, y).is_some_and(|t| { l.follow(&t); true }));
    pub fn back(s: &WindowState) -> bool = links_of(s).is_some_and(|l| l.navigate(false));
    pub fn history_len(s: &WindowState) -> usize = links_of(s).map_or(0, |l| l.d.borrow().back.len());
    pub fn pdf_has_focus(s: &WindowState) -> bool = links_of(s).is_some_and(|l| l.pdf_has_focus(s));
    pub fn answer_uri_dialog(s: &WindowState, r: &str) -> bool = { let Some(d) = uri_dialog(s) else { return false }; d.emit_by_name::<()>("response", &[&r]); d.force_close(); true };
    pub fn preview(s: &WindowState) -> Option<(gtk::Popover, PagePicture, u32, usize)> = {
        let l = links_of(s)?;
        let d = l.d.borrow();
        let (p, sh) = (d.preview.as_ref()?, d.preview.as_ref()?.shown.as_ref()?);
        p.popover.is_visible().then(|| (p.popover.clone(), p.picture.clone(), sh.page(), sh.index()))
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemma_pdf::MathItemKind;
    #[test]
    fn preview_region_and_self_def_guard() {
        let ((rx, ry, rw, rh), w) =
            item_preview_region((468.0, 648.0), (56.0, 200.0, 356.0, 96.0), 1.25, 800.0);
        assert_eq!((rx, ry, rw, rh), (56.0, 200.0, 356.0, 96.0));
        assert!((w - 445.0).abs() < 1e-6 && w * (rh / rw) <= MAX_PREVIEW_SIZE.1 + 1e-6);
        let item = MathItem {
            kind: MathItemKind::Theorem,
            number: "8.3".into(),
            name: Some("Yoneda".into()),
            title: "Theorem 8.3".into(),
            page: 5,
            y_start_bp: 120.0,
            y_end_bp: 200.0,
            bbox_bp: (50.0, 114.0, 400.0, 92.0),
            snippet: "".into(),
        };
        assert!(
            is_self_def(&item, 5, Some(122.0), Some(126.0))
                && !is_self_def(&item, 5, Some(220.0), Some(224.0))
                && !is_self_def(&item, 6, Some(122.0), Some(126.0))
        );
    }
}
