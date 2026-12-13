//! Project Files sidebar tab (`window::PAGE_FILES`): lazy-on-map virtualized file tree with
//! async directory expansion, quick filter, hidden/build-file toggle, active/dirty indicators,
//! and right-click file actions.

use crate::app::{self, ShortcutGroup};
use crate::build_ui::install_css_once;
use crate::file_commands;
use crate::fsutil::display_name;
use crate::window::{PAGE_FILES, WindowState};
use adw::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

const CSS: &str = "
.lemma-files-header { margin: 6px 6px 2px 6px; }
.lemma-files-row { padding: 2px 4px; }
.lemma-files-active { font-weight: 600; color: var(--accent-color); }
.lemma-files-dirty { font-weight: 700; color: var(--accent-color); }
.lemma-files-main {
  font-size: 10px;
  font-weight: 600;
  padding: 1px 5px;
  border-radius: 999px;
  background-color: color-mix(in srgb, var(--accent-bg-color) 16%, transparent);
  color: var(--accent-color);
}
";

/// Maximum number of files collected for the flat filter index so opening a huge directory
/// (such as `$HOME`) never stalls background I/O or exhausts memory.
const MAX_FILTER_FILES: usize = 5_000;
const MAX_FILTER_DIRS: usize = 1_000;

/// Common build/auxiliary directory names hidden unless "Show Hidden & Build Files" is on.
const HIDDEN_DIRS: &[&str] = &["build", "out", "target", "node_modules", "auto"];

/// Common TeX auxiliary/build artifact extensions hidden unless "Show Hidden & Build Files" is on.
const BUILD_EXTENSIONS: &[&str] = &[
    "aux",
    "bbl",
    "bcf",
    "blg",
    "dvi",
    "fdb_latexmk",
    "fls",
    "idx",
    "ilg",
    "ind",
    "lof",
    "log",
    "lot",
    "nav",
    "out",
    "ps",
    "snm",
    "toc",
    "vrb",
    "xdv",
];

/// Data backing a single row in the tree or flat filter list.
struct FileNode {
    path: PathBuf,
    name: String,
    /// Relative parent directory shown as a dim subtitle in filter results (`None` in tree view).
    subtitle: Option<String>,
    is_dir: bool,
    children: RefCell<Option<gio::ListStore>>,
    loaded: Cell<bool>,
    loading: Cell<bool>,
}

impl FileNode {
    fn new(path: PathBuf, name: String, is_dir: bool, subtitle: Option<String>) -> Rc<Self> {
        Rc::new(Self {
            path,
            name,
            subtitle,
            is_dir,
            children: RefCell::new(None),
            loaded: Cell::new(false),
            loading: Cell::new(false),
        })
    }

    fn boxed(self: &Rc<Self>) -> glib::BoxedAnyObject {
        glib::BoxedAnyObject::new(self.clone())
    }
}

fn node_of(object: &glib::Object) -> Option<Rc<FileNode>> {
    object
        .downcast_ref::<glib::BoxedAnyObject>()
        .map(|b| b.borrow::<Rc<FileNode>>().clone())
}

struct Indicators {
    active: Option<PathBuf>,
    main_root: Option<PathBuf>,
    dirty: HashSet<PathBuf>,
    errors: HashSet<PathBuf>,
    reviews: HashSet<PathBuf>,
}

/// Live widgets of a bound `ListView` item, tracked so active/dirty/main/error/review badges
/// update in O(visible).
struct BoundRow {
    node: RefCell<Option<Rc<FileNode>>>,
    tree_row: RefCell<Option<(gtk::TreeListRow, glib::SignalHandlerId)>>,
    expander: Option<gtk::TreeExpander>,
    row_box: gtk::Box,
    icon: gtk::Image,
    label: gtk::Label,
    subtitle: Option<gtk::Label>,
    main_badge: gtk::Label,
    error_dot: gtk::Image,
    review_dot: gtk::Image,
    dirty: gtk::Label,
}

impl BoundRow {
    fn sync_indicators(&self, ind: &Indicators) {
        let node = self.node.borrow();
        let Some(node) = node.as_deref() else {
            self.label.remove_css_class("lemma-files-active");
            self.main_badge.set_visible(false);
            self.error_dot.set_visible(false);
            self.review_dot.set_visible(false);
            self.dirty.set_visible(false);
            return;
        };
        let is_active = !node.is_dir && ind.active.as_deref() == Some(node.path.as_path());
        if is_active {
            self.label.add_css_class("lemma-files-active");
        } else {
            self.label.remove_css_class("lemma-files-active");
        }
        let is_main = !node.is_dir && ind.main_root.as_deref() == Some(node.path.as_path());
        self.main_badge.set_visible(is_main);
        self.error_dot
            .set_visible(!node.is_dir && ind.errors.contains(&node.path));
        self.review_dot
            .set_visible(!node.is_dir && ind.reviews.contains(&node.path));
        self.dirty
            .set_visible(!node.is_dir && ind.dirty.contains(&node.path));
    }
}

struct DirEntryData {
    path: PathBuf,
    name: String,
    is_dir: bool,
}

