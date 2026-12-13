//! References / Library sidebar panel: lazy-on-map virtualized reference browser with fuzzy
//! search, quick filters (`All`, `PDF`, `Project`, `Zotero`), one-click PDF opening / arXiv PDF
//! download, `\cite{key}` insertion, Zotero sync, and external `.bib`/PDF-folder management.

use super::library::{self, EntrySource, LibraryEntry, LibraryFilter};
use super::zotero;
use crate::build_ui::install_css_once;
use crate::fsutil::display_name;
use crate::settings::ConfigFile;
use crate::window::WindowState;
use crate::workspace::normalize;
use adw::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::{Rc, Weak};

const CSS: &str = "
.lemma-refs-header { margin: 6px 6px 4px 6px; }
.lemma-refs-filters { margin: 0 6px 4px 6px; }
.lemma-refs-filter {
  padding: 2px 6px;
  min-height: 24px;
  font-size: 12px;
}
.lemma-refs-row { padding: 6px 8px; }
.lemma-refs-title { font-weight: 500; }
.lemma-refs-actions button {
  min-height: 24px;
  min-width: 24px;
  padding: 2px 4px;
}
.lemma-refs-empty-actions { margin-top: 8px; }
";

/// Live row widgets held on each virtualized `gtk::ListItem`.
struct BoundRow {
    entry: RefCell<Option<Rc<LibraryEntry>>>,
    row_box: gtk::Box,
    title: gtk::Label,
    subtitle: gtk::Label,
    pdf_btn: gtk::Button,
    cite_btn: gtk::Button,
    more_btn: gtk::Button,
}

fn entry_of(object: &glib::Object) -> Option<Rc<LibraryEntry>> {
    object
        .downcast_ref::<glib::BoxedAnyObject>()
        .map(|b| b.borrow::<Rc<LibraryEntry>>().clone())
}

fn boxed_entry(entry: &Rc<LibraryEntry>) -> glib::BoxedAnyObject {
    glib::BoxedAnyObject::new(entry.clone())
}

/// The installed References sidebar panel for one window.
pub(crate) struct ReferencesPanel {
    state: Weak<WindowState>,
    page: gtk::Box,
    stack: gtk::Stack,
    search_entry: gtk::SearchEntry,
    list_view: gtk::ListView,
    store: gio::ListStore,
    entries: RefCell<Vec<LibraryEntry>>,
    filter: RefCell<LibraryFilter>,
    /// True until the current project / library state has been loaded into `entries`.
    stale: Cell<bool>,
    /// Incremented on every reload to discard out-of-order async replies.
    generation: Cell<u64>,
    /// arXiv IDs currently being downloaded to avoid duplicate concurrent requests.
    downloading: RefCell<HashSet<String>>,
}

/// Installs the References panel into `slot` and wires its refresh hooks.
pub(crate) fn install(state: &Rc<WindowState>, slot: &adw::Bin) -> Rc<ReferencesPanel> {
    install_css_once("references-panel", CSS);
    let panel = ReferencesPanel::new(state);
    slot.set_child(Some(&panel.page));

    // Refresh when the project root changes.
    let wp = Rc::downgrade(&panel);
    state.connect_root_changed(move |_| {
        if let Some(panel) = wp.upgrade() {
            panel.mark_stale_and_reload_if_mapped();
        }
    });

    // Refresh when config.toml changes (e.g. `[references]` library_bibs / pdf_dirs / zotero_dir).
    let wp = Rc::downgrade(&panel);
    state.connect_config_changed(move |_, file| {
        if file == ConfigFile::Config
            && let Some(panel) = wp.upgrade()
        {
            panel.mark_stale_and_reload_if_mapped();
        }
    });

    // Refresh when library.json or project `.bib` files change via `references` helpers.
    let wp = Rc::downgrade(&panel);
    super::connect_library_changed(state, move || {
        if let Some(panel) = wp.upgrade() {
            panel.mark_stale_and_reload_if_mapped();
        }
    });

    // Refresh automatically whenever a `.bib` file is saved.
    let wp = Rc::downgrade(&panel);
    let saved_hook = crate::saver::connect_saved(move |path, _| {
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("bib"))
            && let Some(panel) = wp.upgrade()
        {
            panel.mark_stale_and_reload_if_mapped();
        }
    });

    // Keep `panel` alive as long as the slot widget lives, and disconnect the global save hook.
    let keep = RefCell::new(Some(panel.clone()));
    let saved_hook = Cell::new(Some(saved_hook));
    slot.connect_destroy(move |_| {
        if let Some(id) = saved_hook.take() {
            crate::saver::disconnect_saved(id);
        }
        keep.take();
    });

    panel
}

