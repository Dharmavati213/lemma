//! Multi-PDF tab bar and unified per-tab persisted viewer state.

use super::pdf_controller::Inner as PdfInner;
use super::pdf_view::Fit;
use super::portal::PinnedSpec;
use super::{
    ellip_lbl, flat_btn, hbox, hscroller, install_pdf_css, scroll_into_view_h, set_a11y,
    toggle_class, with,
};
use crate::references::history::PdfReadPlace;
use adw::prelude::*;
use lemma_pdf::Anchor;
use std::cell::RefCell;
use std::path::{Component, Path, PathBuf};
use std::rc::{Rc, Weak};

#[derive(Clone, Debug, Default)]
pub struct PdfViewState {
    pub anchor: Option<Anchor>,
    pub zoom: f64,
    pub fit: Fit,
    pub dark: Option<bool>,
    pub trim_margins: bool,
    pub back: Vec<Anchor>,
    pub forward: Vec<Anchor>,
    pub pinned: Vec<PinnedSpec>,
}
impl PdfViewState {
    pub fn from_history(p: &PdfReadPlace) -> Self {
        let fit = match p.fit.as_str() {
            "page" => Fit::Page,
            "none" => Fit::None,
            _ => Fit::Width,
        };
        Self {
            anchor: Some(Anchor {
                page: p.page,
                frac: p.frac,
                x: p.x,
            }),
            zoom: p.zoom,
            fit,
            dark: p.dark,
            trim_margins: p.trim_margins,
            ..Default::default()
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct PdfTabState {
    pub id: u64,
    pub path: PathBuf,
    pub title: String,
    pub is_build: bool,
    pub bib_key: Option<String>,
    pub view: PdfViewState,
    pub has_update: bool,
}

#[derive(Debug, Default)]
struct TabStore {
    tabs: Vec<PdfTabState>,
    active_id: Option<u64>,
    next_id: u64,
}
impl TabStore {
    methods! {
        fn show_bar(&self) -> bool = self.tabs.len() > 1 || self.tabs.first().is_some_and(|t| !t.is_build);
        fn select(&mut self, id: u64) -> Option<PdfTabState> = {
            let t = self.tabs.iter_mut().find(|t| t.id == id)?;
            self.active_id = Some(id);
            t.has_update = false;
            Some(t.clone())
        };
        fn close(&mut self, id: u64) -> Option<u64> = {
            let pos = self.tabs.iter().position(|t| t.id == id)?;
            self.tabs.remove(pos);
            if self.active_id == Some(id) {
                let prev = pos.saturating_sub(1);
                self.active_id = self.tabs.get(prev).map(|t| t.id);
                with(self.tabs.get_mut(prev), |t| t.has_update = false);
            }
            self.active_id
        };
    }
    fn ensure_build(&mut self, path: &Path) -> (u64, bool) {
        let title = file_title(path, false, "Document");
        if let Some(t) = self.tabs.iter_mut().find(|t| t.is_build) {
            (t.path, t.title) = (path.to_path_buf(), title);
            let act = self.active_id.is_none() || self.active_id == Some(t.id);
            if act {
                self.active_id = Some(t.id);
            }
            t.has_update = !act;
            return (t.id, act);
        }
        self.next_id += 1;
        let (id, act) = (self.next_id, self.active_id.is_none());
        if act {
            self.active_id = Some(id);
        }
        self.tabs.insert(
            0,
            PdfTabState {
                id,
                path: path.to_path_buf(),
                title,
                is_build: true,
                has_update: !act,
                ..Default::default()
            },
        );
        (id, act)
    }
    fn open_ref(&mut self, path: &Path, bib_key: Option<String>) -> (u64, bool) {
        let norm = norm_path(path);
        if let Some(t) = self.tabs.iter_mut().find(|t| norm_path(&t.path) == norm) {
            t.bib_key = t.bib_key.take().or(bib_key);
            t.has_update = false;
            self.active_id = Some(t.id);
            return (t.id, false);
        }
        self.next_id += 1;
        let id = self.next_id;
        let title = file_title(path, true, "Reference");
        self.tabs.push(PdfTabState {
            id,
            path: path.to_path_buf(),
            title,
            bib_key,
            ..Default::default()
        });
        self.active_id = Some(id);
        (id, true)
    }
}

pub struct PdfTabs {
    self_weak: Weak<Self>,
    host: Weak<PdfInner>,
    root: gtk::Box,
    scroller: gtk::ScrolledWindow,
    tabs_box: gtk::Box,
    store: RefCell<TabStore>,
    pills: RefCell<Vec<(u64, gtk::Box)>>,
}

impl PdfTabs {
    pub(super) fn new(host: Weak<PdfInner>) -> Rc<Self> {
        install_pdf_css();
        let (root, tabs_box) = (
            hbox(0, &["lemma-pdf-tabs"]),
            hbox(2, &["lemma-pdf-tabs-list"]),
        );
        root.set_visible(false);
        let scroller = hscroller(&tabs_box, "lemma-pdf-tabs-scroller");
        scroller.set_hexpand(true);
        let add = flat_btn(
            "list-add-symbolic",
            "Open Reference PDF…",
            "Open Reference PDF",
            &["flat", "lemma-pdf-tabs-add"],
        );
        pack!(root, scroller, add);
        Rc::new_cyclic(|weak: &Weak<Self>| {
            let wh = host.clone();
            add.connect_clicked(move |_| with(wh.upgrade(), |h| h.open_pdf_dialog()));
            Self {
                self_weak: weak.clone(),
                host,
                root,
                scroller,
                tabs_box,
                store: RefCell::default(),
                pills: RefCell::default(),
            }
        })
    }
    methods! {
        pub fn widget(&self) -> &gtk::Box = &self.root;
        pub fn active(&self) -> Option<PdfTabState> = { let s = self.store.borrow(); s.tabs.iter().find(|t| Some(t.id) == s.active_id).cloned() };
        pub fn active_id(&self) -> Option<u64> = self.store.borrow().active_id;
        pub fn build_tab_id(&self) -> Option<u64> = self.store.borrow().tabs.iter().find(|t| t.is_build).map(|t| t.id);
        pub fn ensure_build_tab(&self, path: &Path) -> (u64, bool) = { let r = self.store.borrow_mut().ensure_build(path); self.rebuild(None); r };
        pub fn open_reference(&self, path: &Path, bib_key: Option<String>) -> (u64, bool) = { let r = self.store.borrow_mut().open_ref(path, bib_key); self.rebuild(Some(r.0)); r };
        pub fn select(&self, id: u64) -> Option<PdfTabState> = { let st = self.store.borrow_mut().select(id)?; self.rebuild(Some(id)); Some(st) };
        pub fn close(&self, id: u64) -> Option<u64> = { let next = self.store.borrow_mut().close(id); self.rebuild(next); next };
        pub fn update_active_state(&self, f: impl FnOnce(&mut PdfTabState)) = { let mut s = self.store.borrow_mut(); let aid = s.active_id; with(s.tabs.iter_mut().find(|t| Some(t.id) == aid), f); };
    }
    fn rebuild(&self, scroll_to: Option<u64>) {
        let (tabs, aid, vis) = {
            let s = self.store.borrow();
            (s.tabs.clone(), s.active_id, s.show_bar())
        };
        let old = self.pills.take();
        for (_, p) in old {
            self.tabs_box.remove(&p);
        }
        let mut next = Vec::with_capacity(tabs.len());
        let mut target = None;
        for t in &tabs {
            let p = self.build_tab(t, aid == Some(t.id));
            self.tabs_box.append(&p);
            if scroll_to == Some(t.id) {
                target = Some(p.clone());
            }
            next.push((t.id, p));
        }
        self.pills.replace(next);
        self.root.set_visible(vis);
        with(target, |p| {
            scroll_into_view_h(&self.scroller, &self.tabs_box, &p)
        });
    }
    fn build_tab(&self, tab: &PdfTabState, active: bool) -> gtk::Box {
        let (id, pill) = (tab.id, hbox(2, &["lemma-pdf-tab"]));
        let mut tip = tab
            .bib_key
            .as_deref()
            .filter(|k| !k.is_empty())
            .map_or_else(
                || tab.path.display().to_string(),
                |k| format!("[{k}] — {}", tab.path.display()),
            );
        if tab.has_update {
            tip.push_str(" (updated)");
        }
        pill.set_tooltip_text(Some(&tip));
        toggle_class(&pill, "active", active);
        let content = hbox(5, &[]);
        content.set_valign(gtk::Align::Center);
        if tab.is_build {
            let img = gtk::Image::from_icon_name("x-office-document-symbolic");
            set! { img => set_pixel_size(14), add_css_class("lemma-pdf-tab-icon") };
            content.append(&img);
        }
        let tl = ellip_lbl(&tab.title, &["lemma-pdf-tab-title"]);
        set! { tl => set_hexpand(false), set_max_width_chars(24) };
        content.append(&tl);
        if tab.is_build && tab.has_update {
            let d = hbox(0, &["lemma-pdf-tab-dot"]);
            set! { d => set_size_request(6, 6), set_valign(gtk::Align::Center) };
            content.append(&d);
        }
        let main = gtk::Button::new();
        set! { main => set_child(Some(&content)), set_css_classes(&["flat", "lemma-pdf-tab-main"]) };
        set_a11y(&main, &tab.title);
        let (ws, wh) = (self.self_weak.clone(), self.host.clone());
        main.connect_clicked(move |_| {
            if let (Some(t), Some(h)) = (ws.upgrade(), wh.upgrade())
                && t.active_id() != Some(id)
            {
                h.switch_tab(id);
            }
        });
        pill.append(&main);
        if !tab.is_build {
            let close = flat_btn(
                "window-close-symbolic",
                "Close tab",
                &format!("Close {}", tab.title),
                &["flat", "lemma-pdf-tab-close"],
            );
            let wh = self.host.clone();
            close.connect_clicked(move |_| with(wh.upgrade(), |h| h.close_tab(id)));
            pill.append(&close);
            let (mid, wh) = (build! { gtk::GestureClick; button: 2 }, self.host.clone());
            mid.set_propagation_phase(gtk::PropagationPhase::Capture);
            mid.connect_released(move |g, _, _, _| {
                g.set_state(gtk::EventSequenceState::Claimed);
                with(wh.upgrade(), |h| h.close_tab(id));
            });
            pill.add_controller(mid);
        }
        pill
    }
}

methods! {
    fn norm_path(path: &Path) -> PathBuf = {
        if let Ok(c) = std::fs::canonicalize(path) { return c; }
        let mut out = PathBuf::new();
        for c in path.components() {
            match c {
                Component::CurDir => {}
                Component::ParentDir => match out.components().next_back() {
                    Some(Component::Normal(_)) => { out.pop(); }
                    Some(Component::RootDir | Component::Prefix(_)) => {}
                    _ => out.push(c),
                },
                other => out.push(other),
            }
        }
        out
    };
    fn file_title(path: &Path, strip_pdf: bool, fallback: &str) -> String = {
        let is_pdf = strip_pdf && path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("pdf"));
        (if is_pdf { path.file_stem() } else { path.file_name() }).and_then(|s| s.to_str()).filter(|s| !s.is_empty()).map_or_else(|| fallback.into(), ToOwned::to_owned)
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tab_store_lifecycle_dedup_and_close() {
        let mut s = TabStore::default();
        assert!(!s.show_bar());
        let (b, act) = s.ensure_build(Path::new("/proj/main.pdf"));
        assert!(act && !s.show_bar());
        let (r1, c1) = s.open_ref(Path::new("/refs/sub/../paper.pdf"), None);
        assert!(c1 && s.show_bar() && s.tabs[1].title == "paper");
        let (r1b, c1b) = s.open_ref(Path::new("/refs/./paper.pdf"), Some("smith24".into()));
        assert!(!c1b && r1 == r1b && s.tabs[1].bib_key.as_deref() == Some("smith24"));
        let (b2, act2) = s.ensure_build(Path::new("/proj/thesis.pdf"));
        assert!(b2 == b && !act2 && s.tabs[0].has_update && s.tabs[0].title == "thesis.pdf");
        assert!(!s.select(b).unwrap().has_update);
        let (r2, _) = s.open_ref(Path::new("/refs/b.pdf"), None);
        assert_eq!(
            (s.close(r1), s.close(r2), s.close(b)),
            (Some(r2), Some(b), None)
        );
    }
}