struct Panel {
    state: Weak<WindowState>,
    page: gtk::Box,
    stack: gtk::Stack,
    search_entry: gtk::SearchEntry,
    root_store: gio::ListStore,
    tree_model: gtk::TreeListModel,
    tree_selection: gtk::SingleSelection,
    tree_view: gtk::ListView,
    results_store: gio::ListStore,
    show_hidden: Cell<bool>,
    /// True until the current root has been loaded into `root_store`.
    stale: Cell<bool>,
    /// File path waiting to be expanded & selected once root/folders finish loading.
    pending_reveal: RefCell<Option<PathBuf>>,
    /// Incremented on every root change / refresh / show-hidden toggle to ignore stale async replies.
    generation: Cell<u64>,
    /// Cached project files for flat filtering, cleared on refresh / root change / hidden toggle.
    filter_cache: RefCell<Option<(PathBuf, bool, Vec<PathBuf>)>>,
    filter_loading: Cell<bool>,
    /// Currently bound row widgets (tree + results) for O(visible) active/dirty updates.
    bound_rows: RefCell<Vec<Rc<BoundRow>>>,
}

/// Called once per window; populates `state.sidebar.files` and installs `win.show-files`.
pub fn install(state: &Rc<WindowState>) {
    install_css_once("files-panel", CSS);
    let panel = Panel::new(state);
    state.sidebar.files.set_child(Some(&panel.page));

    let action = gio::SimpleAction::new("show-files", None);
    let weak_state = Rc::downgrade(state);
    let weak_panel = Rc::downgrade(&panel);
    action.connect_activate(move |_, _| {
        if let Some(state) = weak_state.upgrade() {
            state.sidebar.show_page(PAGE_FILES);
            if let Some(panel) = weak_panel.upgrade() {
                if panel.search_entry.text().is_empty() {
                    panel.tree_view.grab_focus();
                } else {
                    panel.search_entry.grab_focus();
                }
            }
        }
    });
    state.window.add_action(&action);
    app::describe_action(
        "win.show-files",
        "Show Project Files",
        ShortcutGroup::Navigation,
        None,
    );
    // `<Control><Shift>e` belongs to `win.change-environment` (`editor/envtools.rs`);
    // Shift+F9 pairs naturally with F9 (`win.toggle-sidebar`) and stays collision-free.
    app::set_default_accels(state, &[("win.show-files", &["<Shift>F9"])]);

    let reveal_action = gio::SimpleAction::new("reveal-in-files", None);
    let weak_panel = Rc::downgrade(&panel);
    reveal_action.connect_activate(move |_, _| {
        if let Some(panel) = weak_panel.upgrade() {
            panel.reveal_active_file();
        }
    });
    state.window.add_action(&reveal_action);
    app::describe_action(
        "win.reveal-in-files",
        "Reveal Active File in Files",
        ShortcutGroup::Navigation,
        None,
    );

    // Refresh when the project root moves.
    let weak_panel = Rc::downgrade(&panel);
    state.connect_root_changed(move |_| {
        if let Some(panel) = weak_panel.upgrade() {
            panel.on_root_changed();
        }
    });

    // Keep Main badge, error dots and review dots current after builds and review changes.
    if let Some(build) = state.build.get() {
        let weak_panel = Rc::downgrade(&panel);
        build.connect_finished(move |_| {
            if let Some(panel) = weak_panel.upgrade() {
                panel.refresh_indicators();
            }
        });
    }
    let weak_panel = Rc::downgrade(&panel);
    state.banner.connect_revealed_notify(move |_| {
        if let Some(panel) = weak_panel.upgrade() {
            panel.refresh_indicators();
        }
    });

    // Keep active-tab and dirty indicators synced.
    let weak_panel = Rc::downgrade(&panel);
    state.tab_view.connect_selected_page_notify(move |_| {
        if let Some(panel) = weak_panel.upgrade() {
            panel.refresh_indicators();
        }
    });
    let weak_panel = Rc::downgrade(&panel);
    let weak_state = Rc::downgrade(state);
    state.tab_view.connect_page_attached(move |_, page, _| {
        if let (Some(panel), Some(state)) = (weak_panel.upgrade(), weak_state.upgrade()) {
            let child = page.child();
            if let Some(editor) = state
                .editors()
                .into_iter()
                .find(|e| e.widget().upcast_ref::<gtk::Widget>() == &child)
            {
                let wp = Rc::downgrade(&panel);
                editor.buffer().connect_modified_changed(move |_| {
                    if let Some(panel) = wp.upgrade() {
                        panel.refresh_indicators();
                    }
                });
            }
            panel.refresh_indicators();
        }
    });
    let weak_panel = Rc::downgrade(&panel);
    state.tab_view.connect_page_detached(move |_, _, _| {
        if let Some(panel) = weak_panel.upgrade() {
            panel.refresh_indicators();
        }
    });

    // Keep `panel` alive as long as the page widget lives.
    let keep = RefCell::new(Some(panel));
    state.sidebar.files.connect_destroy(move |_| {
        keep.take();
    });
}

