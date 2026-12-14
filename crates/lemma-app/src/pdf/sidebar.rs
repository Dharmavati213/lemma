//! Collapsible PDF sidebar strip: Thumbnails, Bookmarks, Math Index, and Highlights & Notes.

use super::links::JUMP_MARGIN;
use super::page_picture::PagePicture;
use super::pdf_view::PdfView;
use super::{
    ellip_lbl, flat_btn, hbox, install_pdf_css, lbl, send_cmd, set_a11y, spinner, status_page,
    surface_scale, swatch_css_class, vbox, with,
};
use crate::references::annotations::HighlightColor;
use crate::ui::IdleCoalescer;
use crate::weak_cb;
use crate::window::WindowState;
use adw::prelude::*;
use gtk::gdk;
use lemma_pdf::{ByteLru, LinkDest, MathIndex, MathItem, OutlineItem, PdfCmd, ThumbReq};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::sync::Arc;

pub const WIDTH_STEP: i32 = 32;
const STRIP_WIDTHS: [(Page, f64, f64); 4] = [
    (Page::Thumbnails, 120.0, 0.25),
    (Page::Bookmarks, 180.0, 0.34),
    (Page::Index, 200.0, 0.36),
    (Page::Notes, 200.0, 0.36),
];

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
            Self::Thumbnails => "thumbnails",
            Self::Bookmarks => "bookmarks",
            Self::Index => "index",
            Self::Notes => "notes",
        }
    }
}

#[derive(Clone, Debug)]
pub struct NoteRow {
    pub id: u64,
    pub page: u32,
    pub y_bp: f64,
    pub color: HighlightColor,
    pub text: String,
    pub note: String,
}
struct Thumb {
    generation: u64,
    width: u16,
    dark: bool,
    texture: gdk::Texture,
    bytes: usize,
}
type Shown = (u64, u16, bool);
pub type BookmarkRow = (u32, String, Option<u32>);
type StatusSpec<'a> = (&'a str, Option<&'a str>, &'a str, Option<&'a str>, bool);
type NavExtra = (
    gtk::ListView,
    gtk::SingleSelection,
    gtk::ListView,
    gtk::SingleSelection,
);

struct Row {
    picture: PagePicture,
    label: gtk::Label,
    shows: Option<Shown>,
}
impl Row {
    fn show(&mut self, t: Option<&Thumb>) {
        self.picture
            .set_page_texture(t.map(|t| &t.texture), t.is_some_and(|t| t.dark));
        self.shows = t.map(|t| (t.generation, t.width, t.dark));
    }
}
struct Node {
    title: String,
    dest: RefCell<LinkDest>,
    open: Cell<bool>,
    path: Vec<String>,
    children: Vec<Rc<Node>>,
}
enum LabelKind {
    Bm(Rc<Node>),
    Page(u32),
    Note(u32),
}

struct ThumbCache(ByteLru<u32, Thumb>);
impl Default for ThumbCache {
    fn default() -> Self {
        Self(ByteLru::new(1))
    }
}

#[derive(Default)]
struct StripData {
    cache: ThumbCache,
    bound: HashMap<u32, Row>,
    arrived: usize,
    generation: u64,
    dark: bool,
    sizes: Vec<(f64, f64)>,
    labels: Vec<String>,
    labels_gen: u64,
    active: bool,
    chosen: Option<(u32, Option<(f64, f64)>)>,
    outline_gen: u64,
    outline_req: u64,
    outline_items: Vec<OutlineItem>,
    outline_builds: usize,
    outline_seen: bool,
    expanded: HashSet<Vec<String>>,
    nested: bool,
    row_dests: Option<Vec<Option<(u32, f64)>>>,
    index_gen: u64,
    index_req: u64,
    math_index: Arc<MathIndex>,
    tracked: Vec<(glib::WeakRef<gtk::Label>, LabelKind)>,
}

impl StripData {
    methods! {
        fn label(&self, p: u32) -> String = self.labels.get(p as usize).cloned().unwrap_or_else(|| (p + 1).to_string());
        fn bm_page(&self, d: &LinkDest) -> String = match d { LinkDest::Page { page, .. } => self.label(*page), _ => String::new() };
        fn track(&mut self, l: &gtk::Label, k: LabelKind) = { self.tracked.retain(|(w, _)| w.upgrade().is_some_and(|w| &w != l)); self.tracked.push((l.downgrade(), k)); };
        fn untrack(&mut self, w: &gtk::Widget) = self.tracked.retain(|(l, _)| l.upgrade().is_some_and(|l| l.upcast_ref::<gtk::Widget>() != w));
        fn sync_sizes(&mut self, sizes: Vec<(f64, f64)>) = {
            for (&p, r) in &self.bound { if let Some(&s) = sizes.get(p as usize) { r.picture.set_page_size(s); } }
            self.sizes = sizes;
        };
    }
}

pub struct Strip {
    state: Weak<WindowState>,
    view: PdfView,
    split: adw::OverlaySplitView,
    stack: adw::ViewStack,
    total: usize,
    syncing: Cell<bool>,
    wants_idle: IdleCoalescer,
    thumbs: gtk::ListView,
    thumbs_model: gtk::StringList,
    thumbs_sel: gtk::SingleSelection,
    bookmarks: gtk::ListView,
    bookmarks_stack: gtk::Stack,
    outline_root: gio::ListStore,
    tree: gtk::TreeListModel,
    bookmarks_sel: gtk::SingleSelection,
    index_stack: gtk::Stack,
    index_search: gtk::SearchEntry,
    index_store: gio::ListStore,
    notes_stack: gtk::Stack,
    notes_store: gio::ListStore,
    d: RefCell<StripData>,
}

