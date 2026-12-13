//! Multi-PDF tab bar and per-tab state manager for the PDF pane.
//!
//! All PDF tabs share the single [`super::pdf_view::PdfView`] and [`lemma_pdf::PdfHandle`]
//! without extra worker threads or page caches. When only the single build PDF is open, the tab
//! strip stays hidden so single-document LaTeX editing looks identical to before.

use super::pdf_view::Fit;
use super::portal::PinnedSpec;
use crate::build_ui::install_css_once;
use adw::prelude::*;
use gtk::graphene;
use lemma_pdf::Anchor;
use std::cell::RefCell;
use std::path::{Component, Path, PathBuf};
use std::rc::{Rc, Weak};

const CSS: &str = "
.lemma-pdf-tabs {
  min-height: 30px;
  padding: 2px 4px 0 4px;
  border-bottom: 1px solid var(--border-color);
  background-color: var(--window-bg-color);
}
.lemma-pdf-tabs-list {
  padding: 0;
}
.lemma-pdf-tab {
  min-height: 28px;
  border-radius: 6px 6px 0 0;
  border-bottom: 2px solid transparent;
  padding: 0 2px;
  transition: background-color 120ms ease, border-color 120ms ease;
}
.lemma-pdf-tab:hover {
  background-color: alpha(currentColor, 0.06);
}
.lemma-pdf-tab.active {
  background-color: color-mix(in srgb, var(--accent-bg-color) 14%, var(--window-bg-color));
  border-bottom-color: var(--accent-color);
}
.lemma-pdf-tab.active .lemma-pdf-tab-title {
  font-weight: 600;
}
.lemma-pdf-tab-main {
  min-height: 24px;
  min-width: 0;
  padding: 0 6px;
  font-size: 0.85em;
}
.lemma-pdf-tab-main:hover,
.lemma-pdf-tab-main:active {
  background: none;
}
.lemma-pdf-tab-icon {
  opacity: 0.78;
}
.lemma-pdf-tab-dot {
  min-width: 6px;
  min-height: 6px;
  border-radius: 999px;
  background-color: var(--accent-color);
  margin-left: 2px;
}
.lemma-pdf-tab-close {
  min-height: 20px;
  min-width: 20px;
  padding: 2px;
  border-radius: 999px;
  opacity: 0.65;
}
.lemma-pdf-tab-close:hover {
  opacity: 1.0;
}
.lemma-pdf-tabs-add {
  min-height: 24px;
  min-width: 24px;
  padding: 2px;
  margin-left: 2px;
  margin-bottom: 2px;
}
";

/// Per-tab persisted PDF viewer state.
#[derive(Clone, Debug)]
pub struct PdfTabState {
    pub id: u64,
    pub path: PathBuf,
    pub title: String,
    pub is_build: bool,
    pub bib_key: Option<String>,
    pub anchor: Option<Anchor>,
    pub zoom: f64,
    pub fit: Fit,
    pub dark: Option<bool>,
    pub trim_margins: bool,
    pub back: Vec<Anchor>,
    pub forward: Vec<Anchor>,
    pub pinned: Vec<PinnedSpec>,
    pub has_update: bool,
}

impl PdfTabState {
    fn new(id: u64, path: PathBuf, title: String, is_build: bool, bib_key: Option<String>) -> Self {
        Self {
            id,
            path,
            title,
            is_build,
            bib_key,
            anchor: None,
            zoom: 1.0,
            fit: Fit::default(),
            dark: None,
            trim_margins: false,
            back: Vec::new(),
            forward: Vec::new(),
            pinned: Vec::new(),
            has_update: false,
        }
    }
}

/// Callbacks triggered by user interactions on the [`PdfTabs`] strip.
pub struct TabCallbacks {
    /// Fired when the user clicks a tab to switch to it.
    pub on_select: Rc<dyn Fn(u64)>,
    /// Fired when the user clicks a tab's close button or middle-clicks a reference tab.
    pub on_close: Rc<dyn Fn(u64)>,
    /// Fired when the user clicks the `+` ("Open Reference PDF…") button.
    pub on_open_new: Rc<dyn Fn()>,
}

/// Pure, widget-free tab state manager (unit-tested without requiring GTK initialization).
#[derive(Debug)]
struct TabStore {
    tabs: Vec<PdfTabState>,
    active_id: Option<u64>,
    next_id: u64,
}