impl ReferencesPanel {
    fn new(state: &Rc<WindowState>) -> Rc<Self> {
        Rc::new_cyclic(|weak: &Weak<Self>| {
            let store = gio::ListStore::new::<glib::BoxedAnyObject>();
            let selection = gtk::SingleSelection::builder()
                .model(&store)
                .autoselect(false)
                .can_unselect(true)
                .build();
            let list_view = gtk::ListView::builder()
                .model(&selection)
                .factory(&row_factory(weak.clone()))
                .single_click_activate(true)
                .css_classes(["navigation-sidebar"])
                .build();
            list_view.update_property(&[gtk::accessible::Property::Label("Reference Library")]);
            let scroller = gtk::ScrolledWindow::builder()
                .hscrollbar_policy(gtk::PolicyType::Never)
                .vexpand(true)
                .child(&list_view)
                .build();

            let empty_actions = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .spacing(6)
                .halign(gtk::Align::Center)
                .css_classes(["lemma-refs-empty-actions"])
                .build();
            let empty_add_btn = gtk::Button::builder()
                .label("Add Citation…")
                .action_name("win.add-citation")
                .css_classes(["pill", "suggested-action"])
                .build();
            let empty_open_btn = gtk::Button::builder()
                .label("Open PDF…")
                .action_name("win.pdf-open-reference")
                .css_classes(["pill"])
                .build();
            let empty_sync_btn = gtk::Button::builder()
                .label("Sync Zotero")
                .action_name("win.zotero-sync")
                .css_classes(["pill"])
                .build();
            empty_actions.append(&empty_add_btn);
            empty_actions.append(&empty_open_btn);
            empty_actions.append(&empty_sync_btn);

            let empty = adw::StatusPage::builder()
                .icon_name("x-office-document-symbolic")
                .title("No References Yet")
                .description("Add a .bib file, import from arXiv/DOI, open a PDF, or sync Zotero.")
                .child(&empty_actions)
                .css_classes(["compact"])
                .vexpand(true)
                .build();

            let no_matches = adw::StatusPage::builder()
                .icon_name("edit-find-symbolic")
                .title("No Matching References")
                .description("Try a different search term or filter.")
                .css_classes(["compact"])
                .vexpand(true)
                .build();

            let stack = gtk::Stack::new();
            stack.add_named(&scroller, Some("list"));
            stack.add_named(&empty, Some("empty"));
            stack.add_named(&no_matches, Some("none"));
            stack.set_visible_child_name("empty");

            // Top header bar: search entry + add citation + open PDF + options menu.
            let search_entry = gtk::SearchEntry::builder()
                .placeholder_text("Search papers, authors, keys…")
                .search_delay(80)
                .hexpand(true)
                .build();
            search_entry.update_property(&[gtk::accessible::Property::Label("Search References")]);

            let add_btn = gtk::Button::builder()
                .icon_name("list-add-symbolic")
                .tooltip_text("Add Citation from arXiv / DOI…")
                .action_name("win.add-citation")
                .css_classes(["flat"])
                .valign(gtk::Align::Center)
                .build();
            add_btn.update_property(&[gtk::accessible::Property::Label(
                "Add Citation from arXiv or DOI",
            )]);

            let open_pdf_btn = gtk::Button::builder()
                .icon_name("document-open-symbolic")
                .tooltip_text("Open Reference PDF…")
                .action_name("win.pdf-open-reference")
                .css_classes(["flat"])
                .valign(gtk::Align::Center)
                .build();
            open_pdf_btn.update_property(&[gtk::accessible::Property::Label("Open Reference PDF")]);

            let options_menu = gio::Menu::new();
            let sync_section = gio::Menu::new();
            sync_section.append(Some("Sync from _Zotero"), Some("win.zotero-sync"));
            options_menu.append_section(None, &sync_section);
            let sources_section = gio::Menu::new();
            sources_section.append(Some("Add _.bib Library File…"), Some("refs.add-bib"));
            sources_section.append(Some("Add _PDF Folder…"), Some("refs.add-pdf-dir"));
            options_menu.append_section(None, &sources_section);
            let refresh_section = gio::Menu::new();
            refresh_section.append(Some("_Refresh Library"), Some("refs.refresh"));
            options_menu.append_section(None, &refresh_section);

            let more_btn = gtk::MenuButton::builder()
                .icon_name("view-more-symbolic")
                .tooltip_text("Library Options")
                .menu_model(&options_menu)
                .css_classes(["flat"])
                .valign(gtk::Align::Center)
                .build();
            more_btn.update_property(&[gtk::accessible::Property::Label("Library Options")]);

            let header = gtk::Box::new(gtk::Orientation::Horizontal, 2);
            header.add_css_class("lemma-refs-header");
            header.append(&search_entry);
            header.append(&add_btn);
            header.append(&open_pdf_btn);
            header.append(&more_btn);

            // Filter pill row: All / PDF / Project / Zotero.
            let filter_bar = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .homogeneous(true)
                .css_classes(["linked", "lemma-refs-filters"])
                .build();

            let mk_filter = |label: &str, a11y: &str, active: bool| {
                let btn = gtk::ToggleButton::builder()
                    .label(label)
                    .active(active)
                    .css_classes(["lemma-refs-filter"])
                    .build();
                btn.update_property(&[gtk::accessible::Property::Label(a11y)]);
                btn
            };
            let btn_all = mk_filter("All", "Show All References", true);
            let btn_pdf = mk_filter("PDF", "Show References with PDF", false);
            let btn_project = mk_filter("Project", "Show Project References", false);
            let btn_zotero = mk_filter("Zotero", "Show Zotero References", false);
            btn_pdf.set_group(Some(&btn_all));
            btn_project.set_group(Some(&btn_all));
            btn_zotero.set_group(Some(&btn_all));
            filter_bar.append(&btn_all);
            filter_bar.append(&btn_pdf);
            filter_bar.append(&btn_project);
            filter_bar.append(&btn_zotero);

            let page = gtk::Box::new(gtk::Orientation::Vertical, 0);
            page.append(&header);
            page.append(&filter_bar);
            page.append(&stack);

            // Panel-scoped actions for the header options menu.
            let group = gio::SimpleActionGroup::new();
            let wp = weak.clone();
            let add_bib_action = gio::SimpleAction::new("add-bib", None);
            add_bib_action.connect_activate(move |_, _| {
                if let Some(panel) = wp.upgrade() {
                    panel.prompt_add_bib_file();
                }
            });
            group.add_action(&add_bib_action);

            let wp = weak.clone();
            let add_pdf_dir_action = gio::SimpleAction::new("add-pdf-dir", None);
            add_pdf_dir_action.connect_activate(move |_, _| {
                if let Some(panel) = wp.upgrade() {
                    panel.prompt_add_pdf_folder();
                }
            });
            group.add_action(&add_pdf_dir_action);

            let wp = weak.clone();
            let refresh_action = gio::SimpleAction::new("refresh", None);
            refresh_action.connect_activate(move |_, _| {
                if let Some(panel) = wp.upgrade() {
                    panel.reload();
                }
            });
            group.add_action(&refresh_action);
            page.insert_action_group("refs", Some(&group));

            // Lazy-on-map: perform zero disk I/O until the References tab is shown.
            let wp = weak.clone();
            page.connect_map(move |_| {
                if let Some(panel) = wp.upgrade()
                    && panel.stale.get()
                {
                    panel.reload();
                }
            });

            // Filter pill toggle handlers.
            let wire_filter = |btn: &gtk::ToggleButton, kind: LibraryFilter| {
                let wp = weak.clone();
                btn.connect_toggled(move |b| {
                    if b.is_active()
                        && let Some(panel) = wp.upgrade()
                    {
                        panel.filter.replace(kind.clone());
                        panel.apply_filter();
                    }
                });
            };
            wire_filter(&btn_all, LibraryFilter::All);
            wire_filter(&btn_pdf, LibraryFilter::WithPdf);
            wire_filter(&btn_project, LibraryFilter::Project);
            wire_filter(&btn_zotero, LibraryFilter::Zotero);

            // Search entry handlers.
            let wp = weak.clone();
            search_entry.connect_search_changed(move |_| {
                if let Some(panel) = wp.upgrade() {
                    panel.apply_filter();
                }
            });
            let wp = weak.clone();
            search_entry.connect_activate(move |_| {
                if let Some(panel) = wp.upgrade()
                    && panel.store.n_items() > 0
                {
                    panel.activate_row(0);
                }
            });

            // Row activation (single click or Enter).
            let wp = weak.clone();
            list_view.connect_activate(move |_, pos| {
                if let Some(panel) = wp.upgrade() {
                    panel.activate_row(pos);
                }
            });

            ReferencesPanel {
                state: Rc::downgrade(state),
                page,
                stack,
                search_entry,
                list_view,
                store,
                entries: RefCell::new(Vec::new()),
                filter: RefCell::new(LibraryFilter::All),
                stale: Cell::new(true),
                generation: Cell::new(0),
                downloading: RefCell::new(HashSet::new()),
            }
        })
    }