impl Strip {
    methods! {
        fn send(&self, cmd: PdfCmd) = send_cmd(&self.state, cmd);
        fn with_syncing(&self, f: impl FnOnce()) = { self.syncing.set(true); f(); self.syncing.set(false); };
        fn page(&self) -> Page = match self.stack.visible_child_name().as_deref() { Some("bookmarks") => Page::Bookmarks, Some("index") => Page::Index, Some("notes") => Page::Notes, _ => Page::Thumbnails };
        pub(super) fn page_label(&self, p: u32) -> String = self.d.borrow().label(p);
        pub(super) fn find_page_label(&self, q: &str) -> Option<u32> = {
            let q = q.trim();
            (!q.is_empty()).then(|| self.d.borrow().labels.iter().position(|l| l.eq_ignore_ascii_case(q)).and_then(|i| u32::try_from(i).ok())).flatten()
        };
        fn fit_width(&self) = {
            let p = self.page();
            if let Some(&(_, min, frac)) = STRIP_WIDTHS.iter().find(|(pg, _, _)| *pg == p) { set! { self.split => set_min_sidebar_width(min), set_sidebar_width_fraction(frac) }; }
        };
        pub(super) fn page_sizes_changed(&self) = {
            let sizes = self.view.layout().map_or_else(Vec::new, |l| l.sizes().to_vec());
            self.d.borrow_mut().sync_sizes(sizes);
        };
        pub(super) fn trim_cache(&self) = { let mut d = self.d.borrow_mut(); let StripData { cache, bound, .. } = &mut *d; cache.0.retain(|p| bound.contains_key(p)); };
        fn schedule_wants(&self) = {
            let Some(state) = self.state.upgrade() else { return };
            let w = Rc::downgrade(&state);
            self.wants_idle.schedule(glib::Priority::DEFAULT_IDLE, move || with(w.upgrade().and_then(|s| s.pdf.get()?.inner.strip.get().cloned()), |s| s.update_wants()));
        };
        fn set_wants(&self, wants: Vec<ThumbReq>) = if let Some(s) = self.state.upgrade() && let Some(p) = s.pdf.get() { p.inner.set_thumbnail_wants(wants); };
        pub(super) fn math_index(&self, g: u64, idx: Arc<MathIndex>) = {
            { let mut d = self.d.borrow_mut(); if g != d.generation { return; } (d.index_gen, d.math_index) = (g, idx); }
            self.rebuild_index_list();
        };
        pub(super) fn set_notes(&self, notes: Vec<NoteRow>) = {
            let rows: Vec<_> = notes.into_iter().map(|r| glib::BoxedAnyObject::new(Rc::new(r))).collect();
            let empty = rows.is_empty();
            self.with_syncing(|| self.notes_store.splice(0, self.notes_store.n_items(), &rows));
            self.notes_stack.set_visible_child_name(if empty { "empty" } else { "list" });
        };
        fn thumb_selected(&self, p: u32, force: bool) = {
            if self.syncing.get() || p >= self.view.page_count() { return; }
            self.d.borrow_mut().chosen = Some((p, None));
            if force || self.view.anchor().is_none_or(|a| a.page != p) { self.view.goto_page(p); }
            self.d.borrow_mut().chosen = Some((p, Some(self.view.scroll_position())));
            self.follow_view();
        };
        fn jump_to(&self, page: u32, y_bp: Option<f64>) = if let Some(s) = self.state.upgrade() && let Some(p) = s.pdf.get() { p.inner.jump_to(page, y_bp); } else { self.view.goto_page(page); };
        fn shown_changed(&self) = {
            let shown = self.split.shows_sidebar() && self.view.page_count() > 0;
            {
                let mut d = self.d.borrow_mut();
                if shown == d.active { return; }
                d.active = shown;
                if !shown { d.cache.0.retain(|_| false); d.cache.0.set_cap(thumbnail_budget(self.total)); for r in d.bound.values_mut() { r.show(None); } }
            }
            if shown { self.view.set_cache_cap(self.total - thumbnail_budget(self.total)); self.refresh_page(); self.follow_view(); }
            else { self.view.set_cache_cap(self.total); self.set_wants(Vec::new()); }
        };
        fn refresh_page(&self) = {
            let (ask_l, cmd, load) = {
                let mut d = self.d.borrow_mut();
                if !d.active { return; }
                let g = d.generation;
                let ask_l = std::mem::replace(&mut d.labels_gen, g) != g;
                let mut load = None;
                let cmd = match self.page() {
                    Page::Thumbnails => {
                        let StripData { cache, bound, .. } = &mut *d;
                        for (p, r) in bound.iter_mut() { if r.shows.is_none() && let Some(t) = cache.0.get(p) { r.show(Some(t)); } }
                        None
                    }
                    Page::Bookmarks if std::mem::replace(&mut d.outline_req, g) != g => {
                        if d.outline_gen != g && !d.outline_seen { load = Some(&self.bookmarks_stack); }
                        Some(PdfCmd::Outline)
                    }
                    Page::Index if g != 0 && d.index_gen != g && std::mem::replace(&mut d.index_req, g) != g => {
                        if d.index_gen == 0 { load = Some(&self.index_stack); }
                        Some(PdfCmd::MathIndex)
                    }
                    _ => None,
                };
                (ask_l, cmd, load)
            };
            if ask_l { self.send(PdfCmd::PageLabels); }
            with(load, |st| st.set_visible_child_name("loading"));
            if self.page() == Page::Thumbnails { self.schedule_wants(); } else { self.set_wants(Vec::new()); }
            with(cmd, |c| self.send(c));
            self.follow_view();
        };
        pub(super) fn document_changed(&self, g: u64, rebuilt: bool) = {
            let sizes = self.view.layout().map_or_else(Vec::new, |l| l.sizes().to_vec());
            let (active, labels) = {
                let mut d = self.d.borrow_mut();
                d.generation = g;
                if !rebuilt {
                    d.cache.0.retain(|_| false);
                    d.cache.0.set_cap(thumbnail_budget(self.total));
                    d.expanded.clear();
                    d.labels.clear();
                    (d.outline_seen, d.index_gen, d.math_index) = (false, 0, Arc::new(MathIndex::default()));
                }
                let n = sizes.len();
                d.sync_sizes(sizes);
                d.cache.0.retain(|p| (*p as usize) < n);
                self.shrink_cache(&mut d);
                (d.labels_gen, d.outline_req, d.index_req) = (0, 0, 0);
                (d.active, (0..n as u32).map(|p| d.label(p)).collect())
            };
            if !rebuilt {
                self.index_search.set_text("");
                self.with_syncing(|| self.index_store.remove_all());
                self.index_stack.set_visible_child_name("loading");
                self.set_notes(Vec::new());
            }
            self.set_labels(labels);
            if active { self.refresh_page(); }
        };
        fn set_labels(&self, labels: Vec<String>) = {
            let same = self.thumbs_model.n_items() as usize == labels.len();
            {
                let mut d = self.d.borrow_mut();
                if d.labels == labels && same { return; }
                d.labels = labels;
                if same {
                    for (&p, r) in &d.bound { let t = d.label(p); r.label.set_text(&t); set_a11y(&r.picture, &format!("Page {t}")); }
                    return;
                }
            }
            let ls = self.d.borrow().labels.clone();
            let refs: Vec<&str> = ls.iter().map(String::as_str).collect();
            self.with_syncing(|| self.thumbs_model.splice(0, self.thumbs_model.n_items(), &refs));
            self.follow_view();
        };
        pub(super) fn page_labels(&self, g: u64, labels: Vec<String>) = {
            { let d = self.d.borrow(); if g != d.generation || labels.len() != d.sizes.len() { return; } }
            self.set_labels(labels);
            let mut d = self.d.borrow_mut();
            d.tracked.retain(|(l, _)| l.upgrade().is_some());
            for (l, k) in &d.tracked {
                with(l.upgrade(), |w| {
                    let t = match k { LabelKind::Bm(n) => d.bm_page(&n.dest.borrow()), LabelKind::Page(p) => d.label(*p), LabelKind::Note(p) => format!("p. {}", d.label(*p)) };
                    w.set_text(&t);
                });
            }
        };
        fn update_wants(&self) = {
            let wants = {
                let d = self.d.borrow();
                if !d.active || self.page() != Page::Thumbnails || !self.thumbs.is_mapped() { drop(d); return self.set_wants(Vec::new()); }
                let (scale, cur) = (surface_scale(&self.thumbs), self.view.current_page());
                let mut ws: Vec<_> = d.bound.iter().filter_map(|(&page, r)| {
                    if !r.picture.is_mapped() { return None; }
                    let width = render_width(r.picture.width(), scale)?;
                    let ok = r.shows.is_some_and(|(rg, rw, rd)| rg == d.generation && rw >= width && rd == d.dark);
                    (!ok).then_some(ThumbReq { generation: d.generation, page, width, dark: d.dark })
                }).collect();
                ws.sort_by_key(|r| (r.page.abs_diff(cur), r.page));
                ws
            };
            self.set_wants(wants);
        };
        fn clamp_cache(&self, d: &mut StripData, keep: Option<(u32, usize)>) = {
            let budget = thumbnail_budget(self.total);
            let StripData { cache, bound, .. } = d;
            let mut needed = keep.map_or(0, |(_, b)| b);
            for (o, _) in bound.iter().filter(|(p, r)| keep.is_none_or(|(k, _)| **p != k) && r.picture.width() > 0 && r.picture.is_mapped()) {
                if let Some(t) = cache.0.get(o) { needed += t.bytes; }
            }
            cache.0.set_cap(budget.max(needed));
        };
        fn shrink_cache(&self, d: &mut StripData) = if d.cache.0.cap() > thumbnail_budget(self.total) { self.clamp_cache(d, None); };
        pub(super) fn thumbnail(&self, req: ThumbReq, tex: &gdk::Texture, bytes: usize) = {
            let mut d = self.d.borrow_mut();
            d.arrived += 1;
            if req.generation != d.generation || req.dark != d.dark || !d.active { return; }
            let Some(w) = d.bound.get(&req.page).map(|r| r.picture.width()) else { return };
            if render_width(w, surface_scale(&self.thumbs)) != Some(req.width) { return; }
            let thumb = Thumb { generation: req.generation, width: req.width, dark: req.dark, texture: tex.clone(), bytes };
            with(d.bound.get_mut(&req.page), |r| r.show(Some(&thumb)));
            self.clamp_cache(&mut d, Some((req.page, bytes)));
            d.cache.0.insert(req.page, thumb, bytes);
        };
        pub(super) fn outline(&self, g: u64, items: Vec<OutlineItem>) = {
            let (same_t, changed, seen) = {
                let d = self.d.borrow();
                if g != d.generation { return; }
                (d.outline_seen && same_titles(&d.outline_items, &items), d.outline_items != items, d.outline_seen)
            };
            if same_t {
                self.d.borrow_mut().outline_gen = g;
                if changed {
                    let roots: Vec<_> = (0..self.outline_root.n_items()).filter_map(|i| boxed::<Node>(self.outline_root.item(i))).collect();
                    set_dests(&roots, &items);
                    let mut d = self.d.borrow_mut();
                    (d.outline_items, d.row_dests) = (items, None);
                    d.tracked.retain(|(l, _)| l.upgrade().is_some());
                    for (l, k) in &d.tracked { if let (LabelKind::Bm(n), Some(w)) = (k, l.upgrade()) { w.set_text(&d.bm_page(&n.dest.borrow())); } }
                }
                return self.follow_view();
            }
            let exp: HashSet<_> = if seen {
                (0..self.tree.n_items()).filter_map(|i| { let r = self.tree.row(i)?; if !r.is_expanded() { return None; } row_node(&r).map(|n| n.path.clone()) }).collect()
            } else { self.d.borrow().expanded.clone() };
            let nodes = build_nodes(&items, &[]);
            let rows: Vec<_> = nodes.iter().map(|n| glib::BoxedAnyObject::new(n.clone())).collect();
            {
                let mut d = self.d.borrow_mut();
                if seen { d.expanded = exp.clone(); }
                (d.outline_gen, d.outline_items, d.outline_seen) = (g, items, true);
                d.outline_builds += 1;
                d.nested = nodes.iter().any(|n| !n.children.is_empty());
            }
            self.with_syncing(|| {
                self.outline_root.splice(0, self.outline_root.n_items(), &rows);
                let mut i = 0;
                while i < self.tree.n_items() {
                    if let Some(r) = self.tree.row(i) && let Some(n) = row_node(&r)
                        && !n.children.is_empty() && if !seen { n.open.get() } else { exp.contains(&n.path) }
                    { r.set_expanded(true); }
                    i += 1;
                }
            });
            self.bookmarks_stack.set_visible_child_name(if nodes.is_empty() { "empty" } else { "list" });
            self.follow_view();
        };
        fn rebuild_index_list(&self) = {
            let toks: Vec<String> = self.index_search.text().split_whitespace().map(str::to_lowercase).collect();
            let (rows, total, seen) = {
                let d = self.d.borrow();
                let rs: Vec<_> = d.math_index.items().iter().filter(|it| matches_index_query(it, &toks))
                    .map(|it| glib::BoxedAnyObject::new(Rc::new(it.clone()))).collect();
                (rs, d.math_index.items().len(), d.index_gen != 0)
            };
            let empty = rows.is_empty();
            self.with_syncing(|| self.index_store.splice(0, self.index_store.n_items(), &rows));
            self.index_stack.set_visible_child_name(if total == 0 { if seen { "empty" } else { "loading" } } else if empty { "no-matches" } else { "list" });
        };
        fn follow_view(&self) = {
            let page = {
                let mut d = self.d.borrow_mut();
                if !d.active || self.view.page_count() == 0 { return; }
                match d.chosen {
                    Some((c, None)) => c,
                    Some((c, Some(sc))) if sc == self.view.scroll_position() => c,
                    Some(_) => { d.chosen = None; self.view.current_page() }
                    None => self.view.current_page(),
                }
            };
            if page < self.thumbs_model.n_items() && self.thumbs_sel.selected() != page {
                self.with_syncing(|| { self.thumbs_sel.select_item(page, true); });
                if self.page() == Page::Thumbnails && self.thumbs.is_mapped() { self.thumbs.scroll_to(page, gtk::ListScrollFlags::NONE, None); }
            }
            if self.page() == Page::Bookmarks {
                let row = self.current_bookmark().unwrap_or(gtk::INVALID_LIST_POSITION);
                if self.bookmarks_sel.selected() != row {
                    self.with_syncing(|| self.bookmarks_sel.set_selected(row));
                    if row != gtk::INVALID_LIST_POSITION && self.bookmarks.is_mapped() { self.bookmarks.scroll_to(row, gtk::ListScrollFlags::NONE, None); }
                }
            }
        };
        fn current_bookmark(&self) -> Option<u32> = {
            let a = self.view.anchor()?;
            let (_, ph) = self.view.page_size(a.page)?;
            let here = (a.page, a.frac * ph + (f64::from(self.view.height()) / 3.0).max(JUMP_MARGIN + 8.0) / self.view.zoom().max(0.01));
            let mut d = self.d.borrow_mut();
            let dests = d.row_dests.get_or_insert_with(|| (0..self.tree.n_items()).map(|i| {
                let n = self.tree.row(i).and_then(|r| row_node(&r))?;
                match *n.dest.borrow() { LinkDest::Page { page, y_bp } => Some((page, y_bp.unwrap_or(0.0))), _ => None }
            }).collect());
            u32::try_from(dests.iter().rposition(|x| x.is_some_and(|(p, y)| p < here.0 || (p == here.0 && y <= here.1)))?).ok()
        };
    }
}