impl Panel {
    fn new(state: &Rc<WindowState>) -> Rc<Self> {
        Rc::new_cyclic(|weak: &Weak<Self>| {
            let root_store = gio::ListStore::new::<glib::BoxedAnyObject>();
            let tree_model = gtk::TreeListModel::new(root_store.clone(), false, false, |object| {
                let node = node_of(object)?;
                if !node.is_dir {
                    return None;
                }
                let store = node
                    .children
                    .borrow_mut()
                    .get_or_insert_with(gio::ListStore::new::<glib::BoxedAnyObject>)
                    .clone();
                Some(store.upcast())
            });
            let tree_selection = gtk::SingleSelection::builder()
                .model(&tree_model)
                .autoselect(false)
                .can_unselect(true)
                .build();
            let tree_view = gtk::ListView::builder()
                .model(&tree_selection)
                .factory(&row_factory(weak.clone(), true))
                .single_click_activate(true)
                .css_classes(["navigation-sidebar"])
                .build();
            tree_view.update_property(&[gtk::accessible::Property::Label("Project Files")]);
            let tree_scroller = gtk::ScrolledWindow::builder()
                .hscrollbar_policy(gtk::PolicyType::Never)
                .vexpand(true)
                .child(&tree_view)
                .build();

            let results_store = gio::ListStore::new::<glib::BoxedAnyObject>();
            let results_selection = gtk::SingleSelection::builder()
                .model(&results_store)
                .autoselect(true)
                .build();
            let results_view = gtk::ListView::builder()
                .model(&results_selection)
                .factory(&row_factory(weak.clone(), false))
                .single_click_activate(true)
                .css_classes(["navigation-sidebar"])
                .build();
            results_view
                .update_property(&[gtk::accessible::Property::Label("Matching Project Files")]);
            let results_scroller = gtk::ScrolledWindow::builder()
                .hscrollbar_policy(gtk::PolicyType::Never)
                .vexpand(true)
                .child(&results_view)
                .build();

            let empty = adw::StatusPage::builder()
                .icon_name("folder-symbolic")
                .title("Empty Folder")
                .description("Files in the project folder appear here.")
                .css_classes(["compact"])
                .vexpand(true)
                .build();
            let no_matches = adw::StatusPage::builder()
                .icon_name("edit-find-symbolic")
                .title("No Matches")
                .description("No project file matches the filter.")
                .css_classes(["compact"])
                .vexpand(true)
                .build();

            let stack = gtk::Stack::new();
            stack.add_named(&tree_scroller, Some("tree"));
            stack.add_named(&empty, Some("empty"));
            stack.add_named(&results_scroller, Some("results"));
            stack.add_named(&no_matches, Some("none"));
            stack.set_visible_child_name("tree");

            let search_entry = gtk::SearchEntry::builder()
                .placeholder_text("Filter Files")
                .search_delay(80)
                .hexpand(true)
                .build();
            search_entry
                .update_property(&[gtk::accessible::Property::Label("Filter Project Files")]);

            let reveal_btn = gtk::Button::builder()
                .icon_name("find-location-symbolic")
                .tooltip_text("Reveal Active File")
                .action_name("win.reveal-in-files")
                .css_classes(["flat"])
                .valign(gtk::Align::Center)
                .build();
            reveal_btn.update_property(&[gtk::accessible::Property::Label("Reveal Active File")]);

            let hidden_toggle = gtk::ToggleButton::builder()
                .icon_name("view-reveal-symbolic")
                .tooltip_text("Show Hidden & Build Files")
                .css_classes(["flat"])
                .valign(gtk::Align::Center)
                .build();
            hidden_toggle.update_property(&[gtk::accessible::Property::Label(
                "Show Hidden and Build Files",
            )]);

            let refresh_btn = gtk::Button::builder()
                .icon_name("view-refresh-symbolic")
                .tooltip_text("Refresh Files")
                .css_classes(["flat"])
                .valign(gtk::Align::Center)
                .build();
            refresh_btn
                .update_property(&[gtk::accessible::Property::Label("Refresh Project Files")]);

            let header = gtk::Box::new(gtk::Orientation::Horizontal, 4);
            header.add_css_class("lemma-files-header");
            header.append(&search_entry);
            header.append(&reveal_btn);
            header.append(&hidden_toggle);
            header.append(&refresh_btn);

            let page = gtk::Box::new(gtk::Orientation::Vertical, 0);
            page.append(&header);
            page.append(&stack);

            // Lazy-on-map: do not touch the filesystem until the Files tab is actually shown.
            let wp = weak.clone();
            page.connect_map(move |_| {
                if let Some(panel) = wp.upgrade() {
                    if panel.stale.get() {
                        panel.reload_root(false);
                    } else {
                        panel.refresh_indicators();
                    }
                }
            });

            // Tree activation: toggle folder expand or open file.
            let wp = weak.clone();
            tree_view.connect_activate(move |_, pos| {
                if let Some(panel) = wp.upgrade() {
                    panel.activate_tree_row(pos);
                }
            });

            // Filter result activation: open file.
            let wp = weak.clone();
            results_view.connect_activate(move |_, pos| {
                if let Some(panel) = wp.upgrade() {
                    panel.activate_result_row(pos);
                }
            });

            // Filter search entry.
            let wp = weak.clone();
            search_entry.connect_search_changed(move |_| {
                if let Some(panel) = wp.upgrade() {
                    panel.apply_filter();
                }
            });
            let wp = weak.clone();
            search_entry.connect_activate(move |_| {
                if let Some(panel) = wp.upgrade()
                    && !panel.search_entry.text().trim().is_empty()
                    && panel.results_store.n_items() > 0
                {
                    panel.activate_result_row(0);
                }
            });

            // Show hidden & build files toggle.
            let wp = weak.clone();
            hidden_toggle.connect_toggled(move |btn| {
                if let Some(panel) = wp.upgrade() {
                    panel.show_hidden.set(btn.is_active());
                    panel.filter_cache.replace(None);
                    panel.reload_root(true);
                    if !panel.search_entry.text().trim().is_empty() {
                        panel.apply_filter();
                    }
                }
            });

            // Refresh button.
            let wp = weak.clone();
            refresh_btn.connect_clicked(move |_| {
                if let Some(panel) = wp.upgrade() {
                    panel.filter_cache.replace(None);
                    panel.reload_root(true);
                    if !panel.search_entry.text().trim().is_empty() {
                        panel.apply_filter();
                    }
                }
            });

            Panel {
                state: Rc::downgrade(state),
                page,
                stack,
                search_entry,
                root_store,
                tree_model,
                tree_selection,
                tree_view,
                results_store,
                show_hidden: Cell::new(false),
                stale: Cell::new(true),
                pending_reveal: RefCell::new(None),
                generation: Cell::new(0),
                filter_cache: RefCell::new(None),
                filter_loading: Cell::new(false),
                bound_rows: RefCell::new(Vec::new()),
            }
        })
    }