    /// Focuses the search entry (or list when the search box is empty and rows exist).
    pub(crate) fn focus_primary(&self) {
        if self.search_entry.text().is_empty() && self.store.n_items() > 0 {
            self.list_view.grab_focus();
        } else {
            self.search_entry.grab_focus();
        }
    }

    fn bump_generation(&self) -> u64 {
        let next = self.generation.get().wrapping_add(1);
        self.generation.set(next);
        next
    }

    fn mark_stale_and_reload_if_mapped(self: &Rc<Self>) {
        self.stale.set(true);
        if self.page.is_mapped() {
            self.reload();
        }
    }

    fn reload(self: &Rc<Self>) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let generation = self.bump_generation();
        self.stale.set(false);

        let library_bibs = super::configured_library_bibs(&state);
        let pdf_dirs = super::configured_pdf_dirs(&state);
        let zotero_dir = super::configured_zotero_dir(&state);
        let lib_state = super::library_state_snapshot(&state);
        let wp = Rc::downgrade(self);
        let ws = Rc::downgrade(&state);

        glib::spawn_future_local(async move {
            let Some(state) = ws.upgrade() else {
                return;
            };
            let project_bibs = super::discover_project_bibs(&state).await;
            let entries = gio::spawn_blocking(move || {
                library::build_entries(
                    &project_bibs,
                    &library_bibs,
                    &[],
                    &pdf_dirs,
                    &zotero_dir,
                    &lib_state,
                )
            })
            .await
            .unwrap_or_default();

            let Some(panel) = wp.upgrade() else {
                return;
            };
            if panel.generation.get() != generation {
                return;
            }
            if let Some(state) = panel.state.upgrade() {
                super::set_cached_entries(&state, entries.clone());
            }
            panel.entries.replace(entries);
            panel.apply_filter();
        });
    }

    fn apply_filter(&self) {
        let all = self.entries.borrow();
        if all.is_empty() {
            self.store.remove_all();
            self.stack.set_visible_child_name("empty");
            return;
        }
        let query = self.search_entry.text();
        let filter = self.filter.borrow().clone();
        let matched = library::filter_entries(&all, &query, filter);

        let items: Vec<glib::BoxedAnyObject> = matched
            .into_iter()
            .map(|entry| boxed_entry(&Rc::new(entry.clone())))
            .collect();
        let is_empty = items.is_empty();
        self.store.splice(0, self.store.n_items(), &items);
        self.stack
            .set_visible_child_name(if is_empty { "none" } else { "list" });
    }

    fn activate_row(self: &Rc<Self>, pos: u32) {
        let Some(obj) = self.store.item(pos) else {
            return;
        };
        let Some(entry) = entry_of(&obj) else {
            return;
        };
        let Some(state) = self.state.upgrade() else {
            return;
        };
        if let Some(pdf) = &entry.pdf_path {
            let key = (!entry.key.is_empty()).then(|| entry.key.clone());
            super::open_pdf(&state, pdf, key);
        } else if entry.arxiv.is_some() {
            self.download_and_open_arxiv(&entry);
        } else if !entry.key.is_empty() {
            super::cite_in_editor(&state, &entry.key, None);
        }
    }

    fn download_and_open_arxiv(self: &Rc<Self>, entry: &Rc<LibraryEntry>) {
        let Some(arxiv_id) = entry.arxiv.clone() else {
            return;
        };
        let Some(state) = self.state.upgrade() else {
            return;
        };
        if !self.downloading.borrow_mut().insert(arxiv_id.clone()) {
            state.toast(&format!("Already downloading arXiv:{arxiv_id}…"));
            return;
        }
        state.toast(&format!("Downloading arXiv:{arxiv_id} PDF…"));

        let dest_dir = state
            .paths
            .as_ref()
            .map(|p| p.papers_dir())
            .unwrap_or_else(|| std::env::temp_dir().join("lemma-papers"));
        let attach_key = if !entry.key.is_empty() {
            entry.key.clone()
        } else {
            entry.id.clone()
        };
        let cite_key = (!entry.key.is_empty()).then(|| entry.key.clone());
        let wp = Rc::downgrade(self);
        let ws = Rc::downgrade(&state);
        let id_for_task = arxiv_id.clone();

        glib::spawn_future_local(async move {
            let res =
                gio::spawn_blocking(move || zotero::download_arxiv_pdf(&id_for_task, &dest_dir))
                    .await
                    .unwrap_or_else(|_| Err("Downloading the PDF failed unexpectedly".into()));

            if let Some(panel) = wp.upgrade() {
                panel.downloading.borrow_mut().remove(&arxiv_id);
            }
            let Some(state) = ws.upgrade() else {
                return;
            };
            match res {
                Ok(pdf_path) => {
                    super::attach_pdf_to_key(&state, &attach_key, &pdf_path);
                    super::open_pdf(&state, &pdf_path, cite_key);
                }
                Err(msg) => state.toast(&msg),
            }
        });
    }

    fn prompt_attach_pdf(self: &Rc<Self>, entry: &Rc<LibraryEntry>) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        if state.scripted {
            return;
        }
        let attach_key = if !entry.key.is_empty() {
            entry.key.clone()
        } else {
            entry.id.clone()
        };
        let label = if !entry.key.is_empty() {
            format!("@{}", entry.key)
        } else {
            entry_title(entry)
        };
        glib::spawn_future_local(async move {
            let filters = gio::ListStore::new::<gtk::FileFilter>();
            let pdf_filter = gtk::FileFilter::new();
            pdf_filter.set_name(Some("PDF Documents"));
            pdf_filter.add_pattern("*.pdf");
            pdf_filter.add_pattern("*.PDF");
            let all_filter = gtk::FileFilter::new();
            all_filter.set_name(Some("All Files"));
            all_filter.add_pattern("*");
            filters.append(&pdf_filter);
            filters.append(&all_filter);

            let dialog = gtk::FileDialog::builder()
                .title("Attach Local PDF")
                .accept_label("Attach")
                .modal(true)
                .filters(&filters)
                .default_filter(&pdf_filter)
                .initial_folder(&gio::File::for_path(state.workspace.root().path()))
                .build();

            let Ok(file) = dialog.open_future(Some(&state.window)).await else {
                return;
            };
            let Some(path) = file.path() else {
                state.toast("Only local PDF files can be attached");
                return;
            };
            super::attach_pdf_to_key(&state, &attach_key, &path);
            state.toast(&format!("Attached {} to {label}", display_name(&path)));
        });
    }

    fn prompt_add_bib_file(self: &Rc<Self>) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        if state.scripted {
            return;
        }
        glib::spawn_future_local(async move {
            let filters = gio::ListStore::new::<gtk::FileFilter>();
            let bib_filter = gtk::FileFilter::new();
            bib_filter.set_name(Some("BibTeX Files"));
            bib_filter.add_pattern("*.bib");
            bib_filter.add_pattern("*.BIB");
            let all_filter = gtk::FileFilter::new();
            all_filter.set_name(Some("All Files"));
            all_filter.add_pattern("*");
            filters.append(&bib_filter);
            filters.append(&all_filter);

            let dialog = gtk::FileDialog::builder()
                .title("Add .bib Library File")
                .accept_label("Add")
                .modal(true)
                .filters(&filters)
                .default_filter(&bib_filter)
                .initial_folder(&gio::File::for_path(state.workspace.root().path()))
                .build();

            let Ok(file) = dialog.open_future(Some(&state.window)).await else {
                return;
            };
            let Some(path) = file.path() else {
                state.toast("Only local .bib files can be added");
                return;
            };
            let norm = normalize(&path);
            let name = display_name(&norm);
            let added = super::update_library_state(&state, |lib| {
                if lib.extra_bibs.iter().any(|p| normalize(p) == norm) {
                    false
                } else {
                    lib.extra_bibs.push(norm.clone());
                    true
                }
            });
            if added {
                state.toast(&format!("Added library {name}"));
            } else {
                state.toast(&format!("{name} is already in your library"));
            }
        });
    }

    fn prompt_add_pdf_folder(self: &Rc<Self>) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        if state.scripted {
            return;
        }
        glib::spawn_future_local(async move {
            let dialog = gtk::FileDialog::builder()
                .title("Add PDF Folder")
                .accept_label("Add")
                .modal(true)
                .initial_folder(&gio::File::for_path(state.workspace.root().path()))
                .build();

            let Ok(folder) = dialog.select_folder_future(Some(&state.window)).await else {
                return;
            };
            let Some(path) = folder.path() else {
                state.toast("Only local folders can be added");
                return;
            };
            let norm = normalize(&path);
            let name = display_name(&norm);
            let added = super::update_library_state(&state, |lib| {
                if lib.extra_pdf_dirs.iter().any(|p| normalize(p) == norm) {
                    false
                } else {
                    lib.extra_pdf_dirs.push(norm.clone());
                    true
                }
            });
            if added {
                state.toast(&format!("Added PDF folder {name}"));
            } else {
                state.toast(&format!("{name} is already in your library"));
            }
        });
    }

    fn show_row_menu(
        self: &Rc<Self>,
        anchor: &impl IsA<gtk::Widget>,
        point: Option<(f64, f64)>,
        entry: &Rc<LibraryEntry>,
    ) {
        let Some(state) = self.state.upgrade() else {
            return;
        };

        let group = gio::SimpleActionGroup::new();
        let add_action = |name: &str, f: Box<dyn Fn()>| {
            let action = gio::SimpleAction::new(name, None);
            action.connect_activate(move |_, _| f());
            group.add_action(&action);
        };

        let menu = gio::Menu::new();
        let pdf_section = gio::Menu::new();

        if let Some(pdf) = entry.pdf_path.clone() {
            let ws = Rc::downgrade(&state);
            let key = (!entry.key.is_empty()).then(|| entry.key.clone());
            add_action(
                "open-pdf",
                Box::new(move || {
                    if let Some(state) = ws.upgrade() {
                        super::open_pdf(&state, &pdf, key.clone());
                    }
                }),
            );
            pdf_section.append(Some("_Open PDF"), Some("refrow.open-pdf"));
        }

        if entry.arxiv.is_some() {
            let wp = Rc::downgrade(self);
            let entry_dl = entry.clone();
            add_action(
                "download-arxiv",
                Box::new(move || {
                    if let Some(panel) = wp.upgrade() {
                        panel.download_and_open_arxiv(&entry_dl);
                    }
                }),
            );
            pdf_section.append(
                Some("_Download PDF from arXiv"),
                Some("refrow.download-arxiv"),
            );
        }

        {
            let wp = Rc::downgrade(self);
            let entry_attach = entry.clone();
            add_action(
                "attach-pdf",
                Box::new(move || {
                    if let Some(panel) = wp.upgrade() {
                        panel.prompt_attach_pdf(&entry_attach);
                    }
                }),
            );
            pdf_section.append(Some("_Attach Local PDF…"), Some("refrow.attach-pdf"));
        }
        menu.append_section(None, &pdf_section);

        let bib_section = gio::Menu::new();
        if !entry.key.is_empty() {
            let ws = Rc::downgrade(&state);
            let key = entry.key.clone();
            let escaped = key.replace('_', "__");
            let label = format!("Insert \\cite{{{escaped}}}");
            add_action(
                "insert-cite",
                Box::new(move || {
                    if let Some(state) = ws.upgrade() {
                        super::cite_in_editor(&state, &key, None);
                    }
                }),
            );
            bib_section.append(Some(&label), Some("refrow.insert-cite"));
        } else if let (Some(arxiv), Some(pdf)) = (entry.arxiv.clone(), entry.pdf_path.clone()) {
            let ws = Rc::downgrade(&state);
            add_action(
                "import-arxiv",
                Box::new(move || {
                    if let Some(state) = ws.upgrade() {
                        super::import_from_pdf_identifier(&state, &arxiv, &pdf);
                    }
                }),
            );
            bib_section.append(
                Some("Import Citation from arXiv"),
                Some("refrow.import-arxiv"),
            );
        }

        if !matches!(entry.source, EntrySource::ProjectBib(_))
            && (!entry.key.is_empty() || !entry.title.is_empty())
        {
            let ws = Rc::downgrade(&state);
            let entry_add = entry.clone();
            add_action(
                "add-to-project-bib",
                Box::new(move || {
                    if let Some(state) = ws.upgrade() {
                        let (bibtex, key) = super::entry_to_bibtex(&entry_add);
                        super::append_bibtex_to_project(&state, &bibtex, &key);
                    }
                }),
            );
            bib_section.append(
                Some("Add to Project _.bib"),
                Some("refrow.add-to-project-bib"),
            );
        }

        {
            let ws = Rc::downgrade(&state);
            let entry_copy = entry.clone();
            add_action(
                "copy-bibtex",
                Box::new(move || {
                    if let Some(state) = ws.upgrade() {
                        let (bibtex, _) = super::entry_to_bibtex(&entry_copy);
                        state.window.clipboard().set_text(&bibtex);
                        state.toast("Copied BibTeX");
                    }
                }),
            );
            bib_section.append(Some("_Copy BibTeX"), Some("refrow.copy-bibtex"));
        }
        menu.append_section(None, &bib_section);

        if let Some(url) = entry_external_url(entry) {
            let ws = Rc::downgrade(&state);
            let url_section = gio::Menu::new();
            let label = if entry.doi.is_some() && entry.url.is_none() {
                "Open _DOI in Browser"
            } else if entry.arxiv.is_some() && entry.url.is_none() {
                "Open _arXiv in Browser"
            } else {
                "Open _URL in Browser"
            };
            add_action(
                "open-url",
                Box::new(move || {
                    let Some(state) = ws.upgrade() else {
                        return;
                    };
                    if state.scripted {
                        return;
                    }
                    let weak = Rc::downgrade(&state);
                    gtk::UriLauncher::new(&url).launch(
                        Some(&state.window),
                        None::<&gio::Cancellable>,
                        move |result| {
                            if let (Err(e), Some(state)) = (result, weak.upgrade())
                                && !e.matches(gtk::DialogError::Dismissed)
                            {
                                state.toast(&format!("Could not open URL: {e}"));
                            }
                        },
                    );
                }),
            );
            url_section.append(Some(label), Some("refrow.open-url"));
            menu.append_section(None, &url_section);
        }

        let popover = gtk::PopoverMenu::builder()
            .menu_model(&menu)
            .has_arrow(point.is_none())
            .halign(gtk::Align::Start)
            .build();
        popover.insert_action_group("refrow", Some(&group));
        popover.set_parent(anchor);
        if let Some((x, y)) = point {
            popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        }
        popover.connect_closed(|p| {
            p.unparent();
        });
        popover.popup();
    }
}

