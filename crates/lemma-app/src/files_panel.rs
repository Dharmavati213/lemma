//! Project Files sidebar tab (`window::PAGE_FILES`): lazy virtualized file tree, quick filter,
//! hidden/build toggle, active/dirty/build/review indicators, and right-click actions.

use crate::app::{self, ShortcutGroup};
use crate::file_commands;
use crate::fsutil::{clean_path, display_name};
use crate::ui::{add_action, icon_button, install_css_once};
use crate::weak_cb;
use crate::window::{PAGE_FILES, WindowState};
use adw::prelude::*;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashSet, VecDeque};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let w = $w; $(w.$m($($a),*);)* w }};
}
macro_rules! structs {
    ($($(#[$m:meta])* struct $n:ident { $($f:ident: $t:ty),* $(,)? })*) => {
        $($(#[$m])* struct $n { $($f: $t),* })*
    };
}
macro_rules! one_liners {
    ($($(#[$m:meta])* $vis:vis fn $name:ident($($arg:tt)*) $(-> $ret:ty)? { $($body:tt)* })*) => {
        $($(#[$m])* $vis fn $name($($arg)*) $(-> $ret)? { $($body)* })*
    };
}
macro_rules! body {
    ($($t:tt)*) => {{ $($t)* }};
}
macro_rules! some_or {
    ($e:expr) => {
        match $e {
            Some(v) => v,
            None => return,
        }
    };
    ($e:expr, $r:expr) => {
        match $e {
            Some(v) => v,
            None => return $r,
        }
    };
}

const CSS: &str = ".lemma-files-header{margin:6px 6px 2px 6px;}.lemma-files-row{padding:2px 4px;}\
.lemma-files-active{font-weight:600;color:var(--accent-color);}\
.lemma-files-dirty{font-weight:700;color:var(--accent-color);}\
.lemma-files-main{font-size:10px;font-weight:600;padding:1px 5px;border-radius:999px;\
background-color:color-mix(in srgb,var(--accent-bg-color) 16%,transparent);color:var(--accent-color);}";
const HIDDEN_DIRS: &[&str] = &["build", "out", "target", "node_modules", "auto"];

type RowSig = (
    glib::WeakRef<gtk::ListItem>,
    gtk::TreeListRow,
    glib::SignalHandlerId,
);

structs! {
    struct FileNode { path: PathBuf, name: String, sub: Option<String>, is_dir: bool, children: RefCell<Option<gio::ListStore>>, load: Cell<u8> }
    #[derive(Default)]
    struct Indicators { active: Option<PathBuf>, main_root: Option<PathBuf>, sets: [HashSet<PathBuf>; 3] }
    struct PanelUi { stack: gtk::Stack, empty: adw::StatusPage, search: gtk::SearchEntry, root_store: gio::ListStore, tree_model: gtk::TreeListModel, res_store: gio::ListStore, sel: gtk::SingleSelection, view: gtk::ListView }
    #[derive(Default)]
    struct Panel { state: Weak<WindowState>, page: OnceCell<gtk::Box>, ui: OnceCell<PanelUi>, show_hidden: Cell<bool>, stale: Cell<bool>, ind_dirty: Cell<bool>, cached_ind: RefCell<Option<Indicators>>, reveal: RefCell<Option<PathBuf>>, generation: Cell<u64>, filter_cache: RefCell<Option<(PathBuf, bool, Vec<PathBuf>)>>, filter_loading: Cell<bool>, bound: RefCell<Vec<glib::WeakRef<gtk::ListItem>>>, row_sigs: RefCell<Vec<RowSig>> }
}

one_liners! {
    fn boxed(path: PathBuf, name: String, is_dir: bool, sub: Option<String>) -> glib::BoxedAnyObject { glib::BoxedAnyObject::new(Rc::new(FileNode { path, name, sub, is_dir, children: RefCell::new(None), load: Cell::new(0) })) }
    fn node_of(obj: &glib::Object) -> Option<Rc<FileNode>> { obj.downcast_ref::<glib::BoxedAnyObject>().map(|b| b.borrow::<Rc<FileNode>>().clone()) }
    fn item_node(it: &gtk::ListItem) -> Option<(Rc<FileNode>, Option<gtk::TreeListRow>)> { match it.item()?.downcast::<gtk::TreeListRow>() { Ok(tr) => Some((node_of(&tr.item()?)?, Some(tr))), Err(o) => Some((node_of(&o)?, None)) } }
    fn tree_row_node(m: &gtk::TreeListModel, i: u32) -> Option<(gtk::TreeListRow, Rc<FileNode>)> { let r = m.row(i)?; Some((r.clone(), node_of(&r.item()?)?)) }
    fn set_class(w: &impl WidgetExt, c: &str, on: bool) { if on { w.add_css_class(c); } else { w.remove_css_class(c); } }
    fn query_text(ui: &PanelUi) -> String { ui.search.text().trim().to_lowercase() }
    fn icon_for_node(node: &FileNode, expanded: bool) -> &'static str {
        if node.is_dir { if expanded { "folder-open-symbolic" } else { "folder-symbolic" } } else { match node.path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() { Some("pdf") => "x-office-document-symbolic", Some("png" | "jpg" | "jpeg" | "gif" | "svg" | "webp" | "eps") => "image-x-generic-symbolic", _ => "text-x-generic-symbolic" } }
    }
    fn is_hidden_entry(path: &Path, name: &str, is_dir: bool, root: &Path, outdir: &str) -> bool {
        name.starts_with('.') || if is_dir { (!outdir.trim().is_empty() && clean_path(path) == clean_path(&root.join(outdir.trim()))) || HIDDEN_DIRS.iter().any(|d| d.eq_ignore_ascii_case(name)) || name.starts_with("_minted-") } else { lemma_core::path::is_tex_artifact_name(name) }
    }
    fn read_dir_entries(dir: &Path, root: &Path, outdir: &str, show: bool) -> Vec<(PathBuf, String, bool)> {
        let mut out = dir_entries(dir, root, outdir, show, true); out.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.to_ascii_lowercase().cmp(&b.1.to_ascii_lowercase())).then_with(|| a.1.cmp(&b.1))); out
    }
    fn tex_input_command(root: &Path, path: &Path) -> Option<String> {
        path.extension().and_then(|e| e.to_str()).filter(|e| e.eq_ignore_ascii_case("tex"))?;
        let rel = path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/");
        let stem = if rel.len() >= 4 && rel[rel.len() - 4..].eq_ignore_ascii_case(".tex") { &rel[..rel.len() - 4] } else { &rel };
        Some(format!("\\input{{{stem}}}"))
    }
}

/// Installs a lazy placeholder into `state.sidebar.files` and registers `win.show-files` and
/// `win.reveal-in-files`.
pub fn install(state: &Rc<WindowState>) {
    body! {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let p = Rc::new(Panel { state: Rc::downgrade(state), stale: Cell::new(true), ind_dirty: Cell::new(true), ..Panel::default() });
        let _ = p.page.set(page.clone());
        page.connect_map(weak_cb!(&p, |p, _w| p.on_map()));
        state.sidebar.files.set_child(Some(&page));
        let (ws, wp) = (Rc::downgrade(state), Rc::downgrade(&p));
        add_action(&state.window, "show-files", move || {
            let (s, p) = (some_or!(ws.upgrade()), some_or!(wp.upgrade()));
            s.sidebar.show_page(PAGE_FILES);
            let u = p.ui();
            if u.search.text().is_empty() { u.view.grab_focus(); } else { u.search.grab_focus(); }
        });
        add_action(&state.window, "reveal-in-files", weak_cb!(&p, |p| p.reveal_active()));
        for (id, t) in [("win.show-files", "Show Project Files"), ("win.reveal-in-files", "Reveal Active File in Files")] { app::describe_action(id, t, ShortcutGroup::Navigation, None); }
        app::set_default_accels(state, &[("win.show-files", &["<Shift>F9"])]);
        state.connect_root_changed(weak_cb!(&p, |p, _s| p.on_root_changed()));
        if let Some(b) = state.build.get() { b.connect_finished(weak_cb!(&p, |p, _b| p.mark_dirty())); }
        state.banner.connect_revealed_notify(weak_cb!(&p, |p, _b| p.mark_dirty()));
        state.tab_view.connect_selected_page_notify(weak_cb!(&p, |p, _t| p.mark_dirty()));
        state.tab_view.connect_page_detached(weak_cb!(&p, |p, _t, _pg, _i| p.mark_dirty()));
        let (ws, wp) = (Rc::downgrade(state), Rc::downgrade(&p));
        state.tab_view.connect_page_attached(move |_, pg, _| {
            let (p, s) = (some_or!(wp.upgrade()), some_or!(ws.upgrade()));
            let c = pg.child();
            if let Some(ed) = s.editors().into_iter().find(|e| e.widget().upcast_ref::<gtk::Widget>() == &c) {
                ed.buffer().connect_modified_changed(weak_cb!(&p, |p, _b| p.mark_dirty()));
            }
            p.mark_dirty();
        });
        let keep = RefCell::new(Some(p));
        state.sidebar.files.connect_destroy(move |_| { keep.take(); });
    }
}

impl Panel {
    one_liners! {
        fn ui(self: &Rc<Self>) -> &PanelUi { self.ui.get_or_init(|| self.build_ui()) }
        fn is_mapped(&self) -> bool { self.page.get().is_some_and(WidgetExt::is_mapped) }
        fn on_map(self: &Rc<Self>) { self.ui(); if self.stale.get() { self.load_root(false); } else if self.ind_dirty.replace(false) { self.refresh_indicators(); } }
        fn load_children(self: &Rc<Self>, n: &Rc<FileNode>) { if n.is_dir && n.load.get() == 0 { n.load.set(1); self.load_dir(n.path.clone(), Some(n.clone()), HashSet::new()); } }
        fn mark_dirty(&self) { self.cached_ind.replace(None); if self.ui.get().is_some() && self.is_mapped() { self.refresh_indicators(); } else { self.ind_dirty.set(true); } }
        fn refresh_all(self: &Rc<Self>) { self.filter_cache.replace(None); self.load_root(true); if self.ui.get().is_some_and(|u| !query_text(u).is_empty()) { self.apply_filter(); } }
        fn open_path(&self, path: PathBuf) {
            let s = some_or!(self.state.upgrade()); s.sidebar.dismiss_overlay();
            if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf")) { return crate::references::open_pdf(&s, &path, None); }
            glib::spawn_future_local(async move { if let Err(e) = s.open_file(&path).await { s.toast(&e); } });
        }
        fn show_list(&self, ui: &PanelUi, filt: bool, is_empty: bool) {
            if filt { ui.sel.set_model(Some(&ui.res_store)); } else { ui.sel.set_model(Some(&ui.tree_model)); }
            let _ = set! { &ui.sel; set_autoselect(filt), set_can_unselect(!filt) };
            if is_empty {
                let (ic, t, d) = if filt { ("edit-find-symbolic", "No Matches", "No project file matches the filter.") } else { ("folder-symbolic", "Empty Folder", "Files in the project folder appear here.") };
                let _ = set! { &ui.empty; set_icon_name(Some(ic)), set_title(t), set_description(Some(d)) };
            }
            ui.stack.set_visible_child_name(if is_empty { "empty" } else { "list" });
        }
        fn on_root_changed(self: &Rc<Self>) {
            self.filter_cache.replace(None); self.filter_loading.set(false);
            self.cached_ind.replace(None); self.stale.set(true);
            let ui = some_or!(self.ui.get());
            ui.res_store.remove_all(); ui.root_store.remove_all();
            if self.is_mapped() { self.load_root(false); if !query_text(ui).is_empty() { self.apply_filter(); } }
        }
        fn refresh_indicators(&self) {
            if !self.is_mapped() { return self.ind_dirty.set(true); }
            self.ind_dirty.set(false);
            let ind = self.collect_indicators();
            for w in self.bound.borrow().iter() { if let Some(it) = w.upgrade() && let Some((n, _)) = item_node(&it) { sync_item(&it, &n, &ind); } }
            self.cached_ind.replace(Some(ind));
        }
    }

    fn build_ui(self: &Rc<Self>) -> PanelUi {
        install_css_once("files-panel", CSS);
        let root_store = gio::ListStore::new::<glib::BoxedAnyObject>();
        let tree_model = gtk::TreeListModel::new(root_store.clone(), false, false, |obj| {
            let n = node_of(obj).filter(|n| n.is_dir)?;
            let mut ch = n.children.borrow_mut();
            Some(
                ch.get_or_insert_with(gio::ListStore::new::<glib::BoxedAnyObject>)
                    .clone()
                    .upcast(),
            )
        });
        let res_store = gio::ListStore::new::<glib::BoxedAnyObject>();
        let sel = set! { gtk::SingleSelection::new(Some(tree_model.clone())); set_autoselect(false), set_can_unselect(true) };
        let view = set! { gtk::ListView::new(Some(sel.clone()), Some(row_factory(Rc::downgrade(self)))); set_single_click_activate(true), add_css_class("navigation-sidebar"), update_property(&[gtk::accessible::Property::Label("Project Files")]) };
        let sc = set! { gtk::ScrolledWindow::new(); set_hscrollbar_policy(gtk::PolicyType::Never), set_vexpand(true), set_child(Some(&view)) };
        let empty = set! { adw::StatusPage::new(); add_css_class("compact"), set_vexpand(true) };
        let stack = set! { gtk::Stack::new(); add_named(&sc, Some("list")), add_named(&empty, Some("empty")) };
        let search = set! { gtk::SearchEntry::new(); set_placeholder_text(Some("Filter Files")), set_search_delay(80), set_hexpand(true), update_property(&[gtk::accessible::Property::Label("Filter Project Files")]) };
        let reveal = set! { icon_button("find-location-symbolic", "Reveal Active File", &["flat"]); set_action_name(Some("win.reveal-in-files")), set_valign(gtk::Align::Center) };
        let hidden = set! { gtk::ToggleButton::new(); set_icon_name("view-reveal-symbolic"), set_tooltip_text(Some("Show Hidden & Build Files")), add_css_class("flat"), set_valign(gtk::Align::Center), update_property(&[gtk::accessible::Property::Label("Show Hidden and Build Files")]) };
        let refresh = set! { icon_button("view-refresh-symbolic", "Refresh Files", &["flat"]); set_valign(gtk::Align::Center), update_property(&[gtk::accessible::Property::Label("Refresh Project Files")]) };
        let hdr = set! { gtk::Box::new(gtk::Orientation::Horizontal, 4); add_css_class("lemma-files-header"), append(&search), append(&reveal), append(&hidden), append(&refresh) };
        body! {
            if let Some(page) = self.page.get() { let _ = set! { page; append(&hdr), append(&stack) }; }
            view.connect_activate(weak_cb!(self, |p, _v, pos| p.activate(pos)));
            search.connect_search_changed(weak_cb!(self, |p, _e| p.apply_filter()));
            search.connect_activate(weak_cb!(self, |p, _e| if p.ui.get().is_some_and(|u| !query_text(u).is_empty() && u.res_store.n_items() > 0) { p.activate(0); }));
            hidden.connect_toggled(weak_cb!(self, |p, b| { p.show_hidden.set(b.is_active()); p.refresh_all(); }));
            refresh.connect_clicked(weak_cb!(self, |p, _b| p.refresh_all()));
        }
        PanelUi {
            stack,
            empty,
            search,
            root_store,
            tree_model,
            res_store,
            sel,
            view,
        }
    }

    fn load_root(self: &Rc<Self>, preserve: bool) {
        body! {
            let (s, ui) = (some_or!(self.state.upgrade()), self.ui());
            let expanded: HashSet<_> = if preserve {
                (0..ui.tree_model.n_items()).filter_map(|i| tree_row_node(&ui.tree_model, i)).filter(|(r, n)| r.is_expanded() && n.is_dir).map(|(_, n)| n.path.clone()).collect()
            } else { HashSet::new() };
            self.generation.set(self.generation.get().wrapping_add(1));
            self.stale.set(false);
            self.load_dir(s.workspace.root().path().to_path_buf(), None, expanded);
        }
    }

    fn load_dir(
        self: &Rc<Self>,
        dir: PathBuf,
        target: Option<Rc<FileNode>>,
        expanded: HashSet<PathBuf>,
    ) {
        body! {
            let s = some_or!(self.state.upgrade());
            let root = s.workspace.root().path().to_path_buf();
            let (outdir, show, g) = (s.config.build.outdir.clone(), self.show_hidden.get(), self.generation.get());
            let (wp, wn) = (Rc::downgrade(self), target.as_ref().map(Rc::downgrade));
            glib::spawn_future_local(async move {
                let entries = gio::spawn_blocking(move || read_dir_entries(&dir, &root, &outdir, show)).await.unwrap_or_default();
                let p = some_or!(wp.upgrade());
                let stale = p.generation.get() != g;
                let items: Vec<_> = entries.into_iter().map(|(pa, nm, d)| boxed(pa, nm, d, None)).collect();
                if let Some(wn) = wn {
                    let n = some_or!(wn.upgrade());
                    if stale { return n.load.set(0); }
                    n.load.set(2);
                    let mut ch = n.children.borrow_mut();
                    let st = ch.get_or_insert_with(gio::ListStore::new::<glib::BoxedAnyObject>);
                    st.splice(0, st.n_items(), &items);
                } else if !stale && let Some(ui) = p.ui.get() {
                    let empty = items.is_empty();
                    ui.root_store.splice(0, ui.root_store.n_items(), &items);
                    if query_text(ui).is_empty() { p.show_list(ui, false, empty); }
                    if !expanded.is_empty() {
                        for i in 0..ui.tree_model.n_items() {
                            if let Some((r, n)) = tree_row_node(&ui.tree_model, i) && n.is_dir && expanded.contains(&n.path) { r.set_expanded(true); p.load_children(&n); }
                        }
                    }
                }
                if !stale { p.refresh_indicators(); p.advance_reveal(); }
            });
        }
    }

    fn reveal_active(self: &Rc<Self>) {
        body! {
            let s = some_or!(self.state.upgrade());
            let Some(active) = s.active_editor().map(|e| e.document().path().to_path_buf()) else { return s.toast("No active file to reveal"); };
            if active.strip_prefix(s.workspace.root().path()).is_err() { return s.toast("Active file is outside the project folder"); }
            let ui = self.ui();
            s.sidebar.show_page(PAGE_FILES);
            if !ui.search.text().is_empty() { ui.search.set_text(""); }
            self.reveal.replace(Some(active));
            if self.stale.get() { self.load_root(false); } else { self.advance_reveal(); }
        }
    }

    fn advance_reveal(self: &Rc<Self>) {
        body! {
            let (target, ui) = (some_or!(self.reveal.borrow().clone()), some_or!(self.ui.get()));
            for i in 0..ui.tree_model.n_items() {
                let Some((row, n)) = tree_row_node(&ui.tree_model, i) else { continue };
                if n.path == target {
                    self.reveal.replace(None);
                    ui.sel.set_selected(i);
                    ui.view.scroll_to(i, gtk::ListScrollFlags::FOCUS | gtk::ListScrollFlags::SELECT, None);
                    return;
                }
                if n.is_dir && target.starts_with(&n.path) { row.set_expanded(true); if n.load.get() != 2 { return self.load_children(&n); } }
            }
            self.reveal.replace(None);
        }
    }

    fn activate(self: &Rc<Self>, pos: u32) {
        body! {
            let ui = some_or!(self.ui.get());
            if !query_text(ui).is_empty() {
                if let Some(n) = ui.res_store.item(pos).and_then(|o| node_of(&o)) { self.open_path(n.path.clone()); }
                return;
            }
            let (row, n) = some_or!(tree_row_node(&ui.tree_model, pos));
            if n.is_dir { let ex = !row.is_expanded(); row.set_expanded(ex); if ex { self.load_children(&n); } } else { self.open_path(n.path.clone()); }
        }
    }

    fn apply_filter(self: &Rc<Self>) {
        body! {
            let ui = some_or!(self.ui.get());
            let q = query_text(ui);
            if q.is_empty() { return self.show_list(ui, false, ui.root_store.n_items() == 0); }
            let s = some_or!(self.state.upgrade());
            let (root, show) = (s.workspace.root().path().to_path_buf(), self.show_hidden.get());
            if let Some((cr, ch, f)) = self.filter_cache.borrow().as_ref() && *cr == root && *ch == show { return self.populate_filter(ui, &root, f, &q); }
            if self.filter_loading.replace(true) { return; }
            let (outdir, g, wp) = (s.config.build.outdir.clone(), self.generation.get(), Rc::downgrade(self));
            glib::spawn_future_local(async move {
                let rt = root.clone();
                let files = gio::spawn_blocking(move || walk_files(&rt, &outdir, show)).await.unwrap_or_default();
                let p = some_or!(wp.upgrade());
                p.filter_loading.set(false);
                if p.generation.get() != g { return; }
                p.filter_cache.replace(Some((root.clone(), show, files)));
                if let Some(ui) = p.ui.get() {
                    let q = query_text(ui);
                    if !q.is_empty() && let Some((_, _, f)) = p.filter_cache.borrow().as_ref() { p.populate_filter(ui, &root, f, &q); }
                }
            });
        }
    }

    fn populate_filter(&self, ui: &PanelUi, root: &Path, files: &[PathBuf], q: &str) {
        body! {
            let terms: Vec<&str> = q.split_whitespace().collect();
            let mut hits: Vec<_> = files.iter().filter_map(|p| {
                let rel = p.strip_prefix(root).unwrap_or(p).to_string_lossy();
                let rl = rel.to_lowercase();
                terms.iter().all(|t| rl.contains(t)).then(|| { let nl = display_name(p).to_lowercase(); (2 - u8::from(nl.contains(q)) - u8::from(nl.starts_with(q)), rel.into_owned(), p) })
            }).collect();
            hits.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let items: Vec<_> = hits.into_iter().take(500).map(|(_, rel, p)| {
                let sub = Path::new(&rel).parent().filter(|d| !d.as_os_str().is_empty()).map(|d| d.display().to_string());
                boxed(p.clone(), display_name(p), false, sub)
            }).collect();
            let empty = items.is_empty();
            ui.res_store.splice(0, ui.res_store.n_items(), &items);
            self.show_list(ui, true, empty);
            self.refresh_indicators();
        }
    }

    fn collect_indicators(&self) -> Indicators {
        let s = some_or!(self.state.upgrade(), Indicators::default());
        let mut ind = Indicators {
            active: s.active_editor().map(|e| e.document().path().to_path_buf()),
            main_root: s.build.get().and_then(|b| b.root()),
            sets: Default::default(),
        };
        body! {
            for doc in s.workspace.documents() {
                if doc.review.borrow().as_ref().is_some_and(|r| !r.is_clean()) { ind.sets[1].insert(doc.path().to_path_buf()); }
                if doc.is_dirty() { ind.sets[2].insert(doc.path().to_path_buf()); }
            }
            if let Some(b) = s.build.get() {
                ind.sets[0] = b.diagnostics().problems().into_iter().filter(|p| p.severity == lemma_core::Severity::Error).map(|p| p.path).collect();
            }
        }
        ind
    }

    fn disconnect_row_sig(&self, item: &gtk::ListItem) {
        body! {
            let mut sigs = self.row_sigs.borrow_mut();
            let mut i = 0;
            while i < sigs.len() {
                if sigs[i].0.upgrade().is_none_or(|it| it == *item) { let (_, row, id) = sigs.swap_remove(i); row.disconnect(id); } else { i += 1; }
            }
        }
    }

    fn show_context_menu(
        self: &Rc<Self>,
        anchor: &gtk::Widget,
        x: f64,
        y: f64,
        node: Rc<FileNode>,
        tr: Option<gtk::TreeListRow>,
    ) {
        body! {
            let s = some_or!(self.state.upgrade());
            let ic = (!node.is_dir).then(|| tex_input_command(s.workspace.root().path(), &node.path)).flatten();
            let group = gio::SimpleActionGroup::new();
            let act = gio::SimpleAction::new("act", Some(glib::VariantTy::STRING));
            let (wp, ws, ic_cb) = (Rc::downgrade(self), Rc::downgrade(&s), ic.clone());
            act.connect_activate(move |_, param| {
                let (p, s, k) = (some_or!(wp.upgrade()), some_or!(ws.upgrade()), some_or!(param.and_then(|v| v.get::<String>())));
                let copy = |t: &str| { s.window.clipboard().set_text(t); s.toast(&format!("Copied “{t}”")); };
                match k.as_str() {
                    "open" if node.is_dir => if let Some(r) = &tr { let ex = !r.is_expanded(); r.set_expanded(ex); if ex { p.load_children(&node); } },
                    "open" => p.open_path(node.path.clone()),
                    "new" => file_commands::new_file_in_folder(&s, if node.is_dir { node.path.clone() } else { node.path.parent().map_or_else(|| s.workspace.root().path().to_path_buf(), Path::to_path_buf) }),
                    "input" => if let Some(cmd) = &ic_cb { copy(cmd); },
                    "rel" => copy(&s.workspace.root().relative(&node.path).unwrap_or(&node.path).display().to_string()),
                    "fm" if !s.scripted => {
                        let (path, win) = (node.path.clone(), s.window.clone());
                        glib::spawn_future_local(async move { if let Err(e) = show_in_file_manager(&path, win.upcast_ref()).await { s.toast(&format!("Could not open file manager: {e}")); } });
                    }
                    _ => {}
                }
            });
            group.add_action(&act);
            let menu = gio::Menu::new();
            let sec = |items: &[(&str, &str)]| {
                let m = gio::Menu::new();
                for &(l, k) in items { m.append_item(&set! { gio::MenuItem::new(Some(l), None); set_action_and_target_value(Some("ft.act"), Some(&k.to_variant())) }); }
                menu.append_section(None, &m);
            };
            sec(&[("_Open", "open"), ("_New File Here…", "new")]);
            let util = &[("Copy \\input{…}", "input"), ("Copy Relative _Path", "rel"), ("Show in _File Manager", "fm")];
            sec(if ic.is_some() { util } else { &util[1..] });
            let pop = set! { gtk::PopoverMenu::from_model(Some(&menu)); set_has_arrow(false), set_halign(gtk::Align::Start), insert_action_group("ft", Some(&group)), set_parent(anchor), set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1))) };
            pop.connect_closed(|p| p.unparent());
            pop.popup();
        }
    }
}

fn sync_item(it: &gtk::ListItem, node: &FileNode, ind: &Indicators) {
    body! {
        let tb = some_or!(it.child().and_downcast::<gtk::TreeExpander>().and_then(|e| e.child()?.first_child()?.next_sibling()));
        let label = some_or!(tb.first_child());
        let f = (!node.is_dir).then_some(node);
        set_class(&label, "lemma-files-active", f.is_some_and(|n| ind.active.as_deref() == Some(n.path.as_path())));
        let mut cur = tb.next_sibling();
        for v in [f.is_some_and(|n| ind.main_root.as_deref() == Some(n.path.as_path())), f.is_some_and(|n| ind.sets[0].contains(&n.path)), f.is_some_and(|n| ind.sets[1].contains(&n.path)), f.is_some_and(|n| ind.sets[2].contains(&n.path))] {
            if let Some(w) = cur { w.set_visible(v); cur = w.next_sibling(); }
        }
    }
}

fn row_factory(panel: Weak<Panel>) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    let (ps, pb) = (panel.clone(), panel.clone());
    factory.connect_setup(move |_, obj| {
        body! {
            let item = some_or!(obj.downcast_ref::<gtk::ListItem>());
            let icon = set! { gtk::Image::new(); set_pixel_size(16) };
            let label = set! { gtk::Label::new(None); set_xalign(0.0), set_hexpand(true), set_ellipsize(pango::EllipsizeMode::End) };
            let sub = set! { gtk::Label::new(None); set_xalign(0.0), set_ellipsize(pango::EllipsizeMode::Middle), set_css_classes(&["caption", "dim-label"]), set_visible(false) };
            let tb = set! { gtk::Box::new(gtk::Orientation::Vertical, 1); set_hexpand(true), append(&label), append(&sub) };
            let badge = |t, c| set! { gtk::Label::new(Some(t)); set_visible(false), set_valign(gtk::Align::Center), add_css_class(c) };
            let dot = |i, tip, c| set! { gtk::Image::from_icon_name(i); set_pixel_size(12), set_visible(false), set_tooltip_text(Some(tip)), add_css_class(c) };
            let rb = set! { gtk::Box::new(gtk::Orientation::Horizontal, 6); add_css_class("lemma-files-row"), append(&icon), append(&tb), append(&badge("Main", "lemma-files-main")), append(&dot("dialog-error-symbolic", "Build errors", "error")), append(&dot("document-edit-symbolic", "Pending agent changes", "accent")), append(&badge("•", "lemma-files-dirty")) };
            item.set_child(Some(&set! { gtk::TreeExpander::new(); set_child(Some(&rb)) }));
            let click = set! { gtk::GestureClick::new(); set_button(gtk::gdk::BUTTON_SECONDARY) };
            let (wp, wi) = (ps.clone(), item.downgrade());
            click.connect_pressed(move |g, _, x, y| {
                g.set_state(gtk::EventSequenceState::Claimed);
                if let (Some(p), Some(it), Some(w)) = (wp.upgrade(), wi.upgrade(), g.widget()) && let Some((n, tr)) = item_node(&it) { p.show_context_menu(&w, x, y, n, tr); }
            });
            rb.add_controller(click);
        }
    });
    factory.connect_bind(move |_, obj| {
        body! {
            let item = some_or!(obj.downcast_ref::<gtk::ListItem>());
            let ((node, tr), exp) = (some_or!(item_node(item)), some_or!(item.child().and_downcast::<gtk::TreeExpander>()));
            let icon = some_or!(exp.child().and_then(|r| r.first_child()).and_downcast::<gtk::Image>());
            let tb = some_or!(icon.next_sibling());
            if let Some(l) = tb.first_child().and_downcast::<gtk::Label>() { l.set_text(&node.name); }
            if let Some(sub) = tb.last_child().and_downcast::<gtk::Label>() { sub.set_visible(node.sub.is_some()); if let Some(t) = &node.sub { sub.set_text(t); } }
            icon.set_icon_name(Some(icon_for_node(&node, tr.as_ref().is_some_and(|r| r.is_expanded()))));
            let _ = set! { &exp; set_tooltip_text(Some(&node.path.display().to_string())), set_hide_expander(tr.is_none()), set_list_row(tr.as_ref()) };
            let p = some_or!(pb.upgrade());
            p.disconnect_row_sig(item);
            if let Some(tr) = tr {
                let (wp, nf) = (pb.clone(), node.clone());
                let id = tr.connect_expanded_notify(move |r| { let ex = r.is_expanded(); icon.set_icon_name(Some(icon_for_node(&nf, ex))); if ex && let Some(p) = wp.upgrade() { p.load_children(&nf); } });
                p.row_sigs.borrow_mut().push((item.downgrade(), tr, id));
            }
            let mut cache = p.cached_ind.borrow_mut();
            sync_item(item, &node, cache.get_or_insert_with(|| p.collect_indicators()));
            let mut b = p.bound.borrow_mut();
            b.retain(|w| w.upgrade().is_some_and(|i| i != *item));
            b.push(item.downgrade());
        }
    });
    factory.connect_unbind(move |_, obj| {
        body! {
            let item = some_or!(obj.downcast_ref::<gtk::ListItem>());
            if let Some(exp) = item.child().and_downcast::<gtk::TreeExpander>() { exp.set_list_row(None); }
            if let Some(p) = panel.upgrade() { p.disconnect_row_sig(item); p.bound.borrow_mut().retain(|w| w.upgrade().is_some_and(|i| i != *item)); }
        }
    });
    factory
}

fn dir_entries(
    dir: &Path,
    root: &Path,
    outdir: &str,
    show: bool,
    follow: bool,
) -> Vec<(PathBuf, String, bool)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let ft = e.file_type().ok()?;
            if !follow && (ft.is_symlink() || (!ft.is_dir() && !ft.is_file())) {
                return None;
            }
            let (path, name) = (e.path(), e.file_name().to_string_lossy().into_owned());
            let is_dir = if ft.is_symlink() {
                std::fs::metadata(&path).is_ok_and(|m| m.is_dir())
            } else {
                ft.is_dir()
            };
            (show || !is_hidden_entry(&path, &name, is_dir, root, outdir))
                .then_some((path, name, is_dir))
        })
        .collect()
}