    fn bump_generation(&self) -> u64 {
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        generation
    }

    fn on_root_changed(self: &Rc<Self>) {
        self.filter_cache.replace(None);
        self.filter_loading.set(false);
        self.results_store.remove_all();
        self.root_store.remove_all();
        self.stale.set(true);
        if self.page.is_mapped() {
            self.reload_root(false);
            if !self.search_entry.text().trim().is_empty() {
                self.apply_filter();
            }
        }
    }

    /// Collects currently expanded directory paths so an explicit refresh can re-expand them.
    fn expanded_paths(&self) -> HashSet<PathBuf> {
        let mut out = HashSet::new();
        for i in 0..self.tree_model.n_items() {
            let Some(row) = self.tree_model.row(i) else {
                continue;
            };
            if row.is_expanded()
                && let Some(item) = row.item()
                && let Some(node) = node_of(&item)
                && node.is_dir
            {
                out.insert(node.path.clone());
            }
        }
        out
    }

    fn reload_root(self: &Rc<Self>, preserve_expanded: bool) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let expanded = if preserve_expanded {
            self.expanded_paths()
        } else {
            HashSet::new()
        };
        let root = state.workspace.root().path().to_path_buf();
        let outdir = state.config.build.outdir.clone();
        let show_hidden = self.show_hidden.get();
        let generation = self.bump_generation();
        self.stale.set(false);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let root_for_task = root.clone();
            let entries = gio::spawn_blocking(move || {
                read_dir_entries(&root_for_task, &root_for_task, &outdir, show_hidden)
            })
            .await
            .unwrap_or_default();
            let Some(panel) = weak.upgrade() else {
                return;
            };
            if panel.generation.get() != generation {
                return;
            }
            let items: Vec<glib::BoxedAnyObject> = entries
                .into_iter()
                .map(|e| FileNode::new(e.path, e.name, e.is_dir, None).boxed())
                .collect();
            let empty = items.is_empty();
            panel
                .root_store
                .splice(0, panel.root_store.n_items(), &items);
            if panel.search_entry.text().trim().is_empty() {
                panel
                    .stack
                    .set_visible_child_name(if empty { "empty" } else { "tree" });
            }
            if !expanded.is_empty() {
                for i in 0..panel.tree_model.n_items() {
                    if let Some(row) = panel.tree_model.row(i)
                        && let Some(item) = row.item()
                        && let Some(node) = node_of(&item)
                        && node.is_dir
                        && expanded.contains(&node.path)
                    {
                        row.set_expanded(true);
                        panel.ensure_children_loaded(&node);
                    }
                }
            }
            panel.refresh_indicators();
            panel.advance_reveal();
        });
    }

    /// Reveals the active document in the Files tree, expanding ancestor directories as needed.
    fn reveal_active_file(self: &Rc<Self>) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let Some(active_path) = state
            .active_editor()
            .map(|e| e.document().path().to_path_buf())
        else {
            state.toast("No active file to reveal");
            return;
        };
        let root = state.workspace.root().path().to_path_buf();
        if active_path.strip_prefix(&root).is_err() {
            state.toast("Active file is outside the project folder");
            return;
        }
        state.sidebar.show_page(PAGE_FILES);
        if !self.search_entry.text().is_empty() {
            self.search_entry.set_text("");
        }
        self.pending_reveal.replace(Some(active_path));
        if self.stale.get() {
            self.reload_root(false);
        } else {
            self.advance_reveal();
        }
    }

    /// Steps through expanding ancestor directories for `pending_reveal` until the target file
    /// row is visible, then selects and scrolls to it.
    fn advance_reveal(self: &Rc<Self>) {
        let Some(target) = self.pending_reveal.borrow().clone() else {
            return;
        };
        for i in 0..self.tree_model.n_items() {
            let Some(row) = self.tree_model.row(i) else {
                continue;
            };
            let Some(item) = row.item() else {
                continue;
            };
            let Some(node) = node_of(&item) else {
                continue;
            };
            if node.path == target {
                self.pending_reveal.replace(None);
                self.tree_selection.set_selected(i);
                self.tree_view.scroll_to(
                    i,
                    gtk::ListScrollFlags::FOCUS | gtk::ListScrollFlags::SELECT,
                    None,
                );
                return;
            }
            if node.is_dir && target.starts_with(&node.path) {
                if !row.is_expanded() {
                    row.set_expanded(true);
                }
                if !node.loaded.get() {
                    self.ensure_children_loaded(&node);
                    return;
                }
            }
        }
        // Target not present (e.g. hidden while Show Hidden is off): clear pending reveal.
        self.pending_reveal.replace(None);
    }

    fn ensure_children_loaded(self: &Rc<Self>, node: &Rc<FileNode>) {
        if !node.is_dir || node.loaded.get() || node.loading.get() {
            return;
        }
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let root = state.workspace.root().path().to_path_buf();
        let outdir = state.config.build.outdir.clone();
        let show_hidden = self.show_hidden.get();
        let dir = node.path.clone();
        let generation = self.generation.get();
        node.loading.set(true);
        let weak_panel = Rc::downgrade(self);
        let weak_node = Rc::downgrade(node);
        glib::spawn_future_local(async move {
            let entries =
                gio::spawn_blocking(move || read_dir_entries(&dir, &root, &outdir, show_hidden))
                    .await
                    .unwrap_or_default();
            let (Some(panel), Some(node)) = (weak_panel.upgrade(), weak_node.upgrade()) else {
                return;
            };
            node.loading.set(false);
            if panel.generation.get() != generation {
                return;
            }
            node.loaded.set(true);
            let store = node
                .children
                .borrow_mut()
                .get_or_insert_with(gio::ListStore::new::<glib::BoxedAnyObject>)
                .clone();
            let items: Vec<glib::BoxedAnyObject> = entries
                .into_iter()
                .map(|e| FileNode::new(e.path, e.name, e.is_dir, None).boxed())
                .collect();
            store.splice(0, store.n_items(), &items);
            panel.refresh_indicators();
            panel.advance_reveal();
        });
    }

    fn activate_tree_row(self: &Rc<Self>, pos: u32) {
        let Some(row) = self.tree_model.row(pos) else {
            return;
        };
        let Some(item) = row.item() else {
            return;
        };
        let Some(node) = node_of(&item) else {
            return;
        };
        if node.is_dir {
            let expand = !row.is_expanded();
            row.set_expanded(expand);
            if expand {
                self.ensure_children_loaded(&node);
            }
        } else {
            self.open_path(node.path.clone());
        }
    }

    fn activate_result_row(self: &Rc<Self>, pos: u32) {
        let Some(item) = self.results_store.item(pos) else {
            return;
        };
        let Some(node) = node_of(&item) else {
            return;
        };
        self.open_path(node.path.clone());
    }

    fn open_path(&self, path: PathBuf) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        state.sidebar.dismiss_overlay();
        glib::spawn_future_local(async move {
            if let Err(e) = state.open_file(&path).await {
                state.toast(&e);
            }
        });
    }

    fn apply_filter(self: &Rc<Self>) {
        let query = self.search_entry.text().trim().to_lowercase();
        if query.is_empty() {
            let empty = self.root_store.n_items() == 0;
            self.stack
                .set_visible_child_name(if empty { "empty" } else { "tree" });
            return;
        }
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let root = state.workspace.root().path().to_path_buf();
        let show_hidden = self.show_hidden.get();

        if let Some((cached_root, cached_hidden, files)) = self.filter_cache.borrow().as_ref()
            && *cached_root == root
            && *cached_hidden == show_hidden
        {
            self.populate_filter_results(&root, files, &query);
            return;
        }

        if self.filter_loading.replace(true) {
            return;
        }
        let outdir = state.config.build.outdir.clone();
        let generation = self.generation.get();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let root_for_task = root.clone();
            let files =
                gio::spawn_blocking(move || walk_files(&root_for_task, &outdir, show_hidden))
                    .await
                    .unwrap_or_default();
            let Some(panel) = weak.upgrade() else {
                return;
            };
            panel.filter_loading.set(false);
            if panel.generation.get() != generation {
                return;
            }
            panel
                .filter_cache
                .replace(Some((root.clone(), show_hidden, files)));
            let query = panel.search_entry.text().trim().to_lowercase();
            if !query.is_empty()
                && let Some((_, _, files)) = panel.filter_cache.borrow().as_ref()
            {
                panel.populate_filter_results(&root, files, &query);
            }
        });
    }

    fn populate_filter_results(&self, root: &Path, files: &[PathBuf], query: &str) {
        let terms: Vec<&str> = query.split_whitespace().collect();
        let mut matches: Vec<(u8, String, PathBuf)> = Vec::new();
        for path in files {
            let rel = path.strip_prefix(root).unwrap_or(path);
            let rel_str = rel.to_string_lossy();
            let rel_lower = rel_str.to_lowercase();
            if !terms.iter().all(|t| rel_lower.contains(t)) {
                continue;
            }
            let name_lower = display_name(path).to_lowercase();
            let rank = if name_lower.starts_with(query) {
                0
            } else if name_lower.contains(query) {
                1
            } else {
                2
            };
            matches.push((rank, rel_str.into_owned(), path.clone()));
        }
        matches.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let items: Vec<glib::BoxedAnyObject> = matches
            .into_iter()
            .take(500)
            .map(|(_, rel, path)| {
                let name = display_name(&path);
                let subtitle = Path::new(&rel)
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(|p| p.display().to_string());
                FileNode::new(path, name, false, subtitle).boxed()
            })
            .collect();
        let empty = items.is_empty();
        self.results_store
            .splice(0, self.results_store.n_items(), &items);
        self.stack
            .set_visible_child_name(if empty { "none" } else { "results" });
        self.refresh_indicators();
    }

    fn collect_indicators(&self) -> Indicators {
        let Some(state) = self.state.upgrade() else {
            return Indicators {
                active: None,
                main_root: None,
                dirty: HashSet::new(),
                errors: HashSet::new(),
                reviews: HashSet::new(),
            };
        };
        let active = state
            .active_editor()
            .map(|e| e.document().path().to_path_buf());
        let main_root = state.build.get().and_then(|b| b.root());
        let mut dirty = HashSet::new();
        let mut reviews = HashSet::new();
        for doc in state.workspace.documents() {
            if doc.is_dirty() {
                dirty.insert(doc.path().to_path_buf());
            }
            if doc.review.borrow().as_ref().is_some_and(|r| !r.is_clean()) {
                reviews.insert(doc.path().to_path_buf());
            }
        }
        let errors = state
            .build
            .get()
            .map(|b| {
                b.diagnostics()
                    .problems()
                    .into_iter()
                    .filter(|p| p.severity == lemma_core::Severity::Error)
                    .map(|p| p.path)
                    .collect()
            })
            .unwrap_or_default();
        Indicators {
            active,
            main_root,
            dirty,
            errors,
            reviews,
        }
    }

    fn refresh_indicators(&self) {
        let ind = self.collect_indicators();
        for row in self.bound_rows.borrow().iter() {
            row.sync_indicators(&ind);
        }
    }

    fn show_context_menu(
        self: &Rc<Self>,
        anchor: &gtk::Box,
        x: f64,
        y: f64,
        node: &Rc<FileNode>,
        tree_row: Option<gtk::TreeListRow>,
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

        let wp = Rc::downgrade(self);
        let node_open = node.clone();
        let row_open = tree_row.clone();
        add_action(
            "open",
            Box::new(move || {
                let Some(panel) = wp.upgrade() else {
                    return;
                };
                if node_open.is_dir {
                    if let Some(row) = &row_open {
                        let expand = !row.is_expanded();
                        row.set_expanded(expand);
                        if expand {
                            panel.ensure_children_loaded(&node_open);
                        }
                    }
                } else {
                    panel.open_path(node_open.path.clone());
                }
            }),
        );

        let ws = Rc::downgrade(&state);
        let folder = if node.is_dir {
            node.path.clone()
        } else {
            node.path.parent().map_or_else(
                || state.workspace.root().path().to_path_buf(),
                Path::to_path_buf,
            )
        };
        add_action(
            "new-file-here",
            Box::new(move || {
                if let Some(state) = ws.upgrade() {
                    file_commands::new_file_in_folder(&state, folder.clone());
                }
            }),
        );

        let ws = Rc::downgrade(&state);
        let path_copy = node.path.clone();
        add_action(
            "copy-relative-path",
            Box::new(move || {
                let Some(state) = ws.upgrade() else {
                    return;
                };
                let root = state.workspace.root();
                let relative = root
                    .relative(&path_copy)
                    .unwrap_or(&path_copy)
                    .display()
                    .to_string();
                drop(root);
                state.window.clipboard().set_text(&relative);
                state.toast(&format!("Copied “{relative}”"));
            }),
        );

        let ws = Rc::downgrade(&state);
        let path_show = node.path.clone();
        add_action(
            "show-in-file-manager",
            Box::new(move || {
                let Some(state) = ws.upgrade() else {
                    return;
                };
                if state.scripted {
                    return;
                }
                let path = path_show.clone();
                let window = state.window.clone();
                let state = state.clone();
                glib::spawn_future_local(async move {
                    if let Err(e) = show_in_file_manager(&path, window.upcast_ref()).await {
                        state.toast(&format!("Could not open file manager: {e}"));
                    }
                });
            }),
        );

        let input_cmd = (!node.is_dir)
            .then(|| tex_input_command(state.workspace.root().path(), &node.path))
            .flatten();
        if let Some(cmd) = input_cmd.clone() {
            let ws = Rc::downgrade(&state);
            add_action(
                "copy-input",
                Box::new(move || {
                    if let Some(state) = ws.upgrade() {
                        state.window.clipboard().set_text(&cmd);
                        state.toast(&format!("Copied “{cmd}”"));
                    }
                }),
            );
        }

        let menu = gio::Menu::new();
        let primary = gio::Menu::new();
        primary.append(Some("_Open"), Some("filetree.open"));
        primary.append(Some("_New File Here…"), Some("filetree.new-file-here"));
        menu.append_section(None, &primary);
        let util = gio::Menu::new();
        if input_cmd.is_some() {
            util.append(Some("Copy \\input{…}"), Some("filetree.copy-input"));
        }
        util.append(
            Some("Copy Relative _Path"),
            Some("filetree.copy-relative-path"),
        );
        util.append(
            Some("Show in _File Manager"),
            Some("filetree.show-in-file-manager"),
        );
        menu.append_section(None, &util);

        let popover = gtk::PopoverMenu::builder()
            .menu_model(&menu)
            .has_arrow(false)
            .halign(gtk::Align::Start)
            .build();
        popover.insert_action_group("filetree", Some(&group));
        popover.set_parent(anchor);
        popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        popover.connect_closed(|p| {
            p.unparent();
        });
        popover.popup();
    }
}