fn row_factory(panel: Weak<ReferencesPanel>) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();

    factory.connect_setup(move |_, obj| {
        let Some(item) = obj.downcast_ref::<gtk::ListItem>() else {
            return;
        };

        let title = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .lines(2)
            .ellipsize(pango::EllipsizeMode::End)
            .css_classes(["lemma-refs-title"])
            .build();

        let subtitle = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(pango::EllipsizeMode::End)
            .css_classes(["caption", "dim-label"])
            .build();

        let pdf_btn = gtk::Button::builder()
            .icon_name("x-office-document-symbolic")
            .tooltip_text("Read PDF in Lemma")
            .focus_on_click(false)
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        pdf_btn.update_property(&[gtk::accessible::Property::Label("Read PDF in Lemma")]);

        let cite_btn = gtk::Button::builder()
            .icon_name("format-indent-more-symbolic")
            .tooltip_text("Insert Citation")
            .focus_on_click(false)
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        cite_btn.update_property(&[gtk::accessible::Property::Label("Insert Citation")]);

        let more_btn = gtk::Button::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text("Reference Actions")
            .focus_on_click(false)
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        more_btn.update_property(&[gtk::accessible::Property::Label("Reference Actions")]);

        let actions = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(2)
            .valign(gtk::Align::Center)
            .css_classes(["lemma-refs-actions"])
            .build();
        actions.append(&pdf_btn);
        actions.append(&cite_btn);
        actions.append(&more_btn);

        let bottom = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(4)
            .build();
        bottom.append(&subtitle);
        bottom.append(&actions);

        let row_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .css_classes(["lemma-refs-row"])
            .build();
        row_box.append(&title);
        row_box.append(&bottom);

        item.set_child(Some(&row_box));

        let bound = Rc::new(BoundRow {
            entry: RefCell::new(None),
            row_box: row_box.clone(),
            title,
            subtitle,
            pdf_btn: pdf_btn.clone(),
            cite_btn: cite_btn.clone(),
            more_btn: more_btn.clone(),
        });

        // Primary PDF / arXiv download button.
        let wp = panel.clone();
        let wb = Rc::downgrade(&bound);
        pdf_btn.connect_clicked(move |_| {
            let (Some(panel), Some(bound)) = (wp.upgrade(), wb.upgrade()) else {
                return;
            };
            let Some(entry) = bound.entry.borrow().clone() else {
                return;
            };
            let Some(state) = panel.state.upgrade() else {
                return;
            };
            if let Some(pdf) = &entry.pdf_path {
                let key = (!entry.key.is_empty()).then(|| entry.key.clone());
                super::open_pdf(&state, pdf, key);
            } else if entry.arxiv.is_some() {
                panel.download_and_open_arxiv(&entry);
            }
        });

        // Insert \cite{key} button.
        let wp = panel.clone();
        let wb = Rc::downgrade(&bound);
        cite_btn.connect_clicked(move |_| {
            let (Some(panel), Some(bound)) = (wp.upgrade(), wb.upgrade()) else {
                return;
            };
            let Some(entry) = bound.entry.borrow().clone() else {
                return;
            };
            if let Some(state) = panel.state.upgrade()
                && !entry.key.is_empty()
            {
                super::cite_in_editor(&state, &entry.key, None);
            }
        });

        // Overflow popover menu button.
        let wp = panel.clone();
        let wb = Rc::downgrade(&bound);
        more_btn.connect_clicked(move |btn| {
            let (Some(panel), Some(bound)) = (wp.upgrade(), wb.upgrade()) else {
                return;
            };
            if let Some(entry) = bound.entry.borrow().clone() {
                panel.show_row_menu(btn, None, &entry);
            }
        });

        // Right-click context menu on the row.
        let click = gtk::GestureClick::new();
        click.set_button(gtk::gdk::BUTTON_SECONDARY);
        let wp = panel.clone();
        let wb = Rc::downgrade(&bound);
        click.connect_pressed(move |gesture, _, x, y| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            if let (Some(panel), Some(bound)) = (wp.upgrade(), wb.upgrade())
                && let Some(entry) = bound.entry.borrow().clone()
            {
                panel.show_row_menu(&bound.row_box, Some((x, y)), &entry);
            }
        });
        row_box.add_controller(click);

        // SAFETY: storing a private Rust payload on a newly created ListItem we own.
        unsafe {
            item.set_data("lemma-ref-row", bound);
        }
    });

    factory.connect_bind(move |_, obj| {
        let Some(item) = obj.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(bound) = bound_row_of(item) else {
            return;
        };
        let Some(inner) = item.item() else {
            return;
        };
        let Some(entry) = entry_of(&inner) else {
            return;
        };

        bound.title.set_label(&entry_title(&entry));
        let sub = entry_subtitle(&entry);
        bound.subtitle.set_label(&sub);
        bound.subtitle.set_visible(!sub.is_empty());

        if entry.pdf_path.is_some() {
            bound.pdf_btn.set_visible(true);
            bound.pdf_btn.set_icon_name("x-office-document-symbolic");
            bound.pdf_btn.set_tooltip_text(Some("Read PDF in Lemma"));
            bound
                .pdf_btn
                .update_property(&[gtk::accessible::Property::Label("Read PDF in Lemma")]);
        } else if entry.arxiv.is_some() {
            bound.pdf_btn.set_visible(true);
            bound.pdf_btn.set_icon_name("folder-download-symbolic");
            bound
                .pdf_btn
                .set_tooltip_text(Some("Download arXiv PDF & Read"));
            bound
                .pdf_btn
                .update_property(&[gtk::accessible::Property::Label(
                    "Download arXiv PDF and Read",
                )]);
        } else {
            bound.pdf_btn.set_visible(false);
        }

        if !entry.key.is_empty() {
            let tip = format!("Insert \\cite{{{}}}", entry.key);
            let a11y = format!("Insert citation for {}", entry.key);
            bound.cite_btn.set_visible(true);
            bound.cite_btn.set_tooltip_text(Some(&tip));
            bound
                .cite_btn
                .update_property(&[gtk::accessible::Property::Label(&a11y)]);
        } else {
            bound.cite_btn.set_visible(false);
        }

        bound.more_btn.set_visible(true);
        bound.entry.replace(Some(entry));
    });

    factory.connect_unbind(move |_, obj| {
        let Some(item) = obj.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        if let Some(bound) = bound_row_of(item) {
            bound.entry.replace(None);
        }
    });

    factory
}