fn walk_files(root: &Path, outdir: &str, show: bool) -> Vec<PathBuf> {
    let (mut files, mut q, mut dirs) = (Vec::new(), VecDeque::from([root.to_path_buf()]), 0usize);
    while let Some(dir) = q.pop_front() {
        if dirs >= 1_000 {
            break;
        }
        dirs += 1;
        for (path, _, is_dir) in dir_entries(&dir, root, outdir, show, false) {
            if is_dir {
                q.push_back(path);
            } else {
                files.push(path);
                if files.len() >= 5_000 {
                    return files;
                }
            }
        }
    }
    files
}

async fn show_in_file_manager(path: &Path, parent: &gtk::Window) -> Result<(), glib::Error> {
    if cfg!(target_os = "macos") {
        let argv = [
            OsStr::new("/usr/bin/open"),
            OsStr::new("-R"),
            path.as_os_str(),
        ];
        return gio::Subprocess::newv(&argv, gio::SubprocessFlags::NONE)?
            .wait_check_future()
            .await;
    }
    let l = gtk::FileLauncher::new(Some(&gio::File::for_path(path)));
    if path.is_dir() {
        l.launch_future(Some(parent)).await
    } else {
        l.open_containing_folder_future(Some(parent)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tex_input_and_hidden_rules() {
        body! {
            let r = Path::new("/proj");
            for (p, exp) in [("chapters/intro.tex", Some("\\input{chapters/intro}")), ("macros.tex", Some("\\input{macros}")), ("refs.bib", None)] {
                assert_eq!(tex_input_command(r, &r.join(p)).as_deref(), exp);
            }
            for (n, d, o, exp) in [
                (".git", true, ".build", true), ("out_custom", true, "out_custom", true), ("build", true, ".build", true),
                ("main.aux", false, ".build", true), ("main.synctex.gz", false, ".build", true),
                ("chapters", true, ".build", false), ("main.tex", false, ".build", false), ("main.pdf", false, ".build", false),
            ] {
                assert_eq!(is_hidden_entry(&r.join(n), n, d, r, o), exp, "{n}");
            }
        }
    }

    #[test]
    fn read_dir_entries_sorts_dirs_before_files_and_respects_show_hidden() {
        body! {
            let dir = crate::fsutil::private_temp_dir("lemma-files-panel-").unwrap();
            for d in ["chapters", ".build"] { std::fs::create_dir_all(dir.join(d)).unwrap(); }
            for f in ["z.tex", "A.tex", "main.aux", ".hidden"] { std::fs::write(dir.join(f), "").unwrap(); }
            let names = |show| read_dir_entries(&dir, &dir, ".build", show).into_iter().map(|e| e.1).collect::<Vec<_>>();
            assert_eq!(names(false), vec!["chapters", "A.tex", "z.tex"]);
            assert_eq!(names(true), vec![".build", "chapters", ".hidden", "A.tex", "main.aux", "z.tex"]);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
