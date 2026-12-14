//! Collapsible strip of pinned theorem / definition / equation crops above the PDF view.

use super::page_picture::PagePicture;
use super::pdf_controller::Inner as PdfInner;
use super::{
    ellip_lbl, flat_btn, hbox, hscroller, install_pdf_css, lbl, scroll_into_view_h, set_a11y,
    stop_id, toggle_class, vbox, with,
};
use adw::prelude::*;
use gtk::{gdk, glib};
use lemma_pdf::{CropReq, PdfCmd};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::time::Duration;

pub const MAX_PINNED: usize = 6;
pub const PORTAL_CROP_ID_BASE: u64 = 1u64 << 62;
const MAX_CROP_W: f64 = 364.0;
const MAX_CROP_H: f64 = 160.0;
const MAX_LOGICAL_SCALE: f64 = 1.25;
const MAX_IN_FLIGHT: usize = 3;
const ATTENTION_MS: Duration = Duration::from_millis(550);
const FALLBACK_MS: Duration = Duration::from_millis(400);

#[inline]
pub fn is_portal_crop_id(id: u64) -> bool {
    id >= PORTAL_CROP_ID_BASE
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PinnedSpec {
    pub page: u32,
    pub page_label: String,
    pub label: String,
    pub region_bp: (f64, f64, f64, f64),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CropState {
    Pending,
    InFlight(u64),
    Ready,
}

struct Card {
    id: u64,
    spec: PinnedSpec,
    state: CropState,
    root: gtk::Box,
    page_lbl: gtk::Label,
    pic: PagePicture,
    attn: Option<glib::SourceId>,
}
impl Card {
    methods! {
        fn detach(mut self, parent: &gtk::Box) = { stop_id(&mut self.attn); parent.remove(&self.root); };
        fn reset_crop(&mut self, ds: f64, clear: bool) = {
            let (rw, rh, dw, _) = crop_metrics(self.spec.region_bp, ds);
            set! { self.pic => set_page_size((rw, rh)), set_fixed_width(Some(dw)) };
            if clear { self.pic.set_texture(None); }
            self.state = CropState::Pending;
        };
    }
}

#[derive(Default)]
struct PortalData {
    collapsed: bool,
    doc_gen: u64,
    dark: bool,
    ds: f64,
    next_id: u64,
    crop_seq: u64,
    cards: Vec<Card>,
    fallback: Option<glib::SourceId>,
}

pub struct Portal {
    self_weak: Weak<Self>,
    host: Weak<PdfInner>,
    root: gtk::Box,
    toggle_btn: gtk::Button,
    toggle_icon: gtk::Image,
    header_lbl: gtk::Label,
    revealer: gtk::Revealer,
    scroller: gtk::ScrolledWindow,
    cards_box: gtk::Box,
    d: RefCell<PortalData>,
}

impl Portal {
    methods! {
        pub(super) fn new(host: Weak<PdfInner>) -> Rc<Self> = {
            install_pdf_css();
            let (root, header) = (vbox(0, &["lemma-portal"]), hbox(6, &["lemma-portal-header"]));
            root.set_visible(false);
            let (toggle_icon, header_lbl, tc, sp) = (gtk::Image::from_icon_name("pan-down-symbolic"), lbl("Pinned References (0)", &[]), hbox(4, &[]), hbox(0, &[]));
            header_lbl.set_xalign(0.0);
            sp.set_hexpand(true);
            pack!(tc, toggle_icon, header_lbl);
            let toggle_btn = gtk::Button::new();
            set! { toggle_btn => set_child(Some(&tc)), set_css_classes(&["flat", "lemma-portal-toggle"]), set_tooltip_text(Some("Collapse pinned references")) };
            set_a11y(&toggle_btn, "Collapse pinned references");
            let clear = gtk::Button::with_label("Clear All");
            set! { clear => set_css_classes(&["flat", "lemma-portal-clear"]), set_tooltip_text(Some("Unpin all references")) };
            set_a11y(&clear, "Clear all pinned references");
            pack!(header, toggle_btn, sp, clear);
            let cards_box = hbox(8, &["lemma-portal-cards"]);
            let scroller = hscroller(&cards_box, "lemma-portal-scroller");
            let revealer = build! { gtk::Revealer; transition_type: gtk::RevealerTransitionType::SlideDown, transition_duration: 150, reveal_child: true, child: &scroller };
            pack!(root, header, revealer);

            Rc::new_cyclic(|weak: &Weak<Self>| {
                let (wt, wc) = (weak.clone(), weak.clone());
                toggle_btn.connect_clicked(move |_| with(wt.upgrade(), |p| { let c = !p.d.borrow().collapsed; p.set_collapsed(c); }));
                clear.connect_clicked(move |_| with(wc.upgrade(), |p| p.unpin_all()));
                let d = PortalData { ds: 1.0, ..Default::default() };
                Self { self_weak: weak.clone(), host, root, toggle_btn, toggle_icon, header_lbl, revealer, scroller, cards_box, d: RefCell::new(d) }
            })
        };
        pub fn widget(&self) -> &gtk::Box = &self.root;
        pub fn snapshot_specs(&self) -> Vec<PinnedSpec> = self.d.borrow().cards.iter().map(|c| c.spec.clone()).collect();
        pub fn set_document(&self, g: u64, dark: bool, ds: f64) = self.reset_theme(Some((g, ds)), dark);
        pub fn set_dark(&self, dark: bool) = self.reset_theme(None, dark);
        fn push_card(&self, d: &mut PortalData, spec: PinnedSpec) -> usize = {
            d.next_id += 1;
            let card = self.build_card(d.next_id, spec, d.ds, d.dark);
            self.cards_box.append(&card.root);
            d.cards.push(card);
            d.cards.len()
        };
        pub fn crop_arrived(&self, req: CropReq, tex: &gdk::Texture) = {
            let hit = {
                let mut d = self.d.borrow_mut();
                if req.generation != d.doc_gen { return; }
                d.cards.iter_mut().find(|c| c.state == CropState::InFlight(req.id))
                    .is_some_and(|c| { c.pic.set_page_texture(Some(tex), req.dark); c.state = CropState::Ready; true })
            };
            if hit { self.drain_queue(false); }
        };
        pub fn unpin_all(&self) = {
            let cards: Vec<_> = { let mut d = self.d.borrow_mut(); stop_id(&mut d.fallback); std::mem::take(&mut d.cards) };
            for c in cards { c.detach(&self.cards_box); }
            self.sync_header(0);
        };
        pub fn restore_specs(&self, specs: Vec<PinnedSpec>) = {
            self.unpin_all();
            let n = { let mut d = self.d.borrow_mut(); for spec in dedup_and_cap_specs(specs, MAX_PINNED) { self.push_card(&mut d, spec); } d.cards.len() };
            self.sync_header(n);
            self.drain_queue(false);
        };
        fn sync_header(&self, n: usize) = { self.header_lbl.set_text(&format!("Pinned References ({n})")); self.root.set_visible(n > 0); };
        fn set_collapsed(&self, collapsed: bool) = {
            { let mut d = self.d.borrow_mut(); if d.collapsed == collapsed { return; } d.collapsed = collapsed; }
            self.revealer.set_reveal_child(!collapsed);
            let (icon, tip) = if collapsed { ("pan-end-symbolic", "Expand pinned references") } else { ("pan-down-symbolic", "Collapse pinned references") };
            self.toggle_icon.set_icon_name(Some(icon));
            self.toggle_btn.set_tooltip_text(Some(tip));
            set_a11y(&self.toggle_btn, tip);
        };
        fn reset_theme(&self, doc: Option<(u64, f64)>, dark: bool) = {
            let drain = {
                let mut d = self.d.borrow_mut();
                let ch = std::mem::replace(&mut d.dark, dark) != dark || doc.is_some();
                if let Some((g, ds)) = doc {
                    d.doc_gen = g;
                    d.ds = if ds.is_finite() && ds >= 1.0 { ds.min(4.0) } else { 1.0 };
                }
                let ds = d.ds;
                for c in &mut d.cards { c.pic.set_dark(dark); if ch { c.reset_crop(ds, false); } }
                if ch { stop_id(&mut d.fallback); }
                ch
            };
            toggle_class(&self.root, "dark-pages", dark);
            if drain { self.drain_queue(false); }
        };
        pub fn pin(&self, spec: PinnedSpec) = {
            self.set_collapsed(false);
            let existing = {
                let mut d = self.d.borrow_mut();
                let ds = d.ds;
                d.cards.iter_mut().find(|c| c.spec.page == spec.page && c.spec.label == spec.label).map(|c| {
                    let ch = c.spec.region_bp != spec.region_bp;
                    if c.spec.page_label != spec.page_label { c.page_lbl.set_text(&format!("p. {}", spec.page_label)); }
                    c.spec = spec.clone();
                    if ch { c.reset_crop(ds, true); }
                    (c.id, ch)
                })
            };
            if let Some((id, ch)) = existing { self.highlight_card(id); if ch { self.drain_queue(false); } return; }
            let (evicted, n) = {
                let mut d = self.d.borrow_mut();
                let mut ev = Vec::new();
                while d.cards.len() >= MAX_PINNED { ev.push(d.cards.remove(0)); }
                let n = self.push_card(&mut d, spec);
                (ev, n)
            };
            for c in evicted { c.detach(&self.cards_box); }
            self.sync_header(n);
            self.drain_queue(false);
        };
        fn build_card(&self, id: u64, spec: PinnedSpec, ds: f64, dark: bool) -> Card = {
            let (rw, rh, dw, _) = crop_metrics(spec.region_bp, ds);
            let (root, header) = (vbox(0, &["card", "lemma-portal-card"]), hbox(2, &["lemma-portal-card-header"]));
            root.set_valign(gtk::Align::Start);
            let title = ellip_lbl(&spec.label, &["lemma-portal-card-title"]);
            set! { title => set_max_width_chars(26), set_tooltip_text(Some(&spec.label)) };
            let page_lbl = lbl(&format!("p. {}", spec.page_label), &["caption", "dim-label", "lemma-portal-card-page"]);
            pack!(header, title, page_lbl);
            for (icon, tip, verb, act) in [
                ("go-jump-symbolic", "Jump to location", "Jump to", 0u8),
                ("edit-copy-symbolic", "Insert or copy reference", "Cite", 1),
                ("window-close-symbolic", "Unpin", "Unpin", 2),
            ] {
                let b = flat_btn(icon, tip, &format!("{verb} {}", spec.label), &["flat"]);
                let w = self.self_weak.clone();
                b.connect_clicked(move |_| with(w.upgrade(), |p| p.card_action(id, act)));
                header.append(&b);
            }
            let pic = PagePicture::new();
            set! { pic => set_page_size((rw, rh)), set_fixed_width(Some(dw)), set_dark(dark), set_halign(gtk::Align::Center), set_valign(gtk::Align::Center) };
            let frame = vbox(0, &["lemma-portal-crop-frame"]);
            set! { frame => set_tooltip_text(Some("Click to jump to location")), set_overflow(gtk::Overflow::Hidden), set_cursor_from_name(Some("pointer")), append(&pic) };
            let (click, w) = (build! { gtk::GestureClick; button: 1 }, self.self_weak.clone());
            click.connect_released(move |g, _, _, _| with(w.upgrade(), |p| { g.set_state(gtk::EventSequenceState::Claimed); p.card_action(id, 0); }));
            frame.add_controller(click);
            pack!(root, header, frame);
            Card { id, spec, state: CropState::Pending, root, page_lbl, pic, attn: None }
        };
        fn card_action(&self, id: u64, act: u8) = {
            if act == 2 {
                let (card, n) = {
                    let mut d = self.d.borrow_mut();
                    let Some(pos) = d.cards.iter().position(|c| c.id == id) else { return };
                    let c = d.cards.remove(pos);
                    (c, d.cards.len())
                };
                card.detach(&self.cards_box);
                self.sync_header(n);
                return self.drain_queue(false);
            }
            let spec = self.d.borrow().cards.iter().find(|c| c.id == id).map(|c| c.spec.clone());
            if let (Some(spec), Some(h)) = (spec, self.host.upgrade()) {
                if act == 0 { h.jump_to(spec.page, Some(spec.region_bp.1)); } else { h.cite_label(&spec.label); }
            }
        };
        fn highlight_card(&self, id: u64) = {
            let root = {
                let mut d = self.d.borrow_mut();
                let Some(c) = d.cards.iter_mut().find(|c| c.id == id) else { return };
                stop_id(&mut c.attn);
                c.root.add_css_class("attention");
                let w = self.self_weak.clone();
                c.attn = Some(glib::timeout_add_local_once(ATTENTION_MS, move || {
                    let root = w.upgrade().and_then(|p| p.d.borrow_mut().cards.iter_mut().find(|c| c.id == id).map(|c| { c.attn = None; c.root.clone() }));
                    with(root, |r| r.remove_css_class("attention"));
                }));
                c.root.clone()
            };
            scroll_into_view_h(&self.scroller, &self.cards_box, &root);
        };
        fn drain_queue(&self, force_one: bool) = {
            let reqs = {
                let mut d = self.d.borrow_mut();
                let d = &mut *d;
                if d.doc_gen == 0 { stop_id(&mut d.fallback); return; }
                let mut inf = d.cards.iter().filter(|c| matches!(c.state, CropState::InFlight(_))).count();
                let (limit, g, dark, ds, mut reqs) = (if force_one { inf + 1 } else { MAX_IN_FLIGHT }, d.doc_gen, d.dark, d.ds, Vec::new());
                for c in &mut d.cards {
                    if inf >= limit { break; }
                    if c.state == CropState::Pending {
                        let seq = d.crop_seq;
                        d.crop_seq = seq.wrapping_add(1) & (PORTAL_CROP_ID_BASE - 1);
                        let id = PORTAL_CROP_ID_BASE | seq;
                        c.state = CropState::InFlight(id);
                        reqs.push(CropReq { id, generation: g, page: c.spec.page, region_bp: c.spec.region_bp, scale: crop_metrics(c.spec.region_bp, ds).3, dark });
                        inf += 1;
                    }
                }
                if d.cards.iter().any(|c| c.state == CropState::Pending) {
                    if d.fallback.is_none() {
                        let w = self.self_weak.clone();
                        d.fallback = Some(glib::timeout_add_local_once(FALLBACK_MS, move || with(w.upgrade(), |p| { p.d.borrow_mut().fallback = None; p.drain_queue(true); })));
                    }
                } else { stop_id(&mut d.fallback); }
                reqs
            };
            with(self.host.upgrade(), |h| for r in reqs { h.send(PdfCmd::RenderCrop(r)); });
        };
    }
}

methods! {
    fn crop_metrics(r: (f64, f64, f64, f64), ds: f64) -> (f64, f64, i32, f64) = {
        let (rw, rh) = (if r.2.is_finite() && r.2 > 1.0 { r.2 } else { 1.0 }, if r.3.is_finite() && r.3 > 1.0 { r.3 } else { 1.0 });
        let ls = (MAX_CROP_W / rw).min(MAX_CROP_H / rh).min(MAX_LOGICAL_SCALE);
        let sd = if ds.is_finite() && ds >= 1.0 { ds.min(4.0) } else { 1.0 };
        (rw, rh, (rw * ls).round().clamp(16.0, MAX_CROP_W) as i32, (ls * sd).clamp(0.5, 4.0))
    };
    fn dedup_and_cap_specs(specs: Vec<PinnedSpec>, max: usize) -> Vec<PinnedSpec> = {
        let mut out: Vec<PinnedSpec> = Vec::with_capacity(specs.len().min(max));
        for s in specs {
            if let Some(e) = out.iter_mut().find(|x| x.page == s.page && x.label == s.label) { *e = s; }
            else { if out.len() >= max { out.remove(0); } out.push(s); }
        }
        out
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn crop_ids_metrics_and_dedup() {
        assert!(
            !is_portal_crop_id(PORTAL_CROP_ID_BASE - 1)
                && is_portal_crop_id(PORTAL_CROP_ID_BASE | 17)
        );
        let (_, _, w, s) = crop_metrics((50.0, 100.0, 420.0, 120.0), 2.0);
        assert!(
            w <= MAX_CROP_W as i32
                && s > 1.5
                && s <= 4.0
                && crop_metrics((50.0, 100.0, 100.0, 30.0), 1.0).2 == 125
        );
        let mk = |p, l: &str, pl: &str| PinnedSpec {
            page: p,
            page_label: pl.into(),
            label: l.into(),
            region_bp: (72.0, 120.0, 400.0, 100.0),
        };
        let mut items: Vec<_> = (0..8)
            .map(|i| mk(i, &format!("Theorem {i}"), &(i + 1).to_string()))
            .collect();
        items.push(mk(7, "Theorem 7", "vii"));
        let k = dedup_and_cap_specs(items, MAX_PINNED);
        assert_eq!(
            (
                k.len(),
                k[0].label.as_str(),
                k[MAX_PINNED - 1].page_label.as_str()
            ),
            (MAX_PINNED, "Theorem 2", "vii")
        );
    }
}