fn bound_row_of(item: &gtk::ListItem) -> Option<Rc<BoundRow>> {
    // SAFETY: only written with `Rc<BoundRow>` under `"lemma-ref-row"` in `setup`.
    unsafe {
        item.data::<Rc<BoundRow>>("lemma-ref-row")
            .map(|ptr| ptr.as_ref().clone())
    }
}

fn entry_title(entry: &LibraryEntry) -> String {
    let t = entry.title.trim();
    if !t.is_empty() {
        return t.to_owned();
    }
    let k = entry.key.trim();
    if !k.is_empty() {
        return format!("@{k}");
    }
    if let Some(pdf) = &entry.pdf_path {
        return display_name(pdf);
    }
    "Untitled Reference".to_owned()
}

fn entry_subtitle(entry: &LibraryEntry) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(3);
    let author = concise_author(&entry.author);
    if !author.is_empty() {
        parts.push(author);
    }
    let year = entry.year.trim();
    if !year.is_empty() {
        parts.push(year.to_owned());
    }
    let key = entry.key.trim();
    if !key.is_empty() {
        parts.push(format!("@{key}"));
    }
    if parts.is_empty()
        && let Some(pdf) = &entry.pdf_path
    {
        parts.push(display_name(pdf));
    }
    parts.join(" · ")
}

fn concise_author(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let authors: Vec<&str> = trimmed
        .split(" and ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    match authors.as_slice() {
        [] => String::new(),
        [only] => (*only).to_owned(),
        [first, second] => format!("{first} & {second}"),
        [first, ..] => format!("{first} et al."),
    }
}

fn entry_external_url(entry: &LibraryEntry) -> Option<String> {
    if let Some(url) = entry
        .url
        .as_deref()
        .map(str::trim)
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
    {
        return Some(url.to_owned());
    }
    if let Some(doi) = entry
        .doi
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
    {
        return Some(format!("https://doi.org/{doi}"));
    }
    if let Some(arxiv) = entry
        .arxiv
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty())
    {
        return Some(format!("https://arxiv.org/abs/{arxiv}"));
    }
    None
}
