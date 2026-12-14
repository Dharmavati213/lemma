//! Lazy-constructed References / Library sidebar panel (zero widget creation at window startup).

use super::library::{self, EntrySource, LibraryEntry, LibraryFilter};
use super::zotero;
use crate::fsutil::display_name;
use crate::settings::ConfigFile;
use crate::ui::{add_action, icon_button, install_css_once};
use crate::{weak_cb, window::WindowState, workspace::normalize};
use adw::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::{Rc, Weak};

const CSS: &str = ".lemma-refs-header{margin:6px 6px 4px 6px;}\
.lemma-refs-filters{margin:0 6px 4px 6px;}\
.lemma-refs-filter{padding:2px 6px;min-height:24px;font-size:12px;}\
.lemma-refs-row{padding:6px 8px;}\
.lemma-refs-title{font-weight:500;}\
.lemma-refs-actions button{min-height:24px;min-width:24px;padding:2px 4px;}\
.lemma-refs-empty-actions{margin-top:8px;}";

macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let w = $w; $(w.$m($($a),*);)* w }};
}
macro_rules! structs {
    ($($(#[$m:meta])* $vis:vis struct $n:ident { $($f:ident: $t:ty),* $(,)? })*) => {
        $($(#[$m])* $vis struct $n { $($f: $t),* })*
    };
}
macro_rules! one_liners {
    ($($vis:vis fn $n:ident($($a:tt)*) $(-> $r:ty)? { $($b:tt)* })*) => {
        $($vis fn $n($($a)*) $(-> $r)? { $($b)* })*
    };
}
macro_rules! body {
    ($($t:tt)*) => {{ $($t)* }};
}

structs! {
    struct BoundRow { entry: RefCell<Option<Rc<LibraryEntry>>>, title: gtk::Label, subtitle: gtk::Label, pdf_btn: gtk::Button, cite_btn: gtk::Button }
    struct PanelUi { page: gtk::Box, stack: gtk::Stack, search_entry: gtk::SearchEntry, list_view: gtk::ListView, store: gio::ListStore, entries: RefCell<Vec<LibraryEntry>>, filter: RefCell<LibraryFilter>, generation: Cell<u64>, downloading: RefCell<HashSet<String>> }
    /// Lazily-built References sidebar panel: zero GTK widgets created until first map or focus.
    pub(crate) struct ReferencesPanel { state: Weak<WindowState>, slot: adw::Bin, ui: RefCell<Option<Rc<PanelUi>>>, stale: Cell<bool> }
}

one_liners! {
    fn entry_of(obj: &glib::Object) -> Option<Rc<LibraryEntry>> { Some(obj.downcast_ref::<glib::BoxedAnyObject>()?.borrow::<Rc<LibraryEntry>>().clone()) }
    fn a11y(w: &impl IsA<gtk::Accessible>, lbl: &str) { w.update_property(&[gtk::accessible::Property::Label(lbl)]); }
    fn mk_box(vert: bool, sp: i32, cls: &[&str], kids: &[&gtk::Widget]) -> gtk::Box { let b = gtk::Box::new(if vert { gtk::Orientation::Vertical } else { gtk::Orientation::Horizontal }, sp); cls.iter().for_each(|c| b.add_css_class(c)); kids.iter().for_each(|w| b.append(*w)); b }
    fn mk_btn(ic: &str, tip: &str, act: Option<&str>) -> gtk::Button { let b = set! { icon_button(ic, tip, &["flat"]); set_valign(gtk::Align::Center) }; if let Some(a) = act { b.set_action_name(Some(a)); } else { b.set_focus_on_click(false); } b }
    fn mk_menu(secs: &[&[(&str, &str)]]) -> gio::Menu { let m = gio::Menu::new(); for sec in secs { let s = gio::Menu::new(); for (l, a) in *sec { s.append(Some(l), Some(a)); } m.append_section(None, &s); } m }
    fn status_page(ic: &str, title: &str, desc: &str, child: Option<&gtk::Box>) -> adw::StatusPage { let p = set! { adw::StatusPage::new(); set_icon_name(Some(ic)), set_title(title), set_description(Some(desc)), add_css_class("compact"), set_vexpand(true) }; if let Some(c) = child { p.set_child(Some(c)); } p }
    fn with_bound(wp: &Weak<ReferencesPanel>, wb: &Weak<BoundRow>, f: impl FnOnce(Rc<ReferencesPanel>, Rc<LibraryEntry>)) { if let (Some(p), Some(b)) = (wp.upgrade(), wb.upgrade()) && let Some(e) = b.entry.borrow().clone() { f(p, e); } }
    fn bound_row_of(item: &gtk::ListItem) -> Option<Rc<BoundRow>> { unsafe { item.data::<Rc<BoundRow>>("lemma-ref-row").map(|p| p.as_ref().clone()) } }
    fn open_url(s: &Rc<WindowState>, url: &str) { if s.scripted { return; } let ws = Rc::downgrade(s); gtk::UriLauncher::new(url).launch(Some(&s.window), None::<&gio::Cancellable>, move |r| { if let (Err(e), Some(s)) = (r, ws.upgrade()) && !e.matches(gtk::DialogError::Dismissed) { s.toast(&format!("Could not open URL: {e}")); } }); }
}

pub(crate) fn install(state: &Rc<WindowState>, slot: &adw::Bin) -> Rc<ReferencesPanel> {
    body! {
        let panel = Rc::new(ReferencesPanel { state: Rc::downgrade(state), slot: slot.clone(), ui: RefCell::new(None), stale: Cell::new(true) });
        slot.connect_map(weak_cb!(&panel, |p, _| p.on_mapped()));
        state.connect_root_changed(weak_cb!(&panel, |p, _| p.mark_stale()));
        state.connect_config_changed(weak_cb!(&panel, |p, _, f| if f == ConfigFile::Config { p.mark_stale(); }));
        super::connect_library_changed(state, weak_cb!(&panel, |p| p.mark_stale()));
        let wp = Rc::downgrade(&panel);
        let hook = crate::saver::connect_saved(move |path, _| {
            if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("bib")) && let Some(p) = wp.upgrade() { p.mark_stale(); }
        });
        let (keep, hook) = (RefCell::new(Some(panel.clone())), Cell::new(Some(hook)));
        slot.connect_destroy(move |_| {
            if let Some(id) = hook.take() { crate::saver::disconnect_saved(id); }
            keep.take();
        });
        panel
    }
}

impl ReferencesPanel {
    fn ensure_ui(self: &Rc<Self>) -> Option<Rc<PanelUi>> {
        body! {
            if let Some(ui) = self.ui.borrow().as_ref() { return Some(ui.clone()); }
            let _ = self.state.upgrade()?;
            install_css_once("references-panel", CSS);
            let ui = build_ui(self);
            self.slot.set_child(Some(&ui.page));
            self.ui.replace(Some(ui.clone()));
            Some(ui)
        }
    }

    fn on_mapped(self: &Rc<Self>) {
        if self.ensure_ui().is_some() && self.stale.get() {
            self.reload();
        }
    }

    pub(crate) fn focus_primary(self: &Rc<Self>) {
        body! {
            let Some(ui) = self.ensure_ui() else { return };
            if self.stale.get() { self.reload(); }
            if ui.search_entry.text().is_empty() && ui.store.n_items() > 0 { ui.list_view.grab_focus(); } else { ui.search_entry.grab_focus(); }
        }
    }

    fn mark_stale(self: &Rc<Self>) {
        self.stale.set(true);
        if self.slot.is_mapped() && self.ui.borrow().is_some() {
            self.reload();
        }
    }

    fn reload(self: &Rc<Self>) {
        body! {
            let (Some(st), Some(ui)) = (self.state.upgrade(), self.ensure_ui()) else { return };
            let rev = ui.generation.get().wrapping_add(1);
            ui.generation.set(rev); self.stale.set(false);
            let (lbibs, pdirs, zdir, lst) = (
                super::configured_library_bibs(&st), super::configured_pdf_dirs(&st),
                super::configured_zotero_dir(&st), super::library_state_snapshot(&st),
            );
            let (wp, ws) = (Rc::downgrade(self), Rc::downgrade(&st));
            glib::spawn_future_local(async move {
                let Some(st) = ws.upgrade() else { return };
                let pbibs = super::discover_project_bibs(&st).await;
                let entries = gio::spawn_blocking(move || library::build_entries(&pbibs, &lbibs, &[], &pdirs, &zdir, &lst))
                    .await.unwrap_or_default();
                let Some(p) = wp.upgrade() else { return };
                let Some(ui) = p.ui.borrow().clone() else { return };
                if ui.generation.get() != rev { return; }
                if let Some(st) = p.state.upgrade() { super::set_cached_entries(&st, entries.clone()); }
                ui.entries.replace(entries);
                apply_filter(&ui);
            });
        }
    }

    fn activate_row(self: &Rc<Self>, pos: u32) {
        body! {
            let item = self.ui.borrow().as_ref().and_then(|u| u.store.item(pos));
            let (Some(e), Some(st)) = (item.and_then(|o| entry_of(&o)), self.state.upgrade()) else { return };
            if let Some(pdf) = &e.pdf_path { super::open_pdf(&st, pdf, (!e.key.is_empty()).then(|| e.key.clone())); }
            else if e.arxiv.is_some() { self.download_arxiv(&e); }
            else if !e.key.is_empty() { super::cite_in_editor(&st, &e.key, None); }
        }
    }

    fn download_arxiv(self: &Rc<Self>, e: &Rc<LibraryEntry>) {
        body! {
            let (Some(aid), Some(st), Some(ui)) = (e.arxiv.clone(), self.state.upgrade(), self.ui.borrow().clone()) else { return };
            if !ui.downloading.borrow_mut().insert(aid.clone()) { return st.toast(&format!("Already downloading arXiv:{aid}…")); }
            st.toast(&format!("Downloading arXiv:{aid} PDF…"));
            let dest = st.paths.as_ref().map(|p| p.papers_dir()).unwrap_or_else(|| std::env::temp_dir().join("lemma-papers"));
            let akey = if e.key.is_empty() { e.id.clone() } else { e.key.clone() };
            let ckey = (!e.key.is_empty()).then(|| e.key.clone());
            let (wu, ws, tid) = (Rc::downgrade(&ui), Rc::downgrade(&st), aid.clone());
            glib::spawn_future_local(async move {
                let res = gio::spawn_blocking(move || zotero::download_arxiv_pdf(&tid, &dest)).await
                    .unwrap_or_else(|_| Err("Downloading the PDF failed unexpectedly".into()));
                if let Some(u) = wu.upgrade() { u.downloading.borrow_mut().remove(&aid); }
                let Some(st) = ws.upgrade() else { return };
                match res {
                    Ok(p) => { super::attach_pdf_to_key(&st, &akey, &p); super::open_pdf(&st, &p, ckey); }
                    Err(msg) => st.toast(&msg),
                }
            });
        }
    }

    fn pick_path(
        self: &Rc<Self>,
        title: &'static str,
        accept: &'static str,
        filt: Option<(&'static str, &'static [&'static str])>,
        folder: bool,
        on_pick: impl FnOnce(Rc<WindowState>, std::path::PathBuf) + 'static,
    ) {
        body! {
            let Some(st) = self.state.upgrade().filter(|s| !s.scripted) else { return };
            glib::spawn_future_local(async move {
                let dlg = set! {
                    gtk::FileDialog::new(); set_title(title), set_accept_label(Some(accept)), set_modal(true),
                    set_initial_folder(Some(&gio::File::for_path(st.workspace.root().path())))
                };
                if let Some((nm, pats)) = filt {
                    let fs = gio::ListStore::new::<gtk::FileFilter>();
                    let mk_f = |n: &str, ps: &[&str]| { let f = set! { gtk::FileFilter::new(); set_name(Some(n)) }; ps.iter().for_each(|p| f.add_pattern(p)); f };
                    let f1 = mk_f(nm, pats);
                    fs.append(&f1); fs.append(&mk_f("All Files", &["*"]));
                    dlg.set_filters(Some(&fs)); dlg.set_default_filter(Some(&f1));
                }
                let res = if folder { dlg.select_folder_future(Some(&st.window)).await } else { dlg.open_future(Some(&st.window)).await };
                let Ok(f) = res else { return };
                match f.path() { Some(p) => on_pick(st, p), None => st.toast("Only local paths are supported") }
            });
        }
    }

    fn prompt_attach_pdf(self: &Rc<Self>, e: &Rc<LibraryEntry>) {
        body! {
            let key = if e.key.is_empty() { e.id.clone() } else { e.key.clone() };
            let lbl = if e.key.is_empty() { entry_title(e) } else { format!("@{}", e.key) };
            self.pick_path("Attach Local PDF", "Attach", Some(("PDF Documents", &["*.pdf", "*.PDF"][..])), false, move |st, p| {
                super::attach_pdf_to_key(&st, &key, &p);
                st.toast(&format!("Attached {} to {lbl}", display_name(&p)));
            });
        }
    }

    fn prompt_add_source(self: &Rc<Self>, folder: bool) {
        body! {
            let (title, flt, noun) = if folder { ("Add PDF Folder", None, "PDF folder") }
                else { ("Add .bib Library File", Some(("BibTeX Files", &["*.bib", "*.BIB"][..])), "library") };
            self.pick_path(title, "Add", flt, folder, move |st, p| {
                let (norm, name) = (normalize(&p), display_name(&p));
                let added = super::update_library_state(&st, |lib| {
                    let list = if folder { &mut lib.extra_pdf_dirs } else { &mut lib.extra_bibs };
                    if list.iter().any(|x| normalize(x) == norm) { return false; }
                    list.push(norm.clone()); true
                });
                st.toast(&if added { format!("Added {noun} {name}") } else { format!("{name} is already in your library") });
            });
        }
    }

    fn show_row_menu(
        self: &Rc<Self>,
        anchor: &impl IsA<gtk::Widget>,
        pt: Option<(f64, f64)>,
        e: &Rc<LibraryEntry>,
    ) {
        body! {
            let Some(st) = self.state.upgrade() else { return };
            let (grp, menu, pdf_s, bib_s) = (gio::SimpleActionGroup::new(), gio::Menu::new(), gio::Menu::new(), gio::Menu::new());
            macro_rules! mi { ($sec:expr, $id:expr, $lbl:expr, $cb:expr) => {{ add_action(&grp, $id, $cb); $sec.append(Some($lbl), Some(concat!("refrow.", $id))); }}; }
            if let Some(pdf) = e.pdf_path.clone() {
                let k = (!e.key.is_empty()).then(|| e.key.clone());
                mi!(pdf_s, "open-pdf", "_Open PDF", weak_cb!(&st, |s| super::open_pdf(&s, &pdf, k.clone())));
            }
            if e.arxiv.is_some() {
                let ec = e.clone();
                mi!(pdf_s, "download-arxiv", "_Download PDF from arXiv", weak_cb!(self, |p| p.download_arxiv(&ec)));
            }
            let ea = e.clone();
            mi!(pdf_s, "attach-pdf", "_Attach Local PDF…", weak_cb!(self, |p| p.prompt_attach_pdf(&ea)));
            menu.append_section(None, &pdf_s);

            if !e.key.is_empty() {
                let (k, lbl) = (e.key.clone(), format!("Insert \\cite{{{}}}", e.key.replace('_', "__")));
                mi!(bib_s, "insert-cite", &lbl, weak_cb!(&st, |s| { super::cite_in_editor(&s, &k, None); }));
            } else if let (Some(ax), Some(pdf)) = (e.arxiv.clone(), e.pdf_path.clone()) {
                mi!(bib_s, "import-arxiv", "Import Citation from arXiv", weak_cb!(&st, |s| super::import_from_pdf_identifier(&s, &ax, &pdf)));
            }
            if !matches!(e.source, EntrySource::ProjectBib(_)) && (!e.key.is_empty() || !e.title.is_empty()) {
                let ec = e.clone();
                mi!(bib_s, "add-to-project-bib", "Add to Project _.bib", weak_cb!(&st, |s| {
                    let (b, k) = super::entry_to_bibtex(&ec); super::append_bibtex_to_project(&s, &b, &k);
                }));
            }
            let ec = e.clone();
            mi!(bib_s, "copy-bibtex", "_Copy BibTeX", weak_cb!(&st, |s| {
                s.window.clipboard().set_text(&super::entry_to_bibtex(&ec).0); s.toast("Copied BibTeX");
            }));
            menu.append_section(None, &bib_s);

            if let Some(url) = entry_external_url(e) {
                let sec = gio::Menu::new();
                let lbl = match (e.url.is_none(), e.doi.is_some(), e.arxiv.is_some()) {
                    (true, true, _) => "Open _DOI in Browser",
                    (true, false, true) => "Open _arXiv in Browser",
                    _ => "Open _URL in Browser",
                };
                mi!(sec, "open-url", lbl, weak_cb!(&st, |s| open_url(&s, &url)));
                menu.append_section(None, &sec);
            }
            let pop = set! {
                gtk::PopoverMenu::from_model(Some(&menu));
                set_has_arrow(pt.is_none()), set_halign(gtk::Align::Start), insert_action_group("refrow", Some(&grp)), set_parent(anchor)
            };
            if let Some((x, y)) = pt { pop.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1))); }
            pop.connect_closed(|p| p.unparent());
            pop.popup();
        }
    }
}

fn build_ui(panel: &Rc<ReferencesPanel>) -> Rc<PanelUi> {
    body! {
        let store = gio::ListStore::new::<glib::BoxedAnyObject>();
        let sel = set! { gtk::SingleSelection::new(Some(store.clone())); set_autoselect(false), set_can_unselect(true) };
        let list_view = set! { gtk::ListView::new(Some(sel), Some(row_factory(Rc::downgrade(panel)))); set_single_click_activate(true), add_css_class("navigation-sidebar") };
        a11y(&list_view, "Reference Library");
        let scroller = set! { gtk::ScrolledWindow::new(); set_hscrollbar_policy(gtk::PolicyType::Never), set_vexpand(true), set_child(Some(&list_view)) };

        let empty_acts = set! { mk_box(true, 6, &["lemma-refs-empty-actions"], &[]); set_halign(gtk::Align::Center) };
        for (lbl, act, pri) in [("Add Citation…", "win.add-citation", true), ("Open PDF…", "win.pdf-open-reference", false), ("Sync Zotero", "win.zotero-sync", false)] {
            let b = set! { gtk::Button::with_label(lbl); set_action_name(Some(act)), add_css_class("pill") };
            if pri { b.add_css_class("suggested-action"); }
            empty_acts.append(&b);
        }
        let empty = status_page("x-office-document-symbolic", "No References Yet", "Add a .bib file, import from arXiv/DOI, open a PDF, or sync Zotero.", Some(&empty_acts));
        let none = status_page("edit-find-symbolic", "No Matching References", "Try a different search term or filter.", None);
        let stack = set! { gtk::Stack::new(); add_named(&scroller, Some("list")), add_named(&empty, Some("empty")), add_named(&none, Some("none")), set_visible_child_name("empty") };

        let search = set! { gtk::SearchEntry::new(); set_placeholder_text(Some("Search papers, authors, keys…")), set_search_delay(80), set_hexpand(true) };
        a11y(&search, "Search References");
        let menu = mk_menu(&[
            &[("Sync from _Zotero", "win.zotero-sync")],
            &[("Add _.bib Library File…", "refs.add-bib"), ("Add _PDF Folder…", "refs.add-pdf-dir")],
            &[("_Refresh Library", "refs.refresh")],
        ]);
        let more = set! { gtk::MenuButton::new(); set_icon_name("view-more-symbolic"), set_tooltip_text(Some("Library Options")), set_menu_model(Some(&menu)), add_css_class("flat"), set_valign(gtk::Align::Center) };
        a11y(&more, "Library Options");
        let add_b = mk_btn("list-add-symbolic", "Add Citation from arXiv / DOI…", Some("win.add-citation"));
        let opn_b = mk_btn("document-open-symbolic", "Open Reference PDF…", Some("win.pdf-open-reference"));
        let header = mk_box(false, 2, &["lemma-refs-header"], &[search.upcast_ref(), add_b.upcast_ref(), opn_b.upcast_ref(), more.upcast_ref()]);
        let filter_bar = set! { mk_box(false, 0, &["linked", "lemma-refs-filters"], &[]); set_homogeneous(true) };
        let page = mk_box(true, 0, &[], &[header.upcast_ref(), filter_bar.upcast_ref(), stack.upcast_ref()]);

        let grp = gio::SimpleActionGroup::new();
        add_action(&grp, "add-bib", weak_cb!(panel, |p| p.prompt_add_source(false)));
        add_action(&grp, "add-pdf-dir", weak_cb!(panel, |p| p.prompt_add_source(true)));
        add_action(&grp, "refresh", weak_cb!(panel, |p| p.reload()));
        page.insert_action_group("refs", Some(&grp));

        let ui = Rc::new(PanelUi {
            page, stack, search_entry: search, list_view, store,
            entries: RefCell::new(vec![]), filter: RefCell::new(LibraryFilter::All),
            generation: Cell::new(0), downloading: RefCell::new(HashSet::new()),
        });
        let mut first: Option<gtk::ToggleButton> = None;
        for (lbl, al, kind) in [
            ("All", "Show All References", LibraryFilter::All),
            ("PDF", "Show References with PDF", LibraryFilter::WithPdf),
            ("Project", "Show Project References", LibraryFilter::Project),
            ("Zotero", "Show Zotero References", LibraryFilter::Zotero),
        ] {
            let btn = set! { gtk::ToggleButton::with_label(lbl); add_css_class("lemma-refs-filter") };
            a11y(&btn, al);
            if let Some(g) = &first { btn.set_group(Some(g)); } else { btn.set_active(true); first = Some(btn.clone()); }
            btn.connect_toggled(weak_cb!(&ui, |u, b| if b.is_active() { u.filter.replace(kind.clone()); apply_filter(&u); }));
            filter_bar.append(&btn);
        }
        ui.search_entry.connect_search_changed(weak_cb!(&ui, |u, _| apply_filter(&u)));
        let wp = Rc::downgrade(panel);
        ui.search_entry.connect_activate(weak_cb!(&ui, |u, _| {
            if u.store.n_items() > 0 && let Some(p) = wp.upgrade() { p.activate_row(0); }
        }));
        ui.list_view.connect_activate(weak_cb!(panel, |p, _, pos| p.activate_row(pos)));
        ui
    }
}

fn apply_filter(ui: &PanelUi) {
    body! {
        let all = ui.entries.borrow();
        if all.is_empty() { ui.store.remove_all(); return ui.stack.set_visible_child_name("empty"); }
        let items: Vec<_> = library::filter_entries(&all, &ui.search_entry.text(), ui.filter.borrow().clone())
            .into_iter().map(|e| glib::BoxedAnyObject::new(Rc::new(e.clone()))).collect();
        ui.stack.set_visible_child_name(if items.is_empty() { "none" } else { "list" });
        ui.store.splice(0, ui.store.n_items(), &items);
    }
}

fn mk_lbl(cls: &[&str], lines: i32) -> gtk::Label {
    body! {
        let l = set! { gtk::Label::new(None); set_xalign(0.0), set_hexpand(true), set_ellipsize(pango::EllipsizeMode::End) };
        if lines > 1 { let _ = set! { &l; set_wrap(true), set_wrap_mode(pango::WrapMode::WordChar), set_lines(lines) }; }
        cls.iter().for_each(|c| l.add_css_class(c));
        l
    }
}

fn row_factory(panel: Weak<ReferencesPanel>) -> gtk::SignalListItemFactory {
    body! {
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(move |_, obj| {
            let Some(item) = obj.downcast_ref::<gtk::ListItem>() else { return };
            let (title, subtitle) = (mk_lbl(&["lemma-refs-title"], 2), mk_lbl(&["caption", "dim-label"], 1));
            let pdf_btn = mk_btn("x-office-document-symbolic", "Read PDF in Lemma", None);
            let cite_btn = mk_btn("format-indent-more-symbolic", "Insert Citation", None);
            let more_btn = mk_btn("view-more-symbolic", "Reference Actions", None);
            let acts = set! { mk_box(false, 2, &["lemma-refs-actions"], &[pdf_btn.upcast_ref(), cite_btn.upcast_ref(), more_btn.upcast_ref()]); set_valign(gtk::Align::Center) };
            let bot = mk_box(false, 4, &[], &[subtitle.upcast_ref(), acts.upcast_ref()]);
            let row_box = mk_box(true, 2, &["lemma-refs-row"], &[title.upcast_ref(), bot.upcast_ref()]);
            item.set_child(Some(&row_box));

            let bound = Rc::new(BoundRow { entry: RefCell::new(None), title, subtitle, pdf_btn: pdf_btn.clone(), cite_btn: cite_btn.clone() });
            let wire = |btn: &gtk::Button, f: fn(Rc<ReferencesPanel>, &gtk::Button, Rc<LibraryEntry>)| {
                let (wp, wb) = (panel.clone(), Rc::downgrade(&bound));
                btn.connect_clicked(move |b| with_bound(&wp, &wb, |p, e| f(p, b, e)));
            };
            wire(&pdf_btn, |p, _, e| {
                let Some(st) = p.state.upgrade() else { return };
                if let Some(pdf) = &e.pdf_path { super::open_pdf(&st, pdf, (!e.key.is_empty()).then(|| e.key.clone())); }
                else if e.arxiv.is_some() { p.download_arxiv(&e); }
            });
            wire(&cite_btn, |p, _, e| {
                if let Some(st) = p.state.upgrade() && !e.key.is_empty() { super::cite_in_editor(&st, &e.key, None); }
            });
            wire(&more_btn, |p, b, e| p.show_row_menu(b, None, &e));
            let click = set! { gtk::GestureClick::new(); set_button(gtk::gdk::BUTTON_SECONDARY) };
            let (wp, wb) = (panel.clone(), Rc::downgrade(&bound));
            click.connect_pressed(move |g, _, x, y| {
                g.set_state(gtk::EventSequenceState::Claimed);
                if let Some(w) = g.widget() { with_bound(&wp, &wb, |p, e| p.show_row_menu(&w, Some((x, y)), &e)); }
            });
            row_box.add_controller(click);
            // SAFETY: private Rust payload on a newly created ListItem we own.
            unsafe { item.set_data("lemma-ref-row", bound); }
        });
        factory.connect_bind(|_, obj| {
            let Some(item) = obj.downcast_ref::<gtk::ListItem>() else { return };
            let (Some(b), Some(e)) = (bound_row_of(item), item.item().and_then(|i| entry_of(&i))) else { return };
            b.title.set_label(&entry_title(&e));
            let sub = entry_subtitle(&e);
            b.subtitle.set_label(&sub); b.subtitle.set_visible(!sub.is_empty());
            let pdf_cfg = if e.pdf_path.is_some() {
                Some(("x-office-document-symbolic", "Read PDF in Lemma", "Read PDF in Lemma"))
            } else if e.arxiv.is_some() {
                Some(("folder-download-symbolic", "Download arXiv PDF & Read", "Download arXiv PDF and Read"))
            } else { None };
            b.pdf_btn.set_visible(pdf_cfg.is_some());
            if let Some((ic, tip, al)) = pdf_cfg { b.pdf_btn.set_icon_name(ic); b.pdf_btn.set_tooltip_text(Some(tip)); a11y(&b.pdf_btn, al); }
            b.cite_btn.set_visible(!e.key.is_empty());
            if !e.key.is_empty() {
                b.cite_btn.set_tooltip_text(Some(&format!("Insert \\cite{{{}}}", e.key)));
                a11y(&b.cite_btn, &format!("Insert citation for {}", e.key));
            }
            b.entry.replace(Some(e));
        });
        factory.connect_unbind(|_, obj| {
            if let Some(b) = obj.downcast_ref::<gtk::ListItem>().and_then(bound_row_of) { b.entry.replace(None); }
        });
        factory
    }
}

fn entry_title(e: &LibraryEntry) -> String {
    body! {
        if !e.title.trim().is_empty() { e.title.trim().into() }
        else if !e.key.trim().is_empty() { format!("@{}", e.key.trim()) }
        else { e.pdf_path.as_deref().map(display_name).unwrap_or_else(|| "Untitled Reference".into()) }
    }
}

fn entry_subtitle(e: &LibraryEntry) -> String {
    body! {
        let mut ps = Vec::with_capacity(3);
        let aus: Vec<_> = e.author.trim().split(" and ").map(str::trim).filter(|s| !s.is_empty()).collect();
        match aus.as_slice() {
            [] => {}
            [a] => ps.push((*a).into()),
            [a, b] => ps.push(format!("{a} & {b}")),
            [a, ..] => ps.push(format!("{a} et al.")),
        }
        if !e.year.trim().is_empty() { ps.push(e.year.trim().into()); }
        if !e.key.trim().is_empty() { ps.push(format!("@{}", e.key.trim())); }
        if ps.is_empty() && let Some(p) = &e.pdf_path { ps.push(display_name(p)); }
        ps.join(" · ")
    }
}

fn entry_external_url(e: &LibraryEntry) -> Option<String> {
    body! {
        fn ne(o: &Option<String>) -> Option<&str> { o.as_deref().map(str::trim).filter(|s| !s.is_empty()) }
        ne(&e.url).filter(|u| u.starts_with("http://") || u.starts_with("https://")).map(str::to_owned)
            .or_else(|| ne(&e.doi).map(|d| format!("https://doi.org/{d}")))
            .or_else(|| ne(&e.arxiv).map(|a| format!("https://arxiv.org/abs/{a}")))
    }
}