methods! {
    pub fn thumbnail_budget(total: usize) -> usize = total / 8;
    fn boxed<T: 'static>(o: Option<glib::Object>) -> Option<Rc<T>> = o?.downcast::<glib::BoxedAnyObject>().ok()?.try_borrow::<Rc<T>>().ok().map(|r| Rc::clone(&r));
    fn row_node(r: &gtk::TreeListRow) -> Option<Rc<Node>> = boxed::<Node>(r.item());
    fn render_width(w: i32, s: f64) -> Option<u16> = if w <= 0 { None } else { let px = (f64::from(w) * s.max(1.0)).ceil() as i32; u16::try_from(((px + WIDTH_STEP - 1) / WIDTH_STEP * WIDTH_STEP).clamp(WIDTH_STEP, 2048)).ok() };
    fn same_titles(a: &[OutlineItem], b: &[OutlineItem]) -> bool = a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.title == y.title && same_titles(&x.children, &y.children));
    fn set_dests(ns: &[Rc<Node>], items: &[OutlineItem]) = for (n, it) in ns.iter().zip(items) { n.dest.replace(it.dest.clone()); n.open.set(it.open); set_dests(&n.children, &it.children); };
    fn strip_of(s: &WindowState) -> Option<Rc<Strip>> = s.pdf.get()?.inner.strip.get().cloned();
    fn scrolled(c: &impl IsA<gtk::Widget>) -> gtk::ScrolledWindow = { let s = gtk::ScrolledWindow::new(); set! { s => set_hscrollbar_policy(gtk::PolicyType::Never), set_vexpand(true), set_child(Some(c)) }; s };
    fn set_opt_lbl(l: &gtk::Label, t: &str) = set! { l => set_visible(!t.is_empty()), set_text(t), set_tooltip_text((!t.is_empty()).then_some(t)) };
    fn build_nodes(items: &[OutlineItem], parent: &[String]) -> Vec<Rc<Node>> = items.iter().map(|it| {
        let mut path = parent.to_vec();
        path.push(it.title.clone());
        let children = build_nodes(&it.children, &path);
        Rc::new(Node { title: it.title.clone(), dest: RefCell::new(it.dest.clone()), open: Cell::new(it.open), path, children })
    }).collect();
    fn matches_index_query(it: &MathItem, toks: &[String]) -> bool = toks.is_empty() || {
        let hay = [it.title.to_lowercase(), it.number.to_lowercase(), it.name.as_deref().unwrap_or("").to_lowercase(), it.kind.display_name().to_lowercase(), it.kind.short_name().to_lowercase(), it.snippet.to_lowercase()];
        toks.iter().all(|t| hay.iter().any(|h| h.contains(t)))
    };
    fn list_stack(list: &gtk::ListView, pages: &[StatusSpec<'_>], init: &str) -> gtk::Stack = {
        let st = gtk::Stack::new();
        set! { st => set_vexpand(true), add_named(&scrolled(list), Some("list")) };
        for &(name, icon, title, desc, with_spin) in pages {
            let spin = with_spin.then(|| { let s = spinner(24); set! { s => set_halign(gtk::Align::Center), set_valign(gtk::Align::Center) }; s });
            let sp = status_page(icon, title, desc, spin.as_ref());
            sp.set_vexpand(true);
            st.add_named(&sp, Some(name));
        }
        st.set_visible_child_name(init);
        st
    };
    fn row_action_btn<T: 'static>(w: Weak<Strip>, li: &gtk::ListItem, icon: &str, tip: &str, cls: &str, f: impl Fn(&Strip, &T) + 'static) -> gtk::Button = {
        let b = flat_btn(icon, tip, tip, &["flat", cls]);
        set! { b => set_has_frame(false), set_focus_on_click(false) };
        let wi = li.downgrade();
        b.connect_clicked(move |_| if let (Some(s), Some(it)) = (w.upgrade(), wi.upgrade().and_then(|l| boxed::<T>(l.item()))) { f(&s, &it); });
        b
    };
    fn make_list(model: &impl IsA<gio::ListModel>, classes: &[&str], a11y: &str, setup: impl Fn(&gtk::ListItem) + 'static, bind: impl Fn(&gtk::ListItem) + 'static, unbind: impl Fn(&gtk::ListItem) + 'static) -> (gtk::ListView, gtk::SingleSelection) = {
        let sel = build! { gtk::SingleSelection; model: model, autoselect: false, can_unselect: true };
        let f = gtk::SignalListItemFactory::new();
        f.connect_setup(move |_, o| with(o.downcast_ref(), &setup));
        f.connect_bind(move |_, o| with(o.downcast_ref(), &bind));
        f.connect_unbind(move |_, o| with(o.downcast_ref(), &unbind));
        let lv = build! { gtk::ListView; model: &sel, factory: &f, single_click_activate: true, css_classes: classes };
        set_a11y(&lv, a11y);
        (lv, sel)
    };
    fn connect_nav(strip: &Rc<Strip>, lv: &gtk::ListView, sel: &gtk::SingleSelection, on_sel: fn(&Strip, u32), on_act: fn(&Strip, u32)) = {
        let just = Rc::new(Cell::new(None::<u32>));
        let (w, j) = (Rc::downgrade(strip), just.clone());
        sel.connect_selected_notify(move |s| if let Some(st) = w.upgrade() && !st.syncing.get() {
            let p = s.selected();
            j.set(Some(p));
            let j2 = j.clone();
            glib::idle_add_local_once(move || j2.set(None));
            on_sel(&st, p);
        });
        let w = Rc::downgrade(strip);
        lv.connect_activate(move |_, p| with(w.upgrade(), |st| { if just.take() != Some(p) { on_act(&st, p); } st.view.grab_focus(); }));
    };
    pub fn install(state: &Rc<WindowState>) = {
        if state.pdf.get().is_none() { return; }
        state.pdf_sidebar.split.connect_show_sidebar_notify(weak_cb!(state, |s, split| {
            if split.shows_sidebar() { with(ensure(&s), |st| st.shown_changed()); } else { with(strip_of(&s), |st| st.shown_changed()); }
        }));
        if state.pdf_sidebar.split.shows_sidebar() { ensure(state); }
    };
    fn build_thumbs(w: &Weak<Strip>) -> (gtk::StringList, gtk::ListView, gtk::SingleSelection) = {
        let tm = gtk::StringList::new(&[]);
        let tw = |li: &gtk::ListItem| -> Option<(PagePicture, gtk::Label)> {
            let p = li.child()?.first_child()?.downcast::<PagePicture>().ok()?;
            Some((p.clone(), p.next_sibling()?.downcast::<gtk::Label>().ok()?))
        };
        let (w1, w2, w3) = (w.clone(), w.clone(), w.clone());
        let (lv, sel) = make_list(
            &tm, &["lemma-pdf-thumbs"], "Page Thumbnails",
            move |li| {
                let (p, l, r) = (PagePicture::new(), lbl("", &["caption", "numeric", "lemma-thumb-label"]), vbox(0, &[]));
                p.set_halign(gtk::Align::Fill);
                let ws = w1.clone();
                p.connect_resized(move |p| with(ws.upgrade(), |s| { if p.width() <= 0 && let Ok(mut d) = s.d.try_borrow_mut() { s.shrink_cache(&mut d); } s.schedule_wants(); }));
                let ws2 = w1.clone();
                p.connect_unmap(move |_| with(ws2.upgrade(), |s| if let Ok(mut d) = s.d.try_borrow_mut() { s.shrink_cache(&mut d); }));
                let ws3 = w1.clone();
                p.connect_map(move |_| with(ws3.upgrade(), |s| s.schedule_wants()));
                l.set_halign(gtk::Align::Center);
                pack!(r, p, l);
                li.set_child(Some(&r));
            },
            move |li| if let (Some(s), Some((p, l))) = (w2.upgrade(), tw(li)) {
                let pg = li.position();
                {
                    let mut d = s.d.borrow_mut();
                    if let Some(&sz) = d.sizes.get(pg as usize) { p.set_page_size(sz); }
                    p.set_dark(d.dark);
                    let txt = d.label(pg);
                    l.set_text(&txt);
                    let mut row = Row { picture: p.clone(), label: l, shows: None };
                    row.show(d.cache.0.get(&pg));
                    set_a11y(&p, &format!("Page {txt}"));
                    d.bound.retain(|_, r| r.picture != p);
                    d.bound.insert(pg, row);
                }
                s.schedule_wants();
            },
            move |li| if let (Some(s), Some((p, _))) = (w3.upgrade(), tw(li)) {
                { let mut d = s.d.borrow_mut(); d.bound.retain(|_, r| r.picture != p); s.shrink_cache(&mut d); }
                p.set_texture(None);
                s.schedule_wants();
            },
        );
        (tm, lv, sel)
    };
    fn build_bookmarks(w: &Weak<Strip>) -> (gio::ListStore, gtk::TreeListModel, gtk::ListView, gtk::SingleSelection) = {
        let outline_root = gio::ListStore::new::<glib::BoxedAnyObject>();
        let tree = gtk::TreeListModel::new(outline_root.clone(), false, false, |it| {
            let n = boxed::<Node>(Some(it.clone()))?;
            if n.children.is_empty() { return None; }
            let s = gio::ListStore::new::<glib::BoxedAnyObject>();
            for c in &n.children { s.append(&glib::BoxedAnyObject::new(c.clone())); }
            Some(s.upcast())
        });
        let (w1, w2) = (w.clone(), w.clone());
        let (lv, sel) = make_list(
            &tree, &["navigation-sidebar", "lemma-pdf-bookmarks"], "Bookmarks",
            |li| {
                let (r, p) = (hbox(0, &[]), lbl("", &["dim-label", "caption", "numeric", "lemma-bookmark-page"]));
                p.set_xalign(1.0);
                pack!(r, ellip_lbl("", &[]), p);
                li.set_child(Some(&build! { gtk::TreeExpander; child: &r, indent_for_icon: true }));
            },
            move |li| {
                let Some(exp) = li.child().and_downcast::<gtk::TreeExpander>() else { return };
                let row = li.item().and_downcast::<gtk::TreeListRow>();
                set! { exp => set_list_row(row.as_ref()), set_indent_for_icon(w1.upgrade().is_none_or(|s| s.d.borrow().nested)) };
                let (Some(n), Some(b)) = (row.as_ref().and_then(row_node), exp.child()) else { return };
                let (Some(t), Some(p)) = (b.first_child().and_downcast::<gtk::Label>(), b.last_child().and_downcast::<gtk::Label>()) else { return };
                set! { t => set_text(&n.title), set_tooltip_text(Some(&n.title)) };
                let txt = match w1.upgrade() {
                    Some(s) => { let mut d = s.d.borrow_mut(); d.track(&p, LabelKind::Bm(n.clone())); d.bm_page(&n.dest.borrow()) }
                    None => match *n.dest.borrow() { LinkDest::Page { page, .. } => (page + 1).to_string(), _ => String::new() },
                };
                p.set_text(&txt);
            },
            move |li| if let Some(exp) = li.child().and_downcast::<gtk::TreeExpander>() {
                exp.set_list_row(None);
                if let (Some(s), Some(l)) = (w2.upgrade(), exp.child().and_then(|b| b.last_child())) { s.d.borrow_mut().untrack(&l); }
            },
        );
        (outline_root, tree, lv, sel)
    };
    fn build_index(w: &Weak<Strip>) -> (gio::ListStore, gtk::ListView, gtk::SingleSelection) = {
        let store = gio::ListStore::new::<glib::BoxedAnyObject>();
        let iw = |li: &gtk::ListItem| -> Option<(gtk::Label, gtk::Label, gtk::Label, gtk::Label)> {
            let top = li.child()?.first_child()?;
            let k = top.first_child()?.downcast::<gtk::Label>().ok()?;
            let t = k.next_sibling()?.downcast::<gtk::Label>().ok()?;
            let p = t.next_sibling()?.downcast::<gtk::Label>().ok()?;
            Some((k, t, p, top.next_sibling()?.downcast::<gtk::Label>().ok()?))
        };
        let (w1, w2, w3) = (w.clone(), w.clone(), w.clone());
        let (lv, sel) = make_list(
            &store, &["navigation-sidebar", "lemma-pdf-index"], "Theorems & Definitions",
            move |li| {
                let (k, p) = (lbl("", &["caption", "lemma-index-kind"]), lbl("", &["dim-label", "caption", "numeric", "lemma-index-page"]));
                k.set_valign(gtk::Align::Center);
                set! { p => set_xalign(1.0), set_valign(gtk::Align::Center) };
                let pin = row_action_btn::<MathItem>(w1.clone(), li, "view-pin-symbolic", "Pin to Pinned References", "lemma-index-pin", |s, it| {
                    if let Some(st) = s.state.upgrade() && let Some(pdf) = st.pdf.get() && let Some(pt) = pdf.inner.portal.get() {
                        pt.pin(super::portal::PinnedSpec { page: it.page, page_label: s.page_label(it.page), label: it.title.clone(), region_bp: it.bbox_bp });
                    }
                });
                let (top, sn, root) = (hbox(6, &[]), ellip_lbl("", &["dim-label", "caption", "lemma-index-snippet"]), vbox(2, &["lemma-index-row"]));
                pack!(top, k, ellip_lbl("", &["lemma-index-title"]), p, pin);
                set! { sn => set_single_line_mode(true), set_visible(false) };
                pack!(root, top, sn);
                li.set_child(Some(&root));
            },
            move |li| if let (Some((k, t, p, sn)), Some(it)) = (iw(li), boxed::<MathItem>(li.item())) {
                set! { k => set_text(it.kind.short_name()), set_tooltip_text(Some(it.kind.display_name())) };
                set! { t => set_text(&it.title), set_tooltip_text(Some(&it.title)) };
                p.set_text(&w2.upgrade().map_or_else(|| (it.page + 1).to_string(), |s| { let mut d = s.d.borrow_mut(); d.track(&p, LabelKind::Page(it.page)); d.label(it.page) }));
                set_opt_lbl(&sn, it.snippet.trim());
            },
            move |li| if let (Some(s), Some((_, _, p, _))) = (w3.upgrade(), iw(li)) { s.d.borrow_mut().untrack(p.upcast_ref()); },
        );
        (store, lv, sel)
    };
    fn build_notes(w: &Weak<Strip>) -> (gio::ListStore, gtk::ListView, gtk::SingleSelection) = {
        let store = gio::ListStore::new::<glib::BoxedAnyObject>();
        let nw = |li: &gtk::ListItem| -> Option<(gtk::Box, gtk::Label, gtk::Label, gtk::Label)> {
            let sw = li.child()?.first_child()?.downcast::<gtk::Box>().ok()?;
            let hdr = sw.next_sibling()?.first_child()?;
            let p = hdr.first_child()?.downcast::<gtk::Label>().ok()?;
            let q = hdr.next_sibling()?.downcast::<gtk::Label>().ok()?;
            Some((sw, p, q.clone(), q.next_sibling()?.downcast::<gtk::Label>().ok()?))
        };
        let (w1, w2, w3) = (w.clone(), w.clone(), w.clone());
        let (lv, sel) = make_list(
            &store, &["navigation-sidebar", "lemma-pdf-notes"], "Highlights & Notes",
            move |li| {
                let (sw, p, hdr, body, root) = (vbox(0, &["lemma-note-swatch"]), lbl("", &["dim-label", "caption", "numeric", "lemma-note-page"]), hbox(4, &[]), vbox(2, &[]), hbox(8, &["lemma-note-row"]));
                sw.set_vexpand(true);
                set! { p => set_xalign(0.0), set_hexpand(true) };
                let del = row_action_btn::<NoteRow>(w1.clone(), li, "edit-delete-symbolic", "Remove Highlight", "lemma-note-delete", |s, r| {
                    if let Some(st) = s.state.upgrade() && let Some(pdf) = st.pdf.get() { pdf.inner.remove_highlight(r.id); }
                });
                pack!(hdr, p, del);
                let wlbl = |cls: &[&str], vis| {
                    let l = ellip_lbl("", cls);
                    set! { l => set_wrap(true), set_wrap_mode(pango::WrapMode::WordChar), set_lines(2), set_visible(vis) };
                    l
                };
                body.set_hexpand(true);
                pack!(body, hdr, wlbl(&["lemma-note-quote"], true), wlbl(&["caption", "lemma-note-body"], false));
                pack!(root, sw, body);
                li.set_child(Some(&root));
            },
            move |li| if let (Some((sw, p, q, n)), Some(r)) = (nw(li), boxed::<NoteRow>(li.item())) {
                sw.set_css_classes(&["lemma-note-swatch", swatch_css_class(r.color)]);
                let pt = w2.upgrade().map_or_else(|| (r.page + 1).to_string(), |s| { let mut d = s.d.borrow_mut(); d.track(&p, LabelKind::Note(r.page)); d.label(r.page) });
                p.set_text(&format!("p. {pt}"));
                set_opt_lbl(&q, r.text.trim());
                set_opt_lbl(&n, r.note.trim());
            },
            move |li| if let (Some(s), Some((_, p, _, _))) = (w3.upgrade(), nw(li)) { s.d.borrow_mut().untrack(p.upcast_ref()); },
        );
        (store, lv, sel)
    };
    fn ensure(state: &Rc<WindowState>) -> Option<Rc<Strip>> = {
        let pdf = state.pdf.get()?;
        if let Some(s) = pdf.inner.strip.get() { return Some(s.clone()); }
        install_pdf_css();
        let (view, total) = (pdf.view().clone(), (state.config.pdf.cache_mib as usize).max(1) << 20);
        let nav_extra: RefCell<Option<NavExtra>> = RefCell::new(None);
        let strip = Rc::new_cyclic(|w: &Weak<Strip>| {
            let (tm, thumbs, thumbs_sel) = build_thumbs(w);
            let (outline_root, tree, bookmarks, bookmarks_sel) = build_bookmarks(w);
            let (index_store, ilist, isel) = build_index(w);
            let (notes_store, nlist, nsel) = build_notes(w);
            let bookmarks_stack = list_stack(&bookmarks, &[
                ("empty", Some("view-list-bullet-symbolic"), "No Bookmarks", Some("Load hyperref to include PDF bookmarks"), false),
                ("loading", None, "", None, true),
            ], "loading");
            let index_search = build! { gtk::SearchEntry; placeholder_text: "Filter theorems, defs…", hexpand: true, css_classes: ["lemma-pdf-index-search"] };
            let index_stack = list_stack(&ilist, &[
                ("empty", Some("applications-science-symbolic"), "No Indexed Items", Some("Theorems, definitions, equations and references appear here."), false),
                ("no-matches", Some("edit-find-symbolic"), "No Matches", Some("Try a different filter."), false),
                ("loading", None, "Indexing Document…", None, true),
            ], "loading");
            let index_page = vbox(0, &[]);
            pack!(index_page, index_search, index_stack);
            let notes_stack = list_stack(&nlist, &[("empty", Some("document-edit-symbolic"), "No Highlights Yet", Some("Select text in the PDF to highlight or add a note."), false)], "empty");
            nav_extra.replace(Some((ilist, isel, nlist, nsel)));
            let (stack, ts) = (adw::ViewStack::new(), scrolled(&thumbs));
            for (w, pg, title, icon) in [
                (ts.upcast_ref::<gtk::Widget>(), Page::Thumbnails, "Thumbnails", "view-grid-symbolic"),
                (bookmarks_stack.upcast_ref(), Page::Bookmarks, "Bookmarks", "user-bookmarks-symbolic"),
                (index_page.upcast_ref(), Page::Index, "Theorems & Definitions", "applications-science-symbolic"),
                (notes_stack.upcast_ref(), Page::Notes, "Highlights & Notes", "document-edit-symbolic"),
            ] { stack.add_titled_with_icon(w, Some(pg.name()), title, icon).set_use_underline(false); }
            let d = StripData { cache: ThumbCache(ByteLru::new(thumbnail_budget(total))), dark: view.is_dark(), ..Default::default() };
            Strip {
                state: Rc::downgrade(state), view: view.clone(), split: state.pdf_sidebar.split.clone(),
                stack, total, syncing: Cell::new(false), wants_idle: IdleCoalescer::new(),
                thumbs, thumbs_model: tm, thumbs_sel, bookmarks, bookmarks_stack, outline_root,
                tree, bookmarks_sel, index_stack, index_search, index_store, notes_stack, notes_store,
                d: RefCell::new(d),
            }
        });
        let sw = build! { adw::InlineViewSwitcher; stack: &strip.stack, display_mode: adw::InlineViewSwitcherDisplayMode::Icons, homogeneous: true, css_classes: ["lemma-pdf-strip-switcher"] };
        let root = vbox(0, &["lemma-pdf-strip"]);
        pack!(root, sw, strip.stack);
        state.pdf_sidebar.slot.set_child(Some(&root));
        let _ = pdf.inner.strip.set(strip.clone());

        strip.tree.connect_items_changed(weak_cb!(&strip, |s, _m, _p, _r, _a| s.d.borrow_mut().row_dests = None));
        connect_nav(&strip, &strip.thumbs, &strip.thumbs_sel, |s, p| s.thumb_selected(p, false), |s, p| s.thumb_selected(p, true));
        let bm: fn(&Strip, u32) = |s, r| {
            if s.syncing.get() { return; }
            let dest = s.tree.row(r).and_then(|r| row_node(&r)).map(|n| n.dest.borrow().clone());
            if let Some(LinkDest::Page { page, y_bp }) = dest { s.jump_to(page, y_bp); }
        };
        let idx: fn(&Strip, u32) = |s, p| if !s.syncing.get() && let Some(it) = boxed::<MathItem>(s.index_store.item(p)) { s.jump_to(it.page, Some(it.y_start_bp)); };
        let note: fn(&Strip, u32) = |s, p| if !s.syncing.get() && let Some(r) = boxed::<NoteRow>(s.notes_store.item(p)) { s.jump_to(r.page, Some(r.y_bp)); };
        connect_nav(&strip, &strip.bookmarks, &strip.bookmarks_sel, bm, bm);
        with(nav_extra.take(), |(il, is, nl, ns)| { connect_nav(&strip, &il, &is, idx, idx); connect_nav(&strip, &nl, &ns, note, note); });
        strip.index_search.connect_search_changed(weak_cb!(&strip, |s, _e| s.rebuild_index_list()));
        strip.index_search.connect_activate(weak_cb!(&strip, |s, _e| if s.index_store.n_items() > 0 { idx(&s, 0); s.view.grab_focus(); }));
        strip.index_search.connect_stop_search(weak_cb!(&strip, |s, e| if !e.text().is_empty() { e.set_text(""); } else { s.view.grab_focus(); }));
        strip.stack.connect_visible_child_name_notify(weak_cb!(&strip, |s, _st| { s.fit_width(); s.refresh_page(); }));
        strip.fit_width();
        view.connect_changed(weak_cb!(&strip, |s, v| {
            s.shown_changed();
            s.follow_view();
            let dk = v.is_dark();
            let ch = { let mut d = s.d.borrow_mut(); let c = std::mem::replace(&mut d.dark, dk) != dk; if c { for r in d.bound.values() { r.picture.set_dark(dk); } } c };
            if ch { s.schedule_wants(); }
        }));
        strip.thumbs.connect_map(weak_cb!(&strip, |s, _t| s.schedule_wants()));
        if let Some(g) = view.generation() && view.page_count() > 0 { strip.document_changed(g, false); }
        strip.shown_changed();
        Some(strip)
    };
    pub fn show_page(s: &WindowState, p: Page) = with(strip_of(s), |st| st.stack.set_visible_child_name(p.name()));
    pub fn visible_page(s: &WindowState) -> Option<Page> = strip_of(s).map(|st| st.page());
    pub fn thumbnails_arrived(s: &WindowState) -> usize = strip_of(s).map_or(0, |st| st.d.borrow().arrived);
    pub fn thumbnail_list(s: &WindowState) -> Option<(gtk::ListView, gtk::SingleSelection)> = strip_of(s).map(|st| (st.thumbs.clone(), st.thumbs_sel.clone()));
    pub fn thumbnail_labels(s: &WindowState) -> Vec<String> = strip_of(s).map_or(Vec::new(), |st| st.d.borrow().labels.clone());
    pub fn set_bookmark_expanded(s: &WindowState, r: u32, e: bool) = with(strip_of(s).and_then(|st| st.tree.row(r)), |row| row.set_expanded(e));
    pub fn select_bookmark(s: &WindowState, r: u32) = with(strip_of(s), |st| { st.bookmarks_sel.select_item(r, true); });
    pub fn bookmark_builds(s: &WindowState) -> usize = strip_of(s).map_or(0, |st| st.d.borrow().outline_builds);
    pub fn bookmarks_loaded(s: &WindowState) -> bool = strip_of(s).is_some_and(|st| { let d = st.d.borrow(); d.outline_gen == d.generation && d.generation != 0 });
    pub fn index_loaded(s: &WindowState) -> bool = strip_of(s).is_some_and(|st| { let d = st.d.borrow(); d.index_gen == d.generation && d.generation != 0 });
    pub fn thumbnail_bytes(s: &WindowState) -> Option<(usize, usize)> = match strip_of(s) {
        Some(st) => Some((st.d.borrow().cache.0.used(), thumbnail_budget(st.total))),
        None => { s.pdf.get()?; Some((0, thumbnail_budget((s.config.pdf.cache_mib as usize).max(1) << 20))) }
    };
    pub fn thumbnail_page_sizes(s: &WindowState) -> Vec<(u32, (f64, f64))> = {
        let Some(st) = strip_of(s) else { return Vec::new() };
        let mut r: Vec<_> = st.d.borrow().bound.iter().map(|(&p, r)| (p, r.picture.page_size())).collect();
        r.sort_by_key(|(p, _)| *p);
        r
    };
    pub fn bookmark_page_labels(s: &WindowState) -> Vec<(String, String)> = {
        let Some(st) = strip_of(s) else { return Vec::new() };
        let mut d = st.d.borrow_mut();
        d.tracked.retain(|(l, _)| l.upgrade().is_some());
        d.tracked.iter().filter_map(|(l, k)| match k { LabelKind::Bm(n) => Some((n.title.clone(), l.upgrade()?.text().into())), _ => None }).collect()
    };
    pub fn is_ready(s: &WindowState) -> bool = match visible_page(s) {
        Some(Page::Thumbnails) => { let r = thumbnail_rows(s); !r.is_empty() && r.iter().all(|(_, ok)| *ok) }
        Some(Page::Bookmarks) => bookmarks_loaded(s),
        Some(Page::Index) => index_loaded(s),
        Some(Page::Notes) => true,
        None => false,
    };
    pub fn thumbnail_rows(state: &WindowState) -> Vec<(u32, bool)> = {
        let Some(s) = strip_of(state) else { return Vec::new() };
        let scale = surface_scale(&s.thumbs);
        let mut d = s.d.borrow_mut();
        let (g, dark) = (d.generation, d.dark);
        let StripData { cache, bound, .. } = &mut *d;
        let mut rows: Vec<_> = bound.iter().filter(|(_, r)| r.picture.width() > 0 && r.picture.is_mapped()).map(|(&p, r)| {
            let ready = render_width(r.picture.width(), scale).is_some_and(|w| {
                let ok = |(rg, rw, rd): Shown| rg == g && rw >= w && rd == dark;
                r.shows.is_some_and(ok) && cache.0.get(&p).is_some_and(|t| ok((t.generation, t.width, t.dark)))
            }) && r.picture.texture().is_some();
            (p, ready)
        }).collect();
        rows.sort_unstable();
        rows
    };
    pub fn bookmark_rows(state: &WindowState) -> (Vec<BookmarkRow>, Option<u32>) = {
        let Some(s) = strip_of(state) else { return (Vec::new(), None) };
        let rows = (0..s.tree.n_items()).filter_map(|i| {
            let r = s.tree.row(i)?;
            let n = row_node(&r)?;
            let pg = match *n.dest.borrow() { LinkDest::Page { page, .. } => Some(page), _ => None };
            Some((r.depth(), n.title.clone(), pg))
        }).collect();
        let sel = s.bookmarks_sel.selected();
        (rows, (sel != gtk::INVALID_LIST_POSITION).then_some(sel))
    };
    pub fn describe(s: &WindowState) -> String = match visible_page(s) {
        Some(Page::Thumbnails) => {
            let (rows, (used, cap)) = (thumbnail_rows(s), thumbnail_bytes(s).unwrap_or_default());
            format!("thumbnails of pages {}–{} ({:.1} of {:.0} MiB)", rows.first().map_or(0, |r| r.0 + 1), rows.last().map_or(0, |r| r.0 + 1), used as f64 / f64::from(1 << 20), cap as f64 / f64::from(1 << 20))
        }
        Some(Page::Bookmarks) => format!("{} bookmark rows", bookmark_rows(s).0.len()),
        Some(Page::Index) => format!("{} index items", strip_of(s).map_or(0, |s| s.index_store.n_items())),
        Some(Page::Notes) => format!("{} notes", strip_of(s).map_or(0, |s| s.notes_store.n_items())),
        None => "none".into(),
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemma_pdf::MathItemKind;
    #[test]
    fn widths_budget_and_index_query() {
        assert_eq!(
            (
                render_width(0, 1.0),
                render_width(1, 1.0),
                render_width(150, 2.0),
                render_width(5000, 1.0),
                thumbnail_budget(48 << 20)
            ),
            (None, Some(32), Some(320), Some(2048), 6 << 20)
        );
        let it = MathItem {
            kind: MathItemKind::Theorem,
            number: "8.3".into(),
            name: Some("Yoneda".into()),
            title: "Theorem 8.3".into(),
            page: 12,
            y_start_bp: 120.0,
            y_end_bp: 190.0,
            bbox_bp: (72.0, 120.0, 468.0, 70.0),
            snippet: "universal element".into(),
        };
        assert!(
            matches_index_query(&it, &["thm".into(), "yoneda".into(), "universal".into()])
                && !matches_index_query(&it, &["definition".into()])
        );
    }
}