fn row_factory(panel: Weak<Panel>, is_tree: bool) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();

    let panel_setup = panel.clone();
    factory.connect_setup(move |_, obj| {
        let Some(item) = obj.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let icon = gtk::Image::builder().pixel_size(16).build();
        let label = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        let main_badge = gtk::Label::builder()
            .label("Main")
            .visible(false)
            .valign(gtk::Align::Center)
            .css_classes(["lemma-files-main"])
            .build();
        let error_dot = gtk::Image::builder()
            .icon_name("dialog-error-symbolic")
            .pixel_size(12)
            .visible(false)
            .tooltip_text("Build errors")
            .css_classes(["error"])
            .build();
        let review_dot = gtk::Image::builder()
            .icon_name("document-edit-symbolic")
            .pixel_size(12)
            .visible(false)
            .tooltip_text("Pending agent changes")
            .css_classes(["accent"])
            .build();
        let dirty = gtk::Label::builder()
            .label("•")
            .visible(false)
            .css_classes(["lemma-files-dirty"])
            .build();
        let row_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .css_classes(["lemma-files-row"])
            .build();
        row_box.append(&icon);

        let subtitle = if is_tree {
            row_box.append(&label);
            None
        } else {
            let sub = gtk::Label::builder()
                .xalign(0.0)
                .ellipsize(pango::EllipsizeMode::Middle)
                .css_classes(["caption", "dim-label"])
                .visible(false)
                .build();
            let text_box = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .spacing(1)
                .hexpand(true)
                .build();
            text_box.append(&label);
            text_box.append(&sub);
            row_box.append(&text_box);
            Some(sub)
        };
        row_box.append(&main_badge);
        row_box.append(&error_dot);
        row_box.append(&review_dot);
        row_box.append(&dirty);

        let expander = if is_tree {
            let exp = gtk::TreeExpander::new();
            exp.set_child(Some(&row_box));
            item.set_child(Some(&exp));
            Some(exp)
        } else {
            item.set_child(Some(&row_box));
            None
        };

        let bound = Rc::new(BoundRow {
            node: RefCell::new(None),
            tree_row: RefCell::new(None),
            expander,
            row_box: row_box.clone(),
            icon,
            label,
            subtitle,
            main_badge,
            error_dot,
            review_dot,
            dirty,
        });

        let click = gtk::GestureClick::new();
        click.set_button(gtk::gdk::BUTTON_SECONDARY);
        let wp = panel_setup.clone();
        let bound_weak = Rc::downgrade(&bound);
        click.connect_pressed(move |gesture, _, x, y| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            if let (Some(panel), Some(bound)) = (wp.upgrade(), bound_weak.upgrade())
                && let Some(node) = bound.node.borrow().clone()
            {
                let tree_row = bound.tree_row.borrow().as_ref().map(|(r, _)| r.clone());
                panel.show_context_menu(&bound.row_box, x, y, &node, tree_row);
            }
        });
        row_box.add_controller(click);

        // SAFETY: storing a private Rust payload on a newly created ListItem we own.
        unsafe {
            item.set_data("lemma-bound-row", bound);
        }
    });

    let panel_bind = panel.clone();
    factory.connect_bind(move |_, obj| {
        let Some(item) = obj.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(bound) = bound_row_of(item) else {
            return;
        };
        let (node, tree_row) = if is_tree {
            let Some(tree_row) = item.item().and_downcast::<gtk::TreeListRow>() else {
                return;
            };
            let Some(inner) = tree_row.item() else {
                return;
            };
            let Some(node) = node_of(&inner) else {
                return;
            };
            (node, Some(tree_row))
        } else {
            let Some(inner) = item.item() else {
                return;
            };
            let Some(node) = node_of(&inner) else {
                return;
            };
            (node, None)
        };

        bound.label.set_text(&node.name);
        if let Some(sub) = &bound.subtitle {
            match &node.subtitle {
                Some(text) => {
                    sub.set_text(text);
                    sub.set_visible(true);
                }
                None => sub.set_visible(false),
            }
        }
        let expanded = tree_row.as_ref().is_some_and(|r| r.is_expanded());
        bound
            .icon
            .set_icon_name(Some(icon_for_node(&node, expanded)));
        bound
            .row_box
            .set_tooltip_text(Some(&node.path.display().to_string()));
        bound.node.replace(Some(node.clone()));

        if let (Some(expander), Some(tree_row)) = (&bound.expander, tree_row) {
            expander.set_list_row(Some(&tree_row));
            let wp = panel_bind.clone();
            let node_for_expand = node.clone();
            let icon_for_expand = bound.icon.clone();
            let id = tree_row.connect_expanded_notify(move |row| {
                let expanded = row.is_expanded();
                icon_for_expand.set_icon_name(Some(icon_for_node(&node_for_expand, expanded)));
                if expanded && let Some(panel) = wp.upgrade() {
                    panel.ensure_children_loaded(&node_for_expand);
                }
            });
            bound.tree_row.replace(Some((tree_row, id)));
        }

        if let Some(panel) = panel_bind.upgrade() {
            let ind = panel.collect_indicators();
            bound.sync_indicators(&ind);
            let mut rows = panel.bound_rows.borrow_mut();
            if !rows.iter().any(|r| Rc::ptr_eq(r, &bound)) {
                rows.push(bound);
            }
        }
    });

    let panel_unbind = panel;
    factory.connect_unbind(move |_, obj| {
        let Some(item) = obj.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(bound) = bound_row_of(item) else {
            return;
        };
        if let Some((row, id)) = bound.tree_row.take() {
            row.disconnect(id);
        }
        if let Some(expander) = &bound.expander {
            expander.set_list_row(None);
        }
        bound.node.replace(None);
        if let Some(panel) = panel_unbind.upgrade() {
            panel
                .bound_rows
                .borrow_mut()
                .retain(|r| !Rc::ptr_eq(r, &bound));
        }
    });

    factory
}

