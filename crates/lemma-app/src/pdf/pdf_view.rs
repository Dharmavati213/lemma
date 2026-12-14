//! `PdfView`: custom `gtk::Scrollable` widget rendering PDF pages from cached textures.

use super::geometry::{self, Rect};
use super::texture_cache::TextureCache;
use super::{add_shortcut, fade_alpha, rgba, toggle_class, with};
use crate::ui::IdleCoalescer;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene, gsk};
use lemma_pdf::{
    Anchor, PageKey, PageLayout, RenderReq, Rendered, SearchMatch, SpreadMode, page_pixels,
    scale_q, tile_grid, tile_rect,
};
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::time::{Duration, Instant};

pub const PAGE_GAP: f64 = 12.0;
pub const RERENDER_DELAY: Duration = Duration::from_millis(120);
const FLASH_HOLD: Duration = Duration::from_millis(250);
pub const FLASH_DURATION: Duration = Duration::from_millis(850);
pub const DEFAULT_CACHE_BYTES: usize = 96 << 20;
const WHEEL_ZOOM_STEP: f64 = 1.1;
const ZOOM_STEP: f64 = 1.2;
const SCROLL_STEP: f64 = 48.0;
const SCROLL_DIR_THRESHOLD: f64 = 64.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Fit {
    #[default]
    Width,
    Page,
    #[serde(other)]
    None,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reveal {
    Always,
    IfHidden,
}

pub type PageRect = (f64, f64, f64, f64);
pub(super) type HighlightMap = HashMap<u32, Vec<(Vec<PageRect>, (f32, f32, f32, f32))>>;
type RequestFn = dyn Fn(Vec<RenderReq>);
type InverseFn = dyn Fn(u32, f64, f64);
type ChangedFn = dyn Fn(&PdfView);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChangedId(u64);
struct Doc {
    generation: u64,
    layout: PageLayout,
}
struct Flash {
    page: u32,
    boxes: Vec<PageRect>,
    started: Instant,
}
#[derive(Clone, Copy)]
struct Synced {
    page: u32,
    rect: PageRect,
    generation: u64,
    zoom: f64,
    scroll: (f64, f64),
}

#[derive(Default)]
struct Overlays {
    search: HashMap<u32, Vec<SearchMatch>>,
    current_match: Option<(u32, usize)>,
    highlights: HighlightMap,
    selection: Option<(u32, Vec<PageRect>)>,
    hovered_ref: Option<(u32, Vec<PageRect>)>,
    flash: Option<Flash>,
    synced: Option<Synced>,
}

#[derive(Default)]
struct Model {
    doc: Option<Doc>,
    zoom: f64,
    fit: Fit,
    spread: SpreadMode,
    fitted: (f64, f64),
    target_q: u16,
    device_scale: f64,
    cache: TextureCache,
    outstanding: Vec<RenderReq>,
    extra: Range<u32>,
    dark: bool,
    pointer: Option<(f64, f64)>,
    gesture_start_zoom: f64,
    max_snapshot: Duration,
    received: usize,
    resized: usize,
    trim_margins: bool,
    content_crop: Option<(f64, f64, f64, f64)>,
    held: Option<(Anchor, Instant)>,
    pending_reveal: Option<(u64, u32, PageRect, Reveal)>,
    has_stale: bool,
    last_scroll_y: f64,
    scroll_run: f64,
    scroll_dir: i8,
    ov: Overlays,
}

methods! {
    fn fit_zoom_trimmed(fit: Fit, l: &PageLayout, (w, h): (f64, f64), trim: bool, crop: Option<(f64, f64, f64, f64)>) -> Option<f64> = {
        let z = match fit {
            Fit::Width if w > 0.0 => {
                let base = l.fit_width_zoom(w);
                match crop.filter(|&(a, _, b, _)| trim && a.is_finite() && b.is_finite() && b > a) {
                    Some((a, _, b, _)) => base / (b - a).clamp(0.35, 1.0),
                    None => base,
                }
            }
            Fit::Page if w > 0.0 && h > 0.0 => l.fit_page_zoom(w, h),
            _ => return None,
        };
        Some(geometry::clamp_zoom(z))
    };
    fn trimmed_center_x(l: &PageLayout, zoom: f64, vw: f64, trim: bool, crop: Option<(f64, f64, f64, f64)>) -> Option<f64> = {
        let (a, _, b, _) = crop.filter(|&(a, _, b, _)| trim && a.is_finite() && b.is_finite() && b > a)?;
        let cw = l.content_size(zoom).0;
        (cw > vw).then(|| (cw * ((a + b) * 0.5).clamp(0.0, 1.0) - vw * 0.5).clamp(0.0, (cw - vw).max(0.0)))
    };
    fn bitmap_bytes(sb: (f64, f64), sq: u16, tile: Option<(u16, u16)>) -> usize = {
        let (w, h) = tile.map_or_else(|| page_pixels(sb, sq), |t| { let (_, _, w, h) = tile_rect(sb, sq, t); (w, h) });
        (w.max(0) as usize).saturating_mul(h.max(0) as usize).saturating_mul(4)
    };
    fn page_rect(l: &PageLayout, p: u32, z: f64, vw: f64) -> Rect = { let (x, y, w, h) = l.page_rect(p, z, vw); Rect::new(x, y, w, h) };
    fn grect(r: Rect) -> graphene::Rect = graphene::Rect::new(r.x as f32, r.y as f32, r.width as f32, r.height as f32);
    fn draw_rects(s: &gtk::Snapshot, pg: Rect, z: f64, rs: &[PageRect], (px, py, min, rad): (f64, f64, f64, f32), fill: gdk::RGBA, edge: Option<(f32, gdk::RGBA)>) = {
        for &(x, y, w, h) in rs {
            let gr = grect(Rect::new(pg.x + x * z - px, pg.y + y * z - py, (w * z).max(min) + 2.0 * px, (h * z).max(min) + 2.0 * py));
            let rr = gsk::RoundedRect::from_rect(gr, rad);
            s.push_rounded_clip(&rr);
            s.append_color(&fill, &gr);
            s.pop();
            with(edge, |(bw, c)| s.append_border(&rr, &[bw; 4], &[c; 4]));
        }
    };
    fn reveal_scroll(l: &PageLayout, z: f64, p: u32, (bx, by, bw, bh): PageRect, (w, h): (f64, f64), (sx, sy): (f64, f64), rev: Reveal) -> Option<(f64, f64)> = {
        let (x, y) = l.to_view(p, bx, by, z, w);
        let br = Rect::new(x, y, bw * z, bh * z);
        if rev == Reveal::IfHidden && Rect::new(sx, sy, w, h).contains(&br) { return None; }
        let nx = if br.x >= sx && br.x + br.width <= sx + w { sx } else { br.x + br.width / 2.0 - w / 2.0 };
        Some((nx, br.y - h / 3.0))
    };
}

impl Model {
    methods! {
        fn new(cap: usize) -> Self = Self { zoom: 1.0, device_scale: 1.0, gesture_start_zoom: 1.0, cache: TextureCache::new(cap), ..Self::default() };
        fn key(&self, g: u64, page: u32, sq: u16, tile: Option<(u16, u16)>) -> PageKey = PageKey { generation: g, page, scale_q: sq, tile, dark: self.dark };
        fn visible(&self, sy: f64, h: f64) -> Range<u32> = self.doc.as_ref().map_or(0..0, |d| d.layout.visible(sy, sy + h, self.zoom));
        fn fit_zoom(&self, l: &PageLayout, sz: (f64, f64)) -> Option<f64> = fit_zoom_trimmed(self.fit, l, sz, self.trim_margins, self.content_crop);
        fn trim_x(&self, l: &PageLayout, vw: f64) -> Option<f64> = (self.fit == Fit::Width).then(|| trimmed_center_x(l, self.zoom, vw, self.trim_margins, self.content_crop)).flatten();
        fn rank(&self, k: &PageKey, g: u64) -> (bool, u16, bool, u64) = (k.generation != g, k.scale_q.abs_diff(self.target_q), k.dark != self.dark, u64::MAX - k.generation);
        fn is_cur(&self, k: &PageKey, g: u64) -> bool = k.generation == g && k.scale_q == self.target_q && k.dark == self.dark;
        fn record_scroll(&mut self, sy: f64) = {
            let dy = sy - self.last_scroll_y;
            self.last_scroll_y = sy;
            if dy.abs() <= 0.5 { return; }
            self.scroll_run = if dy.signum() == self.scroll_run.signum() { self.scroll_run + dy } else { dy };
            if self.scroll_run >= SCROLL_DIR_THRESHOLD { self.scroll_dir = 1; }
            else if self.scroll_run <= -SCROLL_DIR_THRESHOLD { self.scroll_dir = -1; }
        };
        fn apply_fit(&mut self, l: &PageLayout, sz: (f64, f64)) -> bool = {
            if self.fit == Fit::None { return false; }
            match self.fit_zoom(l, sz) {
                Some(z) => { let c = (z - self.zoom).abs() > 1e-9; (self.zoom, self.fitted) = (z, sz); c }
                None => { self.fitted = (0.0, 0.0); false }
            }
        };
        fn page_complete(&self, page: u32, vw: f64, vp: Rect) -> bool = {
            let Some(d) = &self.doc else { return false };
            let Some(sz) = d.layout.page_size(page) else { return false };
            if tile_grid(sz, self.target_q).is_none() { return self.cache.contains(&self.key(d.generation, page, self.target_q, None)); }
            let pr = page_rect(&d.layout, page, self.zoom, vw);
            geometry::visible_tiles(sz, self.target_q, pr, vp).into_iter().all(|t| self.cache.contains(&self.key(d.generation, page, self.target_q, Some(t))))
        };
        fn request_q(&self, page: u32, g: u64, vw: f64, vp: Rect) -> u16 = {
            let live = scale_q(self.zoom, self.device_scale);
            if live == self.target_q { return live; }
            let keys = self.cache.keys_of_page(page).iter().filter(|k| k.generation == g && k.dark == self.dark);
            let whole_live = self.doc.as_ref().and_then(|d| d.layout.page_size(page)).is_some_and(|s| tile_grid(s, live).is_none());
            if whole_live && !self.page_complete(page, vw, vp) {
                return keys.filter(|k| k.tile.is_none()).map(|k| k.scale_q).min_by_key(|q| q.abs_diff(live)).unwrap_or(live);
            }
            let rng = live.min(self.target_q)..=live.max(self.target_q);
            keys.filter(|k| k.tile.is_none() || rng.contains(&k.scale_q))
                .min_by_key(|k| (k.scale_q != self.target_q, k.tile.is_some(), k.scale_q.abs_diff(if k.tile.is_none() { live } else { self.target_q })))
                .map_or(live, |k| k.scale_q)
        };
        fn working_set(&self, (w, h): (f64, f64), sc: (f64, f64), extra: Range<u32>) -> Vec<PageKey> = {
            let Some(doc) = &self.doc else { return Vec::new() };
            if self.target_q == 0 { return Vec::new(); }
            let (vp, vis, n) = (Rect::new(sc.0, sc.1, w, h), self.visible(sc.1, h), doc.layout.page_count());
            let ctr = doc.layout.anchor_at(sc.1 + h / 2.0, sc.0, self.zoom).page;
            let mut pages = geometry::render_order_dir(vis.clone(), ctr, n, self.scroll_dir);
            let ex: Vec<u32> = extra.filter(|p| *p < n && !pages.contains(p)).collect();
            pages.extend(ex);
            let (cap, mut bytes, mut keys) = (self.cache.cap(), 0usize, Vec::new());
            let add = |page: u32, bytes: &mut usize, keys: &mut Vec<PageKey>| {
                let Some(sz) = doc.layout.page_size(page) else { return };
                let sq = self.request_q(page, doc.generation, w, vp);
                if tile_grid(sz, sq).is_some() {
                    if vis.contains(&page) {
                        let pr = page_rect(&doc.layout, page, self.zoom, w);
                        for t in geometry::visible_tiles(sz, sq, pr, vp) {
                            *bytes += bitmap_bytes(sz, sq, Some(t));
                            keys.push(self.key(doc.generation, page, sq, Some(t)));
                        }
                    }
                } else {
                    let pb = bitmap_bytes(sz, sq, None);
                    if vis.contains(&page) || *bytes + pb <= cap { *bytes += pb; keys.push(self.key(doc.generation, page, sq, None)); }
                }
            };
            let ahead = pages.iter().position(|p| !vis.contains(p)).unwrap_or(pages.len());
            for &p in &pages[..ahead] { add(p, &mut bytes, &mut keys); }
            if !vis.is_empty() {
                let live = scale_q(self.zoom, self.device_scale);
                for p in [vis.end - 1, vis.end] {
                    let Some(sz) = doc.layout.page_size(p) else { continue };
                    let sq = self.request_q(p, doc.generation, w, vp);
                    if tile_grid(sz, sq).is_none() { continue; }
                    let band = geometry::tiles_below(sz, sq, page_rect(&doc.layout, p, self.zoom, w), vp);
                    if band.is_empty() { continue; }
                    if sq == live {
                        for t in band {
                            let bb = bitmap_bytes(sz, sq, Some(t));
                            if bytes + bb <= cap { bytes += bb; keys.push(self.key(doc.generation, p, sq, Some(t))); }
                        }
                    }
                    break;
                }
            }
            for &p in &pages[ahead..] { add(p, &mut bytes, &mut keys); }
            keys
        };
        fn layers_into(&self, page: u32, g: u64, vw: f64, vp: Rect, out: &mut Vec<PageKey>) -> bool = {
            out.clear();
            let Some(doc) = &self.doc else { return false };
            let sz = doc.layout.page_size(page).unwrap_or((1.0, 1.0));
            let tiled = tile_grid(sz, self.target_q).is_some();
            if !tiled {
                let cur = self.key(g, page, self.target_q, None);
                if self.cache.contains(&cur) { out.push(cur); return false; }
            }
            let (rect, keys) = (page_rect(&doc.layout, page, self.zoom, vw), self.cache.keys_of_page(page));
            let tvis = |k: &PageKey| k.tile.is_none_or(|t| geometry::tile_view_rect(sz, k.scale_q, t, rect).intersects(&vp));
            if tiled && self.page_complete(page, vw, vp) {
                out.extend(keys.iter().copied().filter(|k| k.tile.is_some() && self.is_cur(k, g) && tvis(k)));
                return false;
            }
            let whole = keys.iter().filter(|k| k.tile.is_none()).min_by_key(|k| self.rank(k, g)).copied();
            let best_t = keys.iter().filter(|k| k.tile.is_some() && !self.is_cur(k, g)).min_by_key(|k| self.rank(k, g)).copied();
            let t_ok = best_t.is_some_and(|t| whole.is_none_or(|w| self.rank(&t, g) < self.rank(&w, g)));
            let paper = match whole { Some(k) => { out.push(k); false } None => true };
            if let Some(b) = best_t.filter(|_| t_ok) {
                out.extend(keys.iter().copied().filter(|k| k.tile.is_some() && (k.generation, k.scale_q, k.dark) == (b.generation, b.scale_q, b.dark) && tvis(k)));
            }
            if tiled { out.extend(keys.iter().copied().filter(|k| k.tile.is_some() && self.is_cur(k, g) && tvis(k))); }
            paper
        };
        fn draw(&mut self, s: &gtk::Snapshot, (w, h): (f64, f64), (sx, sy): (f64, f64), pend: bool) = {
            let Some(g) = self.doc.as_ref().map(|d| d.generation) else { return };
            let (scale, vp, z) = (self.device_scale.max(1.0), Rect::new(sx, sy, w, h), self.zoom);
            let snap = |v: f64| (v * scale).round() / scale;
            // Crisp flat drop-shadow + 1px border (zero Cairo Gaussian blur stall).
            let (sh, bd) = if self.dark { (rgba(0.0, 0.0, 0.0, 0.35), rgba(1.0, 1.0, 1.0, 0.10)) } else { (rgba(0.0, 0.0, 0.0, 0.14), rgba(0.0, 0.0, 0.0, 0.18)) };
            let paper = if self.dark { let p = lemma_pdf::dark::PAPER; rgba(p, p, p, 1.0) } else { gdk::RGBA::WHITE };
            let zoom_pend = pend || self.target_q != scale_q(z, self.device_scale);
            let (mut lbuf, mut acc_cache) = (Vec::with_capacity(8), None);
            let mut acc = || *acc_cache.get_or_insert_with(|| adw::StyleManager::default().accent_color_rgba());

            for p in self.visible(sy, h) {
                let (raw, sz) = {
                    let Some(d) = &self.doc else { return };
                    (page_rect(&d.layout, p, z, w), d.layout.page_size(p).unwrap_or((1.0, 1.0)))
                };
                let rect = Rect::new(snap(raw.x - sx), snap(raw.y - sy), raw.width, raw.height);
                s.append_color(&sh, &grect(Rect::new(rect.x + 1.0, rect.y + 2.0, rect.width, rect.height)));
                let b = Rect::new(rect.x - 1.0, rect.y - 1.0, rect.width + 2.0, rect.height + 2.0);
                s.append_border(&gsk::RoundedRect::from_rect(grect(b), 0.0), &[1.0; 4], &[bd; 4]);
                if self.layers_into(p, g, w, vp, &mut lbuf) { s.append_color(&paper, &grect(rect)); }
                for &k in &lbuf {
                    let Some(tex) = self.cache.get(&k) else { continue };
                    let r = geometry::snap_to_pixels(geometry::bitmap_view_rect(sz, k.scale_q, k.tile, rect, scale), scale);
                    let rec = k.dark != self.dark;
                    if rec { geometry::push_color_transform(s, self.dark); }
                    let flt = if !zoom_pend && f64::from(tex.width()) > r.width * scale * 1.25 { gsk::ScalingFilter::Trilinear } else { gsk::ScalingFilter::Linear };
                    s.append_scaled_texture(&tex, flt, &grect(r));
                    if rec { s.pop(); }
                }
                let dr = |rs: &[PageRect], pad, fill, edge| draw_rects(s, rect, z, rs, pad, fill, edge);
                if let Some(hls) = self.ov.highlights.get(&p) {
                    for (rs, (r, g, b, a)) in hls { dr(rs, (1.0, 0.5, 0.0, 2.0), rgba(*r, *g, *b, *a), None); }
                }
                if let Some(ms) = self.ov.search.get(&p) {
                    let (f, cf, ce) = (rgba(0.965, 0.827, 0.176, 0.40), rgba(1.0, 0.471, 0.0, 0.42), rgba(0.902, 0.380, 0.0, 0.95));
                    for (i, parts) in ms.iter().enumerate() {
                        let cur = self.ov.current_match == Some((p, i));
                        dr(parts, (1.0, 1.0, 0.0, 2.0), if cur { cf } else { f }, cur.then_some((1.5, ce)));
                    }
                }
                if let Some((sp, rs)) = &self.ov.selection && *sp == p && !rs.is_empty() {
                    let a = acc();
                    dr(rs, (0.5, 0.5, 0.0, 2.0), rgba(a.red(), a.green(), a.blue(), if self.dark { 0.38 } else { 0.30 }), None);
                }
                if let Some((rp, rs)) = &self.ov.hovered_ref && *rp == p && !rs.is_empty() {
                    let a = acc();
                    dr(rs, (1.0, 0.5, 1.0, 2.0), rgba(a.red(), a.green(), a.blue(), 0.09), None);
                    let ul = rgba(a.red(), a.green(), a.blue(), 0.78);
                    for &(x, y, rw, rh) in rs {
                        let r = Rect::new(rect.x + x * z, rect.y + y * z + (rh * z).max(1.0), (rw * z).max(1.0), 1.5);
                        s.append_color(&ul, &grect(r));
                    }
                }
                if let Some(fl) = &self.ov.flash && fl.page == p && fl.started.elapsed() < FLASH_DURATION {
                    let a = fade_alpha(fl.started.elapsed(), FLASH_HOLD, FLASH_DURATION);
                    let (fill, edge) = if self.dark { (rgba(1.0, 0.87, 0.28, 0.50 * a), rgba(1.0, 0.78, 0.16, 0.95 * a)) }
                    else { (rgba(0.96, 0.83, 0.18, 0.45 * a), rgba(0.90, 0.65, 0.04, 0.9 * a)) };
                    dr(&fl.boxes, (2.0, 2.0, 2.0, 3.0), fill, Some((1.0, edge)));
                }
            }
        };
    }
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub(super) struct Inner {
        pub(super) model: RefCell<Model>,
        pub(super) adj_handlers: RefCell<Vec<(gtk::Adjustment, glib::SignalHandlerId)>>,
        pub(super) request: RefCell<Option<Rc<RequestFn>>>,
        pub(super) inverse: RefCell<Option<Rc<InverseFn>>>,
        pub(super) changed: RefCell<Vec<(ChangedId, Rc<ChangedFn>)>>,
        pub(super) changed_ids: Cell<u64>,
        pub(super) update_idle: IdleCoalescer,
        pub(super) rerender_timer: RefCell<Option<glib::SourceId>>,
        pub(super) flash_tick: RefCell<Option<gtk::TickCallbackId>>,
        pub(super) surface_handler: RefCell<Option<(gdk::Surface, glib::SignalHandlerId)>>,
    }

    #[derive(glib::Properties)]
    #[properties(wrapper_type = super::PdfView)]
    pub struct PdfView {
        #[property(override_interface = gtk::Scrollable, get, set = Self::set_hadjustment, nullable)]
        hadjustment: RefCell<Option<gtk::Adjustment>>,
        #[property(override_interface = gtk::Scrollable, get, set = Self::set_vadjustment, nullable)]
        vadjustment: RefCell<Option<gtk::Adjustment>>,
        #[property(override_interface = gtk::Scrollable, get, set)]
        hscroll_policy: Cell<gtk::ScrollablePolicy>,
        #[property(override_interface = gtk::Scrollable, get, set)]
        vscroll_policy: Cell<gtk::ScrollablePolicy>,
        pub(super) i: Inner,
    }
    impl Default for PdfView {
        fn default() -> Self {
            Self {
                hadjustment: RefCell::new(None),
                vadjustment: RefCell::new(None),
                hscroll_policy: Cell::new(gtk::ScrollablePolicy::Minimum),
                vscroll_policy: Cell::new(gtk::ScrollablePolicy::Minimum),
                i: Inner {
                    model: RefCell::new(Model::new(DEFAULT_CACHE_BYTES)),
                    ..Inner::default()
                },
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for PdfView {
        const NAME: &'static str = "LemmaPdfView";
        type Type = super::PdfView;
        type ParentType = gtk::Widget;
        type Interfaces = (gtk::Scrollable,);
        fn class_init(k: &mut Self::Class) {
            k.set_css_name("pdfview");
            k.set_accessible_role(gtk::AccessibleRole::Document);
        }
    }
    #[glib::derived_properties]
    impl ObjectImpl for PdfView {
        fn constructed(&self) {
            self.parent_constructed();
            let o = self.obj();
            set! { o => set_overflow(gtk::Overflow::Hidden), set_focusable(true), add_css_class("lemma-pdf-view"), install_controllers() };
        }
        fn dispose(&self) {
            while let Some(c) = self.obj().first_child() {
                c.unparent();
            }
            self.i.update_idle.cancel();
            let rt = self.i.rerender_timer.take();
            with(rt, glib::SourceId::remove);
            with(self.i.flash_tick.take(), gtk::TickCallbackId::remove);
            for (a, id) in self.i.adj_handlers.take() {
                a.disconnect(id);
            }
        }
    }
    impl WidgetImpl for PdfView {
        fn realize(&self) {
            self.parent_realize();
            let o = self.obj();
            let Some(s) = o.native().and_then(|n| n.surface()) else {
                return;
            };
            let w = o.downgrade();
            let id = s.connect_scale_notify(move |s| {
                with(w.upgrade(), |v| v.imp().set_device_scale(s.scale()))
            });
            self.set_device_scale(s.scale());
            self.i.surface_handler.replace(Some((s, id)));
        }
        fn unrealize(&self) {
            with(self.i.surface_handler.take(), |(s, id)| s.disconnect(id));
            self.parent_unrealize();
        }
        fn map(&self) {
            self.parent_map();
            self.schedule_update();
        }
        fn unmap(&self) {
            self.cancel_requests();
            self.parent_unmap();
        }
        fn measure(&self, _: gtk::Orientation, _: i32) -> (i32, i32, i32, i32) {
            (0, 0, -1, -1)
        }
        fn size_allocate(&self, w: i32, h: i32, _: i32) {
            self.relayout(f64::from(w), f64::from(h), false);
            let mut c = self.obj().first_child();
            while let Some(w) = c {
                if let Some(p) = w.downcast_ref::<gtk::Popover>()
                    && p.is_visible()
                {
                    p.present();
                }
                c = w.next_sibling();
            }
        }
        fn snapshot(&self, s: &gtk::Snapshot) {
            let (t0, sz, sc, pend) = (
                Instant::now(),
                self.view_size(),
                self.scroll(),
                self.i.rerender_timer.borrow().is_some(),
            );
            let mut m = self.i.model.borrow_mut();
            m.draw(s, sz, sc, pend);
            m.max_snapshot = m.max_snapshot.max(t0.elapsed());
        }
    }
    impl ScrollableImpl for PdfView {}

    impl PdfView {
        methods! {
            fn set_hadjustment(&self, a: Option<gtk::Adjustment>) = self.set_adj(&self.hadjustment, a, false);
            fn set_vadjustment(&self, a: Option<gtk::Adjustment>) = self.set_adj(&self.vadjustment, a, true);
            pub(super) fn hadj(&self) -> Option<gtk::Adjustment> = self.hadjustment.borrow().clone();
            pub(super) fn vadj(&self) -> Option<gtk::Adjustment> = self.vadjustment.borrow().clone();
            pub(super) fn scroll(&self) -> (f64, f64) = (self.hadj().map_or(0.0, |a| a.value()), self.vadj().map_or(0.0, |a| a.value()));
            pub(super) fn view_size(&self) -> (f64, f64) = { let o = self.obj(); (f64::from(o.width()), f64::from(o.height())) };
            pub(super) fn schedule_update(&self) = {
                let w = self.obj().downgrade();
                self.i.update_idle.schedule(glib::Priority::DEFAULT_IDLE, move || with(w.upgrade(), |v| v.imp().update_wants(0..0)));
            };
            pub(super) fn emit_changed(&self) = {
                let cbs: Vec<_> = self.i.changed.borrow().iter().map(|(_, cb)| cb.clone()).collect();
                let o = self.obj();
                for cb in cbs { cb(&o); }
            };
            fn set_device_scale(&self, scale: f64) = {
                let mut m = self.i.model.borrow_mut();
                if scale <= 0.0 || scale == m.device_scale { return; }
                m.device_scale = scale;
                if m.target_q != 0 { m.target_q = scale_q(m.zoom, scale); }
                drop(m);
                self.schedule_update();
                self.obj().queue_draw();
            };
            pub(super) fn cancel_requests(&self) = {
                let had = { let mut m = self.i.model.borrow_mut(); m.extra = 0..0; !std::mem::take(&mut m.outstanding).is_empty() };
                let req = had.then(|| self.i.request.borrow().clone()).flatten();
                with(req, |r| r(Vec::new()));
            };
            pub(super) fn configure_adjustments(&self, x: f64, y: f64) = {
                let (w, h) = self.view_size();
                let (cw, ch) = { let m = self.i.model.borrow(); m.doc.as_ref().map_or((0.0, 0.0), |d| d.layout.content_size(m.zoom)) };
                with(self.hadj(), |a| a.configure(x, 0.0, if cw < w + 0.5 { w } else { cw }, SCROLL_STEP, w * 0.9, w));
                with(self.vadj(), |a| a.configure(y, 0.0, ch.max(h), SCROLL_STEP, h * 0.9, h));
            };
            fn set_adj(&self, slot: &RefCell<Option<gtk::Adjustment>>, adj: Option<gtk::Adjustment>, vert: bool) = {
                let old = slot.borrow().clone();
                if let Some(old) = old {
                    let rem = { let mut hs = self.i.adj_handlers.borrow_mut(); hs.iter().position(|(a, _)| a == &old).map(|idx| hs.remove(idx)) };
                    with(rem, |(a, id)| a.disconnect(id));
                }
                if let Some(adj) = &adj {
                    let w = self.obj().downgrade();
                    let id = adj.connect_value_changed(move |a| with(w.upgrade(), |v| {
                        if vert { v.imp().i.model.borrow_mut().record_scroll(a.value()); }
                        v.queue_draw();
                        v.imp().schedule_update();
                        v.imp().emit_changed();
                    }));
                    self.i.adj_handlers.borrow_mut().push((adj.clone(), id));
                }
                slot.replace(adj);
                let (x, y) = self.scroll();
                self.configure_adjustments(x, y);
            };
            pub(super) fn relayout(&self, w: f64, h: f64, immediate: bool) = {
                let ((x, y), mut refit, mut first) = (self.scroll(), false, false);
                let (tx, ty, stale, revealed) = {
                    let mut m = self.i.model.borrow_mut();
                    let m = &mut *m;
                    let mut target = (x, y);
                    if m.held.is_some_and(|(_, u)| Instant::now() >= u) { m.held = None; }
                    let held = m.held.map(|(a, _)| a);
                    let resized = match m.fit { Fit::Width => w != m.fitted.0, Fit::Page => (w, h) != m.fitted, Fit::None => false };
                    if resized && let Some(doc) = &m.doc {
                        let l = doc.layout.clone();
                        let a = held.unwrap_or_else(|| l.anchor_at(y, x, m.zoom));
                        if let Some(z) = m.fit_zoom(&l, (w, h)) {
                            refit = z != m.zoom;
                            (m.zoom, m.fitted) = (z, (w, h));
                            target = (m.trim_x(&l, w).unwrap_or(a.x), l.y_for_anchor(a, z));
                        }
                    } else if let (Some(doc), Some(a)) = (&m.doc, held) { target = (a.x, doc.layout.y_for_anchor(a, m.zoom)); }
                    let mut rev_out = None;
                    if w > 0.0 && h > 0.0 && let Some((g, p, r, rev)) = m.pending_reveal && let Some(doc) = &m.doc {
                        m.pending_reveal = None;
                        if g == doc.generation && p < doc.layout.page_count() {
                            with(reveal_scroll(&doc.layout, m.zoom, p, r, (w, h), target, rev), |s| target = s);
                            with(m.ov.flash.as_mut(), |f| f.started = Instant::now());
                            rev_out = Some((g, p, r, m.zoom));
                        }
                    }
                    if m.doc.is_some() && m.target_q == 0 && w > 0.0 { m.target_q = scale_q(m.zoom, m.device_scale); first = true; }
                    (target.0, target.1, m.target_q != 0 && m.target_q != scale_q(m.zoom, m.device_scale), rev_out)
                };
                self.configure_adjustments(tx, ty);
                if let Some((generation, page, rect, zoom)) = revealed {
                    let scroll = self.scroll();
                    self.i.model.borrow_mut().ov.synced = Some(Synced { page, rect, generation, zoom, scroll });
                    self.animate_flash();
                    self.obj().queue_draw();
                }
                if !first && (refit || (stale && self.i.rerender_timer.borrow().is_none())) { self.schedule_rerender(immediate); }
                if refit { self.obj().queue_draw(); }
                if w > 0.0 && h > 0.0 && !(immediate && !first && (refit || stale)) { self.schedule_update(); }
                if refit || revealed.is_some() { self.emit_changed(); }
            };
            pub(super) fn update_wants(&self, extra: Range<u32>) = {
                let view = self.view_size();
                if view.0 <= 0.0 || view.1 <= 0.0 || !self.obj().is_mapped() { return; }
                let sc = self.scroll();
                let wants = {
                    let mut m = self.i.model.borrow_mut();
                    m.extra = extra.clone();
                    let ws: Vec<_> = m.working_set(view, sc, extra).into_iter().filter(|k| !m.cache.contains(k)).map(|key| RenderReq { key }).collect();
                    if ws == m.outstanding { return; }
                    m.outstanding = ws.clone();
                    ws
                };
                let req = self.i.request.borrow().clone();
                with(req, |r| r(wants));
            };
            /// Zero-delay idle re-render for discrete zoom; `RERENDER_DELAY` for continuous wheel/pinch.
            pub(super) fn schedule_rerender(&self, immediate: bool) = {
                with(self.i.rerender_timer.take(), glib::SourceId::remove);
                let w = self.obj().downgrade();
                let run = move || with(w.upgrade(), |v| {
                    let imp = v.imp();
                    imp.i.rerender_timer.take();
                    { let mut m = imp.i.model.borrow_mut(); if m.target_q != 0 { m.target_q = scale_q(m.zoom, m.device_scale); } }
                    imp.update_wants(0..0);
                    v.queue_draw();
                });
                let id = if immediate { self.i.update_idle.cancel(); glib::idle_add_local_once(run) }
                else { glib::timeout_add_local_once(RERENDER_DELAY, run) };
                self.i.rerender_timer.replace(Some(id));
            };
            pub(super) fn animate_flash(&self) = {
                if self.i.flash_tick.borrow().is_some() { return; }
                let id = self.obj().add_tick_callback(|v, _| {
                    v.queue_draw();
                    let imp = v.imp();
                    let mut m = imp.i.model.borrow_mut();
                    if m.ov.flash.as_ref().is_none_or(|f| f.started.elapsed() >= FLASH_DURATION) {
                        m.ov.flash = None;
                        drop(m);
                        imp.i.flash_tick.take();
                        glib::ControlFlow::Break
                    } else { glib::ControlFlow::Continue }
                });
                self.i.flash_tick.replace(Some(id));
            };
        }
    }
}

glib::wrapper! {
    pub struct PdfView(ObjectSubclass<imp::PdfView>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Scrollable;
}
impl Default for PdfView {
    fn default() -> Self {
        Self::new(DEFAULT_CACHE_BYTES)
    }
}

macro_rules! view_api {
    (get: $($n:ident $(($a:ident : $at:ty))? -> $ty:ty : |$m:ident| $b:expr;)*) => {
        $(pub fn $n(&self $(, $a: $at)?) -> $ty { let $m = self.imp().i.model.borrow(); $b })*
    };
}

impl PdfView {
    view_api! {
        get:
            generation -> Option<u64> : |m| m.doc.as_ref().map(|d| d.generation);
            page_count -> u32 : |m| m.doc.as_ref().map_or(0, |d| d.layout.page_count());
            layout -> Option<PageLayout> : |m| m.doc.as_ref().map(|d| d.layout.clone());
            zoom -> f64 : |m| m.zoom;
            fit -> Fit : |m| m.fit;
            spread -> SpreadMode : |m| m.spread;
            is_dark -> bool : |m| m.dark;
            render_scale_q -> u16 : |m| m.target_q;
            device_scale -> f64 : |m| m.device_scale;
            outstanding_requests -> usize : |m| m.outstanding.len();
            outstanding_keys -> Vec<PageKey> : |m| m.outstanding.iter().map(|r| r.key).collect();
            bitmaps_received -> usize : |m| m.received;
            page_size_updates -> usize : |m| m.resized;
            cache_used -> usize : |m| m.cache.used();
            cache_cap -> usize : |m| m.cache.cap();
            is_trim_margins -> bool : |m| m.trim_margins;
            max_snapshot_time -> Duration : |m| m.max_snapshot;
            highlight -> Option<(u32, Vec<PageRect>)> : |m| m.ov.flash.as_ref().map(|f| (f.page, f.boxes.clone()));
            current_match -> Option<(u32, usize)> : |m| m.ov.current_match;
            has_selection -> bool : |m| m.ov.selection.as_ref().is_some_and(|(_, r)| !r.is_empty());
            pages_with_matches -> Vec<u32> : |m| { let mut p: Vec<_> = m.ov.search.keys().copied().collect(); p.sort_unstable(); p };
            cached_keys(p: u32) -> Vec<PageKey> : |m| m.cache.keys_of_page(p).to_vec();
            page_size(p: u32) -> Option<(f64, f64)> : |m| m.doc.as_ref()?.layout.page_size(p);
            search_matches(p: u32) -> Vec<SearchMatch> : |m| m.ov.search.get(&p).cloned().unwrap_or_default();
    }
    methods! {
        pub fn new(cache_bytes: usize) -> Self = { let v: Self = glib::Object::new(); v.imp().i.model.borrow_mut().cache = TextureCache::new(cache_bytes); v };
        pub fn set_request_handler(&self, f: impl Fn(Vec<RenderReq>) + 'static) = { self.imp().i.request.replace(Some(Rc::new(f))); };
        pub fn set_inverse_handler(&self, f: impl Fn(u32, f64, f64) + 'static) = { self.imp().i.inverse.replace(Some(Rc::new(f))); };
        pub fn connect_changed(&self, f: impl Fn(&PdfView) + 'static) -> ChangedId = {
            let i = &self.imp().i;
            let id = ChangedId(i.changed_ids.get() + 1);
            i.changed_ids.set(id.0);
            i.changed.borrow_mut().push((id, Rc::new(f)));
            id
        };
        pub fn disconnect_changed(&self, id: ChangedId) = { self.imp().i.changed.borrow_mut().retain(|(i, _)| *i != id); };
        pub fn changed_callbacks(&self) -> usize = self.imp().i.changed.borrow().len();
        pub fn scroll_position(&self) -> (f64, f64) = self.imp().scroll();
        pub fn is_fit_width(&self) -> bool = self.fit() == Fit::Width;
        pub fn prefetch(&self, pages: Range<u32>) = self.imp().update_wants(pages);
        pub fn reset_snapshot_time(&self) = { self.imp().i.model.borrow_mut().max_snapshot = Duration::ZERO; };
        pub fn set_document(&self, g: u64, sizes: Vec<(f64, f64)>) = self.lay_out(g, sizes, true);
        pub fn set_zoom(&self, z: f64, a: Option<(f64, f64)>) = self.set_zoom_inner(z, a, false);
        pub(super) fn set_zoom_immediate(&self, z: f64) = self.set_zoom_inner(z, None, true);
        pub fn zoom_by(&self, f: f64, a: Option<(f64, f64)>) = self.set_zoom_inner(self.zoom() * f, a, false);
        pub fn zoom_in(&self) = self.set_zoom_inner(self.zoom() * ZOOM_STEP, None, true);
        pub fn zoom_out(&self) = self.set_zoom_inner(self.zoom() / ZOOM_STEP, None, true);
        pub fn reset_zoom(&self) = self.set_zoom_inner(1.0, None, true);
        pub fn set_fit_width(&self) = self.set_fit(Fit::Width);
        pub fn set_fit_page(&self) = { let p = self.current_page(); self.set_fit(Fit::Page); if self.page_count() > 0 { self.goto_page(p); } };
        pub fn visible_pages(&self) -> Range<u32> = { let i = self.imp(); i.i.model.borrow().visible(i.scroll().1, i.view_size().1) };
        pub fn is_page_rendered(&self, p: u32) -> bool = { let i = self.imp(); let ((w, h), (sx, sy)) = (i.view_size(), i.scroll()); i.i.model.borrow().page_complete(p, w, Rect::new(sx, sy, w, h)) };
        pub fn set_highlights(&self, h: HighlightMap) = { self.imp().i.model.borrow_mut().ov.highlights = h; self.queue_draw(); };
        pub fn set_current_match(&self, c: Option<(u32, usize)>) = { self.imp().i.model.borrow_mut().ov.current_match = c; self.queue_draw(); };
        pub fn clear_search_matches(&self) = { { let mut m = self.imp().i.model.borrow_mut(); m.ov.search.clear(); m.ov.current_match = None; } self.queue_draw(); };
        pub fn clear_highlights(&self) = { let mut m = self.imp().i.model.borrow_mut(); if !m.ov.highlights.is_empty() { m.ov.highlights.clear(); drop(m); self.queue_draw(); } };
        pub fn set_selection_rects(&self, p: u32, r: Vec<PageRect>) = { self.imp().i.model.borrow_mut().ov.selection = (!r.is_empty()).then_some((p, r)); self.queue_draw(); };
        pub fn clear_selection(&self) = { let had = self.imp().i.model.borrow_mut().ov.selection.take().is_some(); if had { self.queue_draw(); } };
        pub fn hold_anchor(&self, a: Anchor, d: Duration) = { self.set_anchor(a); self.imp().i.model.borrow_mut().held = Some((a, Instant::now() + d)); };
        pub fn set_cache_cap(&self, bytes: usize) = { let i = self.imp(); i.i.model.borrow_mut().cache.set_cap(bytes.max(1)); i.schedule_update(); self.queue_draw(); };
        pub fn current_page(&self) -> u32 = {
            let imp = self.imp();
            let ((sx, sy), (_, h), m) = (imp.scroll(), imp.view_size(), imp.i.model.borrow());
            m.doc.as_ref().map_or(0, |d| d.layout.anchor_at(sy + h * geometry::probe_fraction(sy, h, d.layout.content_size(m.zoom).1), sx, m.zoom).page)
        };
        pub fn goto_page(&self, page: u32) = {
            let imp = self.imp();
            let y = { let mut m = imp.i.model.borrow_mut(); (m.held, m.pending_reveal) = (None, None); let Some(d) = &m.doc else { return }; page_rect(&d.layout, page, m.zoom, imp.view_size().0).y - PAGE_GAP };
            with(imp.vadj(), |v| v.set_value(y.max(0.0)));
        };
        pub fn set_scroll_position(&self, x: f64, y: f64) = {
            let imp = self.imp();
            { let mut m = imp.i.model.borrow_mut(); (m.held, m.pending_reveal) = (None, None); }
            with(imp.hadj(), |h| h.set_value(x));
            with(imp.vadj(), |v| v.set_value(y));
        };
        pub fn inverse_search_at(&self, x: f64, y: f64) -> bool = {
            let Some((p, xb, yb)) = self.page_point(x, y) else { return false };
            let inv = self.imp().i.inverse.borrow().clone();
            with(inv, |f| f(p, xb, yb));
            true
        };
        pub fn shown_highlight(&self) -> Option<(u32, PageRect)> = {
            let imp = self.imp();
            let ((sx, sy), m) = (imp.scroll(), imp.i.model.borrow());
            let s = m.ov.synced?;
            (m.doc.as_ref().is_some_and(|d| d.generation == s.generation) && (s.zoom - m.zoom).abs() < 1e-9 && (s.scroll.0 - sx).abs() < 0.5 && (s.scroll.1 - sy).abs() < 0.5).then_some((s.page, s.rect))
        };
        pub fn drawn_keys(&self, p: u32) -> Vec<PageKey> = {
            let imp = self.imp();
            let ((w, h), (sx, sy), m) = (imp.view_size(), imp.scroll(), imp.i.model.borrow());
            let mut out = Vec::new();
            with(m.doc.as_ref(), |d| { m.layers_into(p, d.generation, w, Rect::new(sx, sy, w, h), &mut out); });
            out
        };
        pub fn set_search_matches(&self, p: u32, ms: Vec<SearchMatch>) = {
            { let mut m = self.imp().i.model.borrow_mut(); if ms.is_empty() { m.ov.search.remove(&p); } else { m.ov.search.insert(p, ms); } }
            if self.visible_pages().contains(&p) { self.queue_draw(); }
        };
        pub fn set_hovered_ref(&self, h: Option<(u32, Vec<PageRect>)>) = {
            let h = h.filter(|(_, r)| !r.is_empty());
            let mut m = self.imp().i.model.borrow_mut();
            if m.ov.hovered_ref != h { m.ov.hovered_ref = h; drop(m); self.queue_draw(); }
        };
        pub fn reveal(&self, p: u32, r: PageRect) -> bool = {
            let imp = self.imp();
            let t = {
                let m = imp.i.model.borrow();
                m.doc.as_ref().filter(|d| p < d.layout.page_count())
                    .and_then(|d| reveal_scroll(&d.layout, m.zoom, p, r, imp.view_size(), imp.scroll(), Reveal::IfHidden))
            };
            t.is_some_and(|(x, y)| { self.set_scroll_position(x, y); true })
        };
        pub fn scroll_to_point(&self, p: u32, y_bp: f64, margin: f64) = {
            let imp = self.imp();
            let y = { let m = imp.i.model.borrow(); let Some(d) = m.doc.as_ref().filter(|d| p < d.layout.page_count()) else { return }; d.layout.to_view(p, 0.0, y_bp, m.zoom, imp.view_size().0).1 - margin };
            self.set_scroll_position(self.scroll_position().0, y.max(0.0));
        };
        pub fn anchor(&self) -> Option<Anchor> = { let imp = self.imp(); let ((sx, sy), m) = (imp.scroll(), imp.i.model.borrow()); Some(m.doc.as_ref()?.layout.anchor_at(sy, sx, m.zoom)) };
        pub fn set_anchor(&self, a: Anchor) = { let y = { let m = self.imp().i.model.borrow(); let Some(d) = &m.doc else { return }; d.layout.y_for_anchor(a, m.zoom) }; self.set_scroll_position(a.x, y); };
        pub fn page_point(&self, x: f64, y: f64) -> Option<(u32, f64, f64)> = { let imp = self.imp(); let ((sx, sy), m) = (imp.scroll(), imp.i.model.borrow()); m.doc.as_ref()?.layout.to_page(x + sx, y + sy, m.zoom, imp.view_size().0) };
        pub fn widget_point(&self, p: u32, xb: f64, yb: f64) -> Option<(f64, f64)> = { let imp = self.imp(); let ((sx, sy), m) = (imp.scroll(), imp.i.model.borrow()); let (x, y) = m.doc.as_ref()?.layout.to_view(p, xb, yb, m.zoom, imp.view_size().0); Some((x - sx, y - sy)) };
        pub fn page_texture(&self, p: u32) -> Option<(gdk::Texture, bool)> = {
            let mut m = self.imp().i.model.borrow_mut();
            let (g, cur, tq) = (m.doc.as_ref()?.generation, m.dark, m.target_q);
            [cur, !cur].into_iter().find_map(|dark| m.cache.get(&PageKey { generation: g, page: p, scale_q: tq, tile: None, dark }).map(|t| (t, dark)))
        };
        pub fn open_document(&self, g: u64, sizes: Vec<(f64, f64)>) = {
            {
                let mut m = self.imp().i.model.borrow_mut();
                (m.doc, m.pending_reveal, m.content_crop, m.has_stale, m.scroll_dir, m.scroll_run) = (None, None, None, false, 0, 0.0);
                (m.ov.selection, m.ov.hovered_ref) = (None, None);
                m.ov.highlights.clear();
                m.cache.retain(|_| false);
            }
            self.lay_out(g, sizes, true);
        };
        pub fn set_page_sizes(&self, g: u64, sizes: Vec<(f64, f64)>) = {
            let changed = self.imp().i.model.borrow().doc.as_ref().is_some_and(|d| d.generation == g && d.layout.sizes() != sizes);
            if changed { self.imp().i.model.borrow_mut().resized += 1; self.lay_out(g, sizes, false); }
        };
        pub fn set_dark(&self, dark: bool) = {
            let imp = self.imp();
            let ch = { let mut m = imp.i.model.borrow_mut(); let c = std::mem::replace(&mut m.dark, dark) != dark; if c && !m.cache.is_empty() { m.has_stale = true; } c };
            if ch { toggle_class(self, "dark-pages", dark); imp.schedule_update(); self.queue_draw(); imp.emit_changed(); }
        };
        pub fn trim_cache(&self) = {
            let imp = self.imp();
            let (h, sy) = (imp.view_size().1, imp.scroll().1);
            {
                let mut m = imp.i.model.borrow_mut();
                let (vis, g, t, d) = (m.visible(sy, h), m.doc.as_ref().map(|d| d.generation), m.target_q, m.dark);
                m.cache.retain(|k| Some(k.generation) == g && k.scale_q == t && k.dark == d && vis.contains(&k.page));
                m.has_stale = false;
            }
            imp.cancel_requests();
        };
        pub fn set_trim_margins(&self, on: bool) = {
            let imp = self.imp();
            let ch = { let mut m = imp.i.model.borrow_mut(); let c = std::mem::replace(&mut m.trim_margins, on) != on; if c && m.fit == Fit::Width { m.fitted = (0.0, 0.0); } c };
            if ch { let (w, h) = imp.view_size(); imp.relayout(w, h, true); imp.emit_changed(); }
        };
        pub fn set_content_crop(&self, crop: Option<(f64, f64, f64, f64)>) = {
            let imp = self.imp();
            let refit = {
                let mut m = imp.i.model.borrow_mut();
                if m.content_crop == crop { return; }
                m.content_crop = crop;
                let r = m.trim_margins && m.fit == Fit::Width;
                if r { m.fitted = (0.0, 0.0); }
                r
            };
            if refit { let (w, h) = imp.view_size(); imp.relayout(w, h, true); }
        };
        fn scroll_by(&self, dx: f64, dy: f64) = { let (x, y) = self.scroll_position(); self.set_scroll_position(x + dx, y + dy); };
        fn set_fit(&self, fit: Fit) = {
            let imp = self.imp();
            { let mut m = imp.i.model.borrow_mut(); (m.fit, m.fitted) = (fit, (0.0, 0.0)); }
            let (w, h) = imp.view_size();
            imp.relayout(w, h, true);
            imp.emit_changed();
        };
        fn lay_out(&self, generation: u64, sizes: Vec<(f64, f64)>, new_gen: bool) = {
            let imp = self.imp();
            let (size, (sx, sy)) = (imp.view_size(), imp.scroll());
            let layout = PageLayout::with_spread(sizes, PAGE_GAP, imp.i.model.borrow().spread);
            let (x, y) = {
                let mut m = imp.i.model.borrow_mut();
                let anchor = m.doc.as_ref().map(|d| d.layout.anchor_at(sy, sx, m.zoom));
                if anchor.is_none() { (m.fit, m.target_q) = (Fit::Width, 0); }
                m.apply_fit(&layout, size);
                if size.0 > 0.0 { m.target_q = scale_q(m.zoom, m.device_scale); }
                let tx = m.trim_x(&layout, size.0);
                let pos = anchor.map_or((tx.unwrap_or(0.0), 0.0), |a| (tx.unwrap_or(a.x), layout.y_for_anchor(a, m.zoom)));
                m.doc = Some(Doc { generation, layout });
                if new_gen {
                    m.outstanding.clear();
                    m.ov.flash = None;
                    if !m.cache.is_empty() { m.has_stale = true; }
                }
                pos
            };
            imp.configure_adjustments(x, y);
            imp.schedule_update();
            self.queue_draw();
            imp.emit_changed();
        };
        pub fn add_rendered(&self, Rendered { key, width, height, stride, data }: Rendered) = {
            let imp = self.imp();
            if !self.is_mapped() { imp.i.model.borrow_mut().outstanding.retain(|r| r.key != key); return; }
            if imp.i.model.borrow().doc.as_ref().map(|d| d.generation) != Some(key.generation) { return; }
            let Some((tex, sz)) = super::bgra_texture(width, height, stride, data) else { return };
            let (view, sc) = (imp.view_size(), imp.scroll());
            let draw = {
                let mut m = imp.i.model.borrow_mut();
                let Some(g) = m.doc.as_ref().map(|d| d.generation).filter(|&g| g == key.generation) else { return };
                m.outstanding.retain(|r| r.key != key);
                m.received += 1;
                let ok = if m.cache.fits_without_eviction(&key, sz) { m.cache.insert_keeping(key, tex, sz, &[]) }
                else { let needed = m.working_set(view, sc, m.extra.clone()); m.cache.insert_keeping(key, tex, sz, &needed) };
                if ok && key.dark != m.dark { m.has_stale = true; }
                let (vp, vis) = (Rect::new(sc.0, sc.1, view.0, view.1), m.visible(sc.1, view.1));
                if m.has_stale && !m.cache.is_empty() && vis.clone().all(|p| m.page_complete(p, view.0, vp)) {
                    let dark = m.dark;
                    m.cache.retain(|k| k.generation == g && k.dark == dark);
                    m.has_stale = false;
                }
                vis.contains(&key.page) && key.tile.is_none_or(|t| m.doc.as_ref().is_some_and(|d| {
                    let sb = d.layout.page_size(key.page).unwrap_or((1.0, 1.0));
                    geometry::tile_view_rect(sb, key.scale_q, t, page_rect(&d.layout, key.page, m.zoom, view.0)).intersects(&vp)
                }))
            };
            if draw { self.queue_draw(); }
        };
        pub fn set_spread(&self, spread: SpreadMode) = {
            let imp = self.imp();
            let (size, (sx, sy)) = (imp.view_size(), imp.scroll());
            let (tx, ty, rr) = {
                let mut m = imp.i.model.borrow_mut();
                if m.spread == spread { return; }
                (m.spread, m.held) = (spread, None);
                let (mut target, mut zc, z) = ((sx, sy), false, m.zoom);
                if let Some((a, l)) = m.doc.as_mut().map(|d| { let a = d.layout.anchor_at(sy, sx, z); d.layout.set_spread(spread); (a, d.layout.clone()) }) {
                    zc = m.apply_fit(&l, size);
                    let tx = m.trim_x(&l, size.0).unwrap_or(if m.fit != Fit::None { 0.0 } else { a.x });
                    target = (tx, l.y_for_anchor(a, m.zoom));
                }
                (target.0, target.1, zc || (m.target_q != 0 && m.target_q != scale_q(m.zoom, m.device_scale)))
            };
            imp.configure_adjustments(tx, ty);
            if rr { imp.schedule_rerender(true); } else { imp.schedule_update(); }
            self.queue_draw();
            imp.emit_changed();
        };
        fn set_zoom_inner(&self, zoom: f64, anchor: Option<(f64, f64)>, immediate: bool) = {
            let imp = self.imp();
            let ((w, h), sc, zoom) = (imp.view_size(), imp.scroll(), geometry::clamp_zoom(zoom));
            let ptr = anchor.unwrap_or((w / 2.0, h / 2.0));
            let target = {
                let mut m = imp.i.model.borrow_mut();
                (m.fit, m.held) = (Fit::None, None);
                ((zoom - m.zoom).abs() >= 1e-9).then(|| {
                    let t = m.doc.as_ref().map_or(sc, |d| geometry::anchored_scroll(&d.layout, m.zoom, zoom, w, sc, ptr));
                    m.zoom = zoom;
                    t
                })
            };
            if let Some((x, y)) = target {
                imp.configure_adjustments(x, y);
                imp.schedule_rerender(immediate);
                if !immediate { imp.schedule_update(); }
                self.queue_draw();
            }
            imp.emit_changed();
        };
        pub fn flash_boxes(&self, page: u32, boxes: &[PageRect], rev: Reveal) = {
            let Some(&first) = boxes.first() else { return };
            let imp = self.imp();
            let ((w, h), sc) = (imp.view_size(), imp.scroll());
            let alloc = w > 0.0 && h > 0.0 && self.is_mapped();
            let target = {
                let mut m = imp.i.model.borrow_mut();
                let m = &mut *m;
                let Some(d) = &m.doc else { return };
                if page >= d.layout.page_count() { return; }
                let s = if alloc { m.pending_reveal = None; reveal_scroll(&d.layout, m.zoom, page, first, (w, h), sc, rev) }
                else { m.pending_reveal = Some((d.generation, page, first, rev)); None };
                m.ov.flash = Some(Flash { page, boxes: boxes.to_vec(), started: Instant::now() });
                s
            };
            with(target, |(x, y)| self.set_scroll_position(x, y));
            let scroll = imp.scroll();
            let mut m = imp.i.model.borrow_mut();
            m.ov.synced = m.doc.as_ref().map(|d| Synced { page, rect: first, generation: d.generation, zoom: m.zoom, scroll });
            drop(m);
            imp.animate_flash();
            self.queue_draw();
        };
        pub fn sync_points(&self) -> Vec<(u32, f64, f64)> = {
            let mut pts = Vec::new();
            with(self.shown_highlight(), |(p, (x, y, w, h))| pts.push((p, x + w / 2.0, y + h / 2.0)));
            let imp = self.imp();
            let (page, (w, h), (sx, sy), m) = (self.current_page(), imp.view_size(), imp.scroll(), imp.i.model.borrow());
            let Some(d) = &m.doc else { return pts };
            let r = page_rect(&d.layout, page, m.zoom, w);
            if r.width <= 0.0 || r.height <= 0.0 || m.zoom <= 0.0 { return pts; }
            let span = |s: f64, len: f64, sc: f64, ext: f64| {
                let (a, b) = (s.max(sc), (s + len).min(sc + ext));
                if a < b { ((a - s) / m.zoom, (b - s) / m.zoom) } else { (0.0, len / m.zoom) }
            };
            let ((x0, x1), (y0, y1)) = (span(r.x, r.width, sx, w), span(r.y, r.height, sy, h));
            for yf in [0.50, 0.35, 0.65, 0.22, 0.78, 0.12, 0.88] {
                for xf in [0.50, 0.28, 0.72] { pts.push((page, x0 + (x1 - x0) * xf, y0 + (y1 - y0) * yf)); }
            }
            pts
        };
        fn install_controllers(&self) = {
            let (motion, w1, w2, w3) = (gtk::EventControllerMotion::new(), self.downgrade(), self.downgrade(), self.downgrade());
            motion.connect_enter(move |_, x, y| with(w1.upgrade(), |v| v.imp().i.model.borrow_mut().pointer = Some((x, y))));
            motion.connect_motion(move |_, x, y| with(w2.upgrade(), |v| v.imp().i.model.borrow_mut().pointer = Some((x, y))));
            motion.connect_leave(move |_| with(w3.upgrade(), |v| v.imp().i.model.borrow_mut().pointer = None));
            self.add_controller(motion);

            let (scroll, w) = (gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL), self.downgrade());
            scroll.connect_scroll(move |c, _, dy| {
                let Some(v) = w.upgrade() else { return glib::Propagation::Proceed };
                if !c.current_event_state().contains(gdk::ModifierType::CONTROL_MASK) { return glib::Propagation::Proceed; }
                let f = if c.unit() == gdk::ScrollUnit::Wheel { WHEEL_ZOOM_STEP.powf(-dy) } else { (-dy * 0.01).clamp(-0.5, 0.5).exp() };
                let ptr = v.imp().i.model.borrow().pointer;
                v.zoom_by(f, ptr);
                glib::Propagation::Stop
            });
            self.add_controller(scroll);

            let (pinch, w1, w2) = (gtk::GestureZoom::new(), self.downgrade(), self.downgrade());
            pinch.connect_begin(move |_, _| with(w1.upgrade(), |v| { let z = v.zoom(); v.imp().i.model.borrow_mut().gesture_start_zoom = z; }));
            pinch.connect_scale_changed(move |g, s| with(w2.upgrade(), |v| { let st = v.imp().i.model.borrow().gesture_start_zoom; v.set_zoom(st * s, g.bounding_box_center()); }));
            self.add_controller(pinch);

            let (click, w) = (gtk::GestureClick::new(), self.downgrade());
            click.connect_pressed(move |g, n, x, y| with(w.upgrade(), |v| {
                v.grab_focus();
                if g.current_event_state().contains(gdk::ModifierType::CONTROL_MASK) && n == 1 && v.inverse_search_at(x, y) {
                    g.set_state(gtk::EventSequenceState::Claimed);
                }
            }));
            self.add_controller(click);

            let keys = gtk::ShortcutController::new();
            type ShortcutRow = (&'static str, fn(&PdfView));
            let rows: &[ShortcutRow] = &[
                ("<Control>plus|<Control>equal|<Control>KP_Add", PdfView::zoom_in),
                ("<Control>minus|<Control>KP_Subtract", PdfView::zoom_out),
                ("<Control>0|<Control>KP_0", PdfView::set_fit_width),
                ("<Control>1|<Control>KP_1", PdfView::reset_zoom),
                ("Down|j", |v| v.scroll_by(0.0, SCROLL_STEP)),
                ("Up|k", |v| v.scroll_by(0.0, -SCROLL_STEP)),
                ("Right|l", |v| v.scroll_by(SCROLL_STEP, 0.0)),
                ("Left|h", |v| v.scroll_by(-SCROLL_STEP, 0.0)),
                ("Page_Down|space", |v| v.scroll_pages(1.0)),
                ("Page_Up|<Shift>space", |v| v.scroll_pages(-1.0)),
                ("Home", |v| v.set_scroll_position(v.scroll_position().0, 0.0)),
                ("End", |v| v.set_scroll_position(v.scroll_position().0, f64::MAX)),
            ];
            for &(trig, run) in rows {
                add_shortcut(&keys, trig, move |w| { with(w.downcast_ref::<PdfView>(), run); glib::Propagation::Stop });
            }
            self.add_controller(keys);
        };
        fn scroll_pages(&self, pages: f64) = {
            if self.fit() != Fit::Page { return self.scroll_by(0.0, pages * f64::from(self.height()) * 0.9); }
            let cur = self.current_page();
            let t = self.imp().i.model.borrow().doc.as_ref().and_then(|d| {
                let n = d.layout.page_count();
                (n > 0).then(|| { let r = d.layout.spread_pages(cur); if pages > 0.0 { r.end.min(n - 1) } else { r.start.saturating_sub(1) } })
            });
            with(t, |p| self.goto_page(p));
        };
    }
}

methods! {
    pub fn page_point_at(v: &PdfView, x: f64, y: f64) -> Option<(u32, f64, f64)> = v.page_point(x, y);
    pub fn view_point_of(v: &PdfView, p: u32, xb: f64, yb: f64) -> Option<(f64, f64)> = v.widget_point(p, xb, yb);
    pub fn anchor_of(v: &PdfView) -> Option<Anchor> = v.anchor();
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fit_zoom_and_center_x_trimmed() {
        let l = PageLayout::new(vec![(612.0, 792.0)], PAGE_GAP);
        let (base, crop) = (
            fit_zoom_trimmed(Fit::Width, &l, (800.0, 600.0), false, None).unwrap(),
            Some((0.15, 0.1, 0.85, 0.9)),
        );
        let trimmed = fit_zoom_trimmed(Fit::Width, &l, (800.0, 600.0), true, crop).unwrap();
        assert!((trimmed - base / 0.70).abs() < 1e-6);
        assert!(
            (fit_zoom_trimmed(
                Fit::Width,
                &l,
                (800.0, 600.0),
                true,
                Some((0.45, 0.1, 0.55, 0.9))
            )
            .unwrap()
                - geometry::clamp_zoom(base / 0.35))
            .abs()
                < 1e-6
        );
        assert_eq!(
            fit_zoom_trimmed(Fit::Page, &l, (800.0, 600.0), false, None),
            fit_zoom_trimmed(Fit::Page, &l, (800.0, 600.0), true, crop)
        );
        let x = trimmed_center_x(&l, trimmed, 800.0, true, crop).unwrap();
        assert!(
            trimmed_center_x(&l, trimmed, 800.0, true, Some((0.20, 0.1, 0.90, 0.9))).unwrap() > x
                && trimmed_center_x(&l, trimmed, 800.0, false, crop).is_none()
        );
    }
}