impl Default for TabStore {
    fn default() -> Self {
        Self {
            tabs: Vec::new(),
            active_id: None,
            next_id: 1,
        }
    }
}

impl TabStore {
    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = id.wrapping_add(1).max(1);
        id
    }

    /// Returns `true` when the tab strip should be visible (hidden when empty or when only a
    /// single build tab is open).
    fn should_show_bar(&self) -> bool {
        !(self.tabs.is_empty() || (self.tabs.len() == 1 && self.tabs[0].is_build))
    }

    fn ensure_build_tab(&mut self, path: &Path) -> (u64, bool) {
        let title = build_tab_title(path);
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.is_build) {
            let id = tab.id;
            tab.path = path.to_path_buf();
            tab.title = title;
            if self.active_id.is_none() || self.active_id == Some(id) {
                self.active_id = Some(id);
                tab.has_update = false;
                (id, true)
            } else {
                tab.has_update = true;
                (id, false)
            }
        } else {
            let id = self.alloc_id();
            let mut tab = PdfTabState::new(id, path.to_path_buf(), title, true, None);
            let activate = self.active_id.is_none();
            if activate {
                self.active_id = Some(id);
            } else {
                tab.has_update = true;
            }
            self.tabs.insert(0, tab);
            (id, activate)
        }
    }

    fn open_reference(&mut self, path: &Path, bib_key: Option<String>) -> (u64, bool) {
        let target_norm = normalize_path(path);
        if let Some(existing) = self
            .tabs
            .iter_mut()
            .find(|t| normalize_path(&t.path) == target_norm)
        {
            if existing.bib_key.is_none() && bib_key.is_some() {
                existing.bib_key = bib_key;
            }
            existing.has_update = false;
            let id = existing.id;
            self.active_id = Some(id);
            return (id, false);
        }

        let id = self.alloc_id();
        let title = reference_tab_title(path);
        let tab = PdfTabState::new(id, path.to_path_buf(), title, false, bib_key);
        self.tabs.push(tab);
        self.active_id = Some(id);
        (id, true)
    }

    fn select(&mut self, id: u64) -> Option<PdfTabState> {
        let tab = self.tabs.iter_mut().find(|t| t.id == id)?;
        self.active_id = Some(id);
        tab.has_update = false;
        Some(tab.clone())
    }

    fn close(&mut self, id: u64) -> Option<u64> {
        let Some(pos) = self.tabs.iter().position(|t| t.id == id) else {
            return self.active_id;
        };
        self.tabs.remove(pos);
        if self.active_id == Some(id) {
            let next_pos = if pos > 0 {
                Some(pos - 1)
            } else if !self.tabs.is_empty() {
                Some(0)
            } else {
                None
            };
            self.active_id = next_pos.map(|i| {
                self.tabs[i].has_update = false;
                self.tabs[i].id
            });
        }
        self.active_id
    }

    fn active(&self) -> Option<PdfTabState> {
        let id = self.active_id?;
        self.tabs.iter().find(|t| t.id == id).cloned()
    }

    fn build_tab_id(&self) -> Option<u64> {
        self.tabs.iter().find(|t| t.is_build).map(|t| t.id)
    }

    fn update_active_state(&mut self, f: impl FnOnce(&mut PdfTabState)) {
        let Some(id) = self.active_id else {
            return;
        };
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) {
            f(tab);
        }
    }

    fn set_active_bib_key(&mut self, key: Option<String>) -> bool {
        let Some(id) = self.active_id else {
            return false;
        };
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) {
            tab.bib_key = key;
            true
        } else {
            false
        }
    }
}

struct TabWidget {
    id: u64,
    pill: gtk::Box,
    title_label: gtk::Label,
    update_dot: Option<gtk::Box>,
}

/// Slim multi-PDF tab bar & per-tab state manager for the PDF pane.
pub struct PdfTabs {
    self_weak: Weak<Self>,
    callbacks: TabCallbacks,
    root: gtk::Box,
    scroller: gtk::ScrolledWindow,
    tabs_box: gtk::Box,
    store: RefCell<TabStore>,
    widgets: RefCell<Vec<TabWidget>>,
}