fn bound_row_of(item: &gtk::ListItem) -> Option<Rc<BoundRow>> {
    // SAFETY: only written with `Rc<BoundRow>` under `"lemma-bound-row"` in `setup`.
    unsafe {
        item.data::<Rc<BoundRow>>("lemma-bound-row")
            .map(|ptr| ptr.as_ref().clone())
    }
}

fn icon_for_node(node: &FileNode, expanded: bool) -> &'static str {
    if node.is_dir {
        return if expanded {
            "folder-open-symbolic"
        } else {
            "folder-symbolic"
        };
    }
    match node
        .path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("pdf") => "x-office-document-symbolic",
        Some("png" | "jpg" | "jpeg" | "gif" | "svg" | "webp" | "eps") => "image-x-generic-symbolic",
        _ => "text-x-generic-symbolic",
    }
}

/// True when `name` / `path` should be hidden by default (`show_hidden == false`).
fn is_hidden_entry(path: &Path, name: &str, is_dir: bool, root: &Path, outdir: &str) -> bool {
    if name.starts_with('.') {
        return true;
    }
    if is_dir {
        if !outdir.is_empty() && path == root.join(outdir) {
            return true;
        }
        if HIDDEN_DIRS.iter().any(|d| d.eq_ignore_ascii_case(name)) || name.starts_with("_minted-")
        {
            return true;
        }
        return false;
    }
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".synctex.gz") || lower.ends_with(".run.xml") {
        return true;
    }
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| BUILD_EXTENSIONS.iter().any(|b| b.eq_ignore_ascii_case(ext)))
}