impl PdfTabs {
    /// Creates a new [`PdfTabs`] strip (initially empty and hidden).
    pub fn new(callbacks: TabCallbacks) -> Rc<Self> {
        install_css_once("pdf-tabs", CSS);

        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(0)
            .visible(false)
            .css_classes(["lemma-pdf-tabs"])
            .build();

        let tabs_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(2)
            .css_classes(["lemma-pdf-tabs-list"])
            .build();

        let scroller = gtk::ScrolledWindow::builder()
            .hexpand(true)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .propagate_natural_height(true)
            .child(&tabs_box)
            .css_classes(["lemma-pdf-tabs-scroller"])
            .build();

        let add_button = gtk::Button::builder()
            .icon_name("list-add-symbolic")
            .valign(gtk::Align::Center)
            .css_classes(["flat", "lemma-pdf-tabs-add"])
            .tooltip_text("Open Reference PDF…")
            .build();
        add_button.update_property(&[gtk::accessible::Property::Label("Open Reference PDF")]);

        root.append(&scroller);
        root.append(&add_button);

        Rc::new_cyclic(|weak: &Weak<Self>| {
            let weak_add = weak.clone();
            add_button.connect_clicked(move |_| {
                if let Some(tabs) = weak_add.upgrade() {
                    (tabs.callbacks.on_open_new)();
                }
            });

            Self {
                self_weak: weak.clone(),
                callbacks,
                root,
                scroller,
                tabs_box,
                store: RefCell::new(TabStore::default()),
                widgets: RefCell::new(Vec::new()),
            }
        })
    }

    /// Returns the outer tab strip widget (auto-hidden when empty or when only the single build
    /// tab is open).
    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    /// Ensures the build PDF tab exists at index 0 with updated `path` and basename title.
    ///
    /// Returns `(tab_id, was_active)`:
    /// - If no tab was active yet, activates the build tab and returns `(id, true)`.
    /// - If the build tab was already active, returns `(id, true)`.
    /// - If a reference PDF tab is currently active, marks `has_update = true` on the build tab
    ///   without stealing focus and returns `(id, false)`.
    pub fn ensure_build_tab(&self, path: &Path) -> (u64, bool) {
        let result = self.store.borrow_mut().ensure_build_tab(path);
        self.rebuild_ui();
        result
    }

    /// Opens `path` as a reference PDF tab (deduplicating by normalized path) and makes it active.
    ///
    /// Returns `(tab_id, created)` where `created` is `false` when switching to an already open
    /// tab and `true` when a new tab was added.
    pub fn open_reference(&self, path: &Path, bib_key: Option<String>) -> (u64, bool) {
        let result = self.store.borrow_mut().open_reference(path, bib_key);
        self.rebuild_ui();
        self.scroll_tab_into_view(result.0);
        result
    }

    /// Switches the active tab to `id`, clears its `has_update` indicator, updates `.active`
    /// styling in place, and returns its cloned state (or `None` if `id` is not found).
    pub fn select(&self, id: u64) -> Option<PdfTabState> {
        let state = self.store.borrow_mut().select(id)?;
        self.sync_active_visuals();
        self.scroll_tab_into_view(id);
        Some(state)
    }

    /// Removes tab `id`. If it was active, selects the previous/adjacent tab (clearing its
    /// `has_update` indicator). Returns the resulting active tab ID, or `None` if no tabs remain.
    pub fn close(&self, id: u64) -> Option<u64> {
        let next = self.store.borrow_mut().close(id);
        self.rebuild_ui();
        if let Some(active_id) = next {
            self.scroll_tab_into_view(active_id);
        }
        next
    }

    /// Returns a snapshot of the currently active tab's state.
    pub fn active(&self) -> Option<PdfTabState> {
        self.store.borrow().active()
    }

    /// Returns the ID of the currently active tab.
    pub fn active_id(&self) -> Option<u64> {
        self.store.borrow().active_id
    }

    /// Returns the ID of the build PDF tab, if one exists.
    pub fn build_tab_id(&self) -> Option<u64> {
        self.store.borrow().build_tab_id()
    }

    /// Mutates the currently active tab's persisted state (if any).
    pub fn update_active_state(&self, f: impl FnOnce(&mut PdfTabState)) {
        self.store.borrow_mut().update_active_state(f);
    }

    /// Updates `bib_key` on the currently active tab and refreshes its tooltip.
    pub fn set_active_bib_key(&self, key: Option<String>) {
        if self.store.borrow_mut().set_active_bib_key(key) {
            self.sync_active_visuals();
        }
    }

    /// Returns cloned states for all open tabs in display order.
    pub fn all_tabs(&self) -> Vec<PdfTabState> {
        self.store.borrow().tabs.clone()
    }

    /// Returns the total number of open tabs.
    pub fn len(&self) -> usize {
        self.store.borrow().tabs.len()
    }

    /// Returns `true` when no tabs are open.
    pub fn is_empty(&self) -> bool {
        self.store.borrow().tabs.is_empty()
    }

    // ----- internal UI synchronization -----

    fn rebuild_ui(&self) {
        let (tabs, active_id, visible) = {
            let store = self.store.borrow();
            (store.tabs.clone(), store.active_id, store.should_show_bar())
        };

        {
            let mut widgets = self.widgets.borrow_mut();
            for item in widgets.drain(..) {
                self.tabs_box.remove(&item.pill);
            }
            for tab in &tabs {
                let item = self.build_tab_widget(tab, active_id == Some(tab.id));
                self.tabs_box.append(&item.pill);
                widgets.push(item);
            }
        }

        self.root.set_visible(visible);
    }

    /// Updates active CSS classes, tooltips, titles, and update-dot visibility in place without
    /// destroying widgets during a click signal.
    fn sync_active_visuals(&self) {
        let (tabs, active_id, visible) = {
            let store = self.store.borrow();
            (store.tabs.clone(), store.active_id, store.should_show_bar())
        };

        let widgets = self.widgets.borrow();
        if widgets.len() != tabs.len() {
            drop(widgets);
            self.rebuild_ui();
            return;
        }
        for (item, tab) in widgets.iter().zip(tabs.iter()) {
            if item.id != tab.id {
                drop(widgets);
                self.rebuild_ui();
                return;
            }
            if active_id == Some(tab.id) {
                item.pill.add_css_class("active");
            } else {
                item.pill.remove_css_class("active");
            }
            item.title_label.set_text(&tab.title);
            let tip = tab_tooltip(tab);
            item.pill.set_tooltip_text(Some(&tip));
            if let Some(dot) = &item.update_dot {
                dot.set_visible(tab.has_update);
            }
        }

        self.root.set_visible(visible);
    }

    fn build_tab_widget(&self, tab: &PdfTabState, is_active: bool) -> TabWidget {
        let tab_id = tab.id;
        let tip = tab_tooltip(tab);

        let pill = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(2)
            .valign(gtk::Align::Fill)
            .tooltip_text(&tip)
            .css_classes(["lemma-pdf-tab"])
            .build();
        if is_active {
            pill.add_css_class("active");
        }

        // Main clickable tab button: optional build icon + title + optional update dot.
        let main_content = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(5)
            .valign(gtk::Align::Center)
            .build();

        if tab.is_build {
            let icon = gtk::Image::builder()
                .icon_name("x-office-document-symbolic")
                .pixel_size(14)
                .css_classes(["lemma-pdf-tab-icon"])
                .build();
            main_content.append(&icon);
        }

        let title_label = gtk::Label::builder()
            .label(&tab.title)
            .ellipsize(pango::EllipsizeMode::End)
            .max_width_chars(24)
            .xalign(0.0)
            .css_classes(["lemma-pdf-tab-title"])
            .build();
        main_content.append(&title_label);

        let update_dot = if tab.is_build {
            let dot = gtk::Box::builder()
                .width_request(6)
                .height_request(6)
                .valign(gtk::Align::Center)
                .visible(tab.has_update)
                .css_classes(["lemma-pdf-tab-dot"])
                .build();
            main_content.append(&dot);
            Some(dot)
        } else {
            None
        };

        let main_button = gtk::Button::builder()
            .child(&main_content)
            .css_classes(["flat", "lemma-pdf-tab-main"])
            .build();
        main_button.update_property(&[gtk::accessible::Property::Label(&tab.title)]);
        {
            let weak = self.self_weak.clone();
            main_button.connect_clicked(move |_| {
                if let Some(tabs) = weak.upgrade()
                    && tabs.active_id() != Some(tab_id)
                {
                    (tabs.callbacks.on_select)(tab_id);
                }
            });
        }
        pill.append(&main_button);

        // Reference tabs get a close button and middle-click to close.
        if !tab.is_build {
            let close_button = gtk::Button::builder()
                .icon_name("window-close-symbolic")
                .valign(gtk::Align::Center)
                .css_classes(["flat", "lemma-pdf-tab-close"])
                .tooltip_text("Close tab")
                .build();
            close_button.update_property(&[gtk::accessible::Property::Label(&format!(
                "Close {}",
                tab.title
            ))]);
            {
                let weak = self.self_weak.clone();
                close_button.connect_clicked(move |_| {
                    if let Some(tabs) = weak.upgrade() {
                        (tabs.callbacks.on_close)(tab_id);
                    }
                });
            }
            pill.append(&close_button);

            let middle = gtk::GestureClick::builder().button(2).build();
            middle.set_propagation_phase(gtk::PropagationPhase::Capture);
            let weak = self.self_weak.clone();
            middle.connect_released(move |gesture, _, _, _| {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                if let Some(tabs) = weak.upgrade() {
                    (tabs.callbacks.on_close)(tab_id);
                }
            });
            pill.add_controller(middle);
        }

        TabWidget {
            id: tab_id,
            pill,
            title_label,
            update_dot,
        }
    }