/// Reads and sorts immediate children of `dir` (directories first, then files, case-insensitive).
fn read_dir_entries(dir: &Path, root: &Path, outdir: &str, show_hidden: bool) -> Vec<DirEntryData> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let is_dir = if ft.is_symlink() {
            std::fs::metadata(&path).is_ok_and(|m| m.is_dir())
        } else {
            ft.is_dir()
        };
        if !show_hidden && is_hidden_entry(&path, &name, is_dir, root, outdir) {
            continue;
        }
        out.push(DirEntryData { path, name, is_dir });
    }
    out.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            })
            .then_with(|| a.name.cmp(&b.name))
    });
    out
}

/// Walks project files breadth-first for the flat filter index, bounded so large roots stay fast.
fn walk_files(root: &Path, outdir: &str, show_hidden: bool) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut queue = std::collections::VecDeque::from([root.to_path_buf()]);
    let mut dirs_seen = 0usize;
    while let Some(dir) = queue.pop_front() {
        if dirs_seen >= MAX_FILTER_DIRS {
            break;
        }
        dirs_seen += 1;
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            // Do not follow symlinks while walking for filter so cycles cannot loop forever.
            if ft.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            let is_dir = ft.is_dir();
            if !show_hidden && is_hidden_entry(&path, &name, is_dir, root, outdir) {
                continue;
            }
            if is_dir {
                queue.push_back(path);
            } else if ft.is_file() {
                files.push(path);
                if files.len() >= MAX_FILTER_FILES {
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
    let launcher = gtk::FileLauncher::new(Some(&gio::File::for_path(path)));
    if path.is_dir() {
        launcher.launch_future(Some(parent)).await
    } else {
        launcher.open_containing_folder_future(Some(parent)).await
    }
}

/// Formats a `\input{...}` command for a `.tex` file relative to `root` (using forward slashes
/// and omitting the `.tex` suffix); `None` for non-`.tex` files.
fn tex_input_command(root: &Path, path: &Path) -> Option<String> {
    let is_tex = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("tex"));
    if !is_tex {
        return None;
    }
    let rel = path.strip_prefix(root).unwrap_or(path);
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    let stem = rel_str
        .strip_suffix(".tex")
        .or_else(|| rel_str.strip_suffix(".TEX"))
        .unwrap_or(&rel_str);
    Some(format!("\\input{{{stem}}}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tex_input_command_strips_extension_and_uses_relative_path() {
        let root = Path::new("/proj");
        assert_eq!(
            tex_input_command(root, Path::new("/proj/chapters/intro.tex")).as_deref(),
            Some("\\input{chapters/intro}")
        );
        assert_eq!(
            tex_input_command(root, Path::new("/proj/macros.tex")).as_deref(),
            Some("\\input{macros}")
        );
        assert_eq!(tex_input_command(root, Path::new("/proj/refs.bib")), None);
    }

    #[test]
    fn hides_dotfiles_build_dirs_and_aux_artifacts_by_default() {
        let root = Path::new("/proj");
        assert!(is_hidden_entry(
            Path::new("/proj/.git"),
            ".git",
            true,
            root,
            ".build"
        ));
        assert!(is_hidden_entry(
            Path::new("/proj/out_custom"),
            "out_custom",
            true,
            root,
            "out_custom"
        ));
        assert!(is_hidden_entry(
            Path::new("/proj/build"),
            "build",
            true,
            root,
            ".build"
        ));
        assert!(is_hidden_entry(
            Path::new("/proj/main.aux"),
            "main.aux",
            false,
            root,
            ".build"
        ));
        assert!(is_hidden_entry(
            Path::new("/proj/main.synctex.gz"),
            "main.synctex.gz",
            false,
            root,
            ".build"
        ));
        assert!(!is_hidden_entry(
            Path::new("/proj/chapters"),
            "chapters",
            true,
            root,
            ".build"
        ));
        assert!(!is_hidden_entry(
            Path::new("/proj/main.tex"),
            "main.tex",
            false,
            root,
            ".build"
        ));
        assert!(!is_hidden_entry(
            Path::new("/proj/main.pdf"),
            "main.pdf",
            false,
            root,
            ".build"
        ));
    }

    #[test]
    fn read_dir_entries_sorts_dirs_before_files_and_respects_show_hidden() {
        let dir = crate::fsutil::private_temp_dir("lemma-files-panel-").unwrap();
        std::fs::create_dir_all(dir.join("chapters")).unwrap();
        std::fs::create_dir_all(dir.join(".build")).unwrap();
        std::fs::write(dir.join("z.tex"), "").unwrap();
        std::fs::write(dir.join("A.tex"), "").unwrap();
        std::fs::write(dir.join("main.aux"), "").unwrap();
        std::fs::write(dir.join(".hidden"), "").unwrap();

        let visible: Vec<String> = read_dir_entries(&dir, &dir, ".build", false)
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(visible, vec!["chapters", "A.tex", "z.tex"]);

        let all: Vec<String> = read_dir_entries(&dir, &dir, ".build", true)
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(
            all,
            vec![
                ".build", "chapters", ".hidden", "A.tex", "main.aux", "z.tex"
            ]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