    fn scroll_tab_into_view(&self, id: u64) {
        let pill = self
            .widgets
            .borrow()
            .iter()
            .find(|w| w.id == id)
            .map(|w| w.pill.clone());
        let Some(pill) = pill else {
            return;
        };
        if let Some(pt) = pill.compute_point(&self.tabs_box, &graphene::Point::zero()) {
            let adj = self.scroller.hadjustment();
            let left = f64::from(pt.x());
            let right = left + f64::from(pill.width());
            let view_left = adj.value();
            let view_right = view_left + adj.page_size();
            if left < view_left {
                adj.set_value(left);
            } else if right > view_right && adj.page_size() > 0.0 {
                adj.set_value((right - adj.page_size()).max(0.0));
            }
        }
    }
}

/// Normalizes `path` for deduplication: canonicalizes when the file exists on disk, otherwise
/// resolves `.` and `..` lexically.
fn normalize_path(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !matches!(
                    out.components().next_back(),
                    Some(Component::RootDir | Component::Prefix(_))
                ) {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn build_tab_title(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map_or_else(|| "Document".to_string(), ToOwned::to_owned)
}

fn reference_tab_title(path: &Path) -> String {
    let is_pdf = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"));
    if is_pdf
        && let Some(stem) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
    {
        return stem.to_string();
    }
    path.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map_or_else(|| "Reference".to_string(), ToOwned::to_owned)
}

fn tab_tooltip(tab: &PdfTabState) -> String {
    let mut tip = match &tab.bib_key {
        Some(key) if !key.is_empty() => format!("[{key}] — {}", tab.path.display()),
        _ => tab.path.display().to_string(),
    };
    if tab.has_update {
        tip.push_str(" (updated)");
    }
    tip
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar_hidden_when_empty_or_single_build_tab() {
        let mut store = TabStore::default();
        assert!(!store.should_show_bar());

        let (build_id, was_active) = store.ensure_build_tab(Path::new("/proj/main.pdf"));
        assert!(was_active);
        assert_eq!(store.active_id, Some(build_id));
        assert!(!store.should_show_bar());

        // Opening a reference reveals the bar.
        let (ref_id, created) = store.open_reference(
            Path::new("/refs/vaswani2017.pdf"),
            Some("vaswani2017".into()),
        );
        assert!(created);
        assert_ne!(ref_id, build_id);
        assert!(store.should_show_bar());

        // Closing the reference hides the bar again.
        assert_eq!(store.close(ref_id), Some(build_id));
        assert!(!store.should_show_bar());
    }

    #[test]
    fn reference_dedup_normalizes_paths_and_switches_without_creating() {
        let mut store = TabStore::default();
        let (id1, created1) = store.open_reference(Path::new("/refs/sub/../paper.pdf"), None);
        assert!(created1);
        assert_eq!(store.tabs.len(), 1);
        assert_eq!(store.tabs[0].title, "paper");
        assert!(store.should_show_bar());

        // Same path in normalized form reuses existing tab and populates bib_key.
        let (id2, created2) =
            store.open_reference(Path::new("/refs/./paper.pdf"), Some("smith2024".into()));
        assert!(!created2);
        assert_eq!(id1, id2);
        assert_eq!(store.tabs.len(), 1);
        assert_eq!(
            store.active().unwrap().bib_key.as_deref(),
            Some("smith2024")
        );
    }

    #[test]
    fn build_tab_update_does_not_steal_focus_from_reference() {
        let mut store = TabStore::default();
        let (build_id, active1) = store.ensure_build_tab(Path::new("/proj/main.pdf"));
        assert!(active1);

        let (ref_id, created) = store.open_reference(Path::new("/refs/notes.pdf"), None);
        assert!(created);
        assert_eq!(store.active_id, Some(ref_id));

        // Subsequent build updates path/title, marks has_update, does NOT steal focus.
        let (build_id2, active2) = store.ensure_build_tab(Path::new("/proj/thesis.pdf"));
        assert_eq!(build_id2, build_id);
        assert!(!active2);
        assert_eq!(store.active_id, Some(ref_id));
        assert_eq!(store.tabs[0].title, "thesis.pdf");
        assert!(store.tabs[0].has_update);

        // Selecting the build tab clears has_update.
        let selected = store.select(build_id).unwrap();
        assert!(!selected.has_update);
        assert!(!store.tabs[0].has_update);
    }

    #[test]
    fn build_tab_inserted_at_index_zero_when_reference_opened_first() {
        let mut store = TabStore::default();
        let (ref_id, _) = store.open_reference(Path::new("/refs/first.pdf"), None);
        let (build_id, was_active) = store.ensure_build_tab(Path::new("/proj/main.pdf"));
        assert!(!was_active);
        assert_eq!(store.active_id, Some(ref_id));
        assert_eq!(store.tabs[0].id, build_id);
        assert!(store.tabs[0].is_build);
        assert!(store.tabs[0].has_update);
        assert_eq!(store.tabs[1].id, ref_id);
    }

    #[test]
    fn close_fallback_selects_previous_or_adjacent_or_none() {
        let mut store = TabStore::default();
        let (b, _) = store.ensure_build_tab(Path::new("/proj/main.pdf"));
        let (r1, _) = store.open_reference(Path::new("/refs/a.pdf"), None);
        let (r2, _) = store.open_reference(Path::new("/refs/b.pdf"), None);
        assert_eq!(store.active_id, Some(r2));

        // Closing non-active middle tab preserves active tab.
        assert_eq!(store.close(r1), Some(r2));
        assert_eq!(store.active_id, Some(r2));

        // Closing active last tab falls back to previous (build tab).
        assert_eq!(store.close(r2), Some(b));
        assert_eq!(store.active_id, Some(b));

        // Closing last remaining tab returns None.
        assert_eq!(store.close(b), None);
        assert!(store.tabs.is_empty());
        assert_eq!(store.active_id, None);
    }

    #[test]
    fn close_first_when_active_falls_back_to_next() {
        let mut store = TabStore::default();
        let (b, _) = store.ensure_build_tab(Path::new("/proj/main.pdf"));
        let (r1, _) = store.open_reference(Path::new("/refs/a.pdf"), None);
        store.select(b);
        assert_eq!(store.close(b), Some(r1));
        assert_eq!(store.active_id, Some(r1));
    }

    #[test]
    fn update_active_state_and_bib_key() {
        let mut store = TabStore::default();
        let (r1, _) = store.open_reference(Path::new("/refs/a.pdf"), None);
        store.update_active_state(|s| {
            s.zoom = 1.5;
            s.trim_margins = true;
            s.dark = Some(true);
        });
        assert!(store.set_active_bib_key(Some("knuth1984".into())));
        let active = store.active().unwrap();
        assert_eq!(active.id, r1);
        assert!((active.zoom - 1.5).abs() < 1e-9);
        assert!(active.trim_margins);
        assert_eq!(active.dark, Some(true));
        assert_eq!(active.bib_key.as_deref(), Some("knuth1984"));
        assert!(tab_tooltip(&active).starts_with("[knuth1984] — "));
    }
}
