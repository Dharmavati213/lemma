//! The Changes sidebar page (WP1.2/WP2.6, ARCHITECTURE §4.3): every file the agent touched, with
//! counts, Accept all / Reject all per file and a plain-text diff for screen readers.
//!
//! The review controller refreshes the panel together with the banner (after every recompute),
//! from the same [`ReviewSummary`], so the counts always agree. Once the agent works in turns, the
//! changes are grouped by turn, newest first ("Turn 3 · 4 changes in 2 files", with **Keep Turn**
//! and **Reject Turn**), then the changes several turns made ("Several turns", decided one by one
//! or per file), then the others; inside each group the grouping is per file, as before. Without
//! turns the page is the plain list of files. The header's **Undo Last Turn** button rejects the
//! latest turn with pending changes.
//!
//! Activating a row shows its first change. The "Plain diff" toggle replaces the list with the
//! `unified_diff` of every file in a read-only text view.
//!
//! The widgets change only when what they show changes (the counts, not the hunk ids, which
//! change at every keystroke inside a hunk), and only those that do: rows are kept by group and
//! file, a count changes a row's subtitle in place, and only the rows and groups that came or
//! went are added or removed. A row's buttons look its document and hunks up when clicked. While
//! the page is hidden no row is built: the latest model waits until the page is shown (or its
//! rows are asked for), as the plain diff does; only the header's Undo Last Turn follows at
//! once. When an update removes the widget that had the keyboard focus (the Reject Turn button
//! just activated), the focus goes to the first file row, whose activation only shows a change,
//! or else to the editor: never to whatever widget comes next (a toast's Undo button), where the
//! next key would act.

use crate::document::{DocRef, Document};
use crate::editor::review_overlay::Palette;
use crate::review_ui::{self, Decision, GroupKind, ReviewSummary, TurnGroup};
use crate::window::{PAGE_CHANGES, WindowState};
use adw::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

/// Lightweight fingerprint of the reviewed documents currently shown in the unified diff view.
type DiffFingerprint = Vec<(PathBuf, u64, usize)>;

/// What one row shows and decides.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RowModel {
    path: PathBuf,
    title: String,
    subtitle: String,
    added: u32,
    removed: u32,
    /// The group whose hunks (in this file) the row's buttons decide, looked up when clicked;
    /// `None` for the whole file (the list without turns).
    group: Option<GroupKind>,
}

/// What one group shows.
#[derive(Clone, Debug, PartialEq, Eq)]
struct GroupModel {
    kind: GroupKind,
    title: String,
    running: bool,
    /// A named turn (Replace, Rename, a quick fix): its buttons say Keep All / Reject All.
    named: bool,
    rows: Vec<RowModel>,
}

/// What the page shows; the widgets change only when it changes.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Model {
    /// Grouped by turn (else a single group of whole-file rows).
    grouped: bool,
    groups: Vec<GroupModel>,
    /// The turn "Undo Last Turn" rejects, with its label and whether it still runs.
    latest: Option<(u32, String, bool)>,
}

/// The widgets of a group's heading (kept so title counts update in place).
struct GroupHeader {
    root: gtk::Box,
    title: gtk::Label,
}

/// The widgets of one file row (kept so counts and diffstats update in place).
struct FileRowWidgets {
    row: adw::ActionRow,
    added: gtk::Label,
    removed: gtk::Label,
    accept: gtk::Button,
    reject: gtk::Button,
    accept_tip: &'static str,
    reject_tip: &'static str,
}

/// The widgets of one group: its header (with turns), its list and the list's rows.
struct GroupWidgets {
    /// What they show.
    model: GroupModel,
    header: Option<GroupHeader>,
    list: gtk::ListBox,
    /// The rows of `model.rows`, in order.
    rows: Vec<FileRowWidgets>,
}

/// Toggle names of the view mode switch in the panel header.
const VIEW_LIST: &str = "list";
const VIEW_DIFF: &str = "diff";

/// The Changes page of one window.
pub struct ChangesPanel {
    me: Weak<Self>,
    root: gtk::Box,
    title: gtk::Label,
    stack: gtk::Stack,
    /// Pinned Accept All / Reject All bar below the list, shown while there are pending changes.
    bottom_bar: gtk::Box,
    /// Compact review navigation bar (Prev/Next Hunk, Reading Mode, Undo Last Turn), shown while
    /// there are pending changes.
    review_bar: gtk::Box,
    /// Holds the groups' headers and lists.
    lists: gtk::Box,
    undo_turn: gtk::Button,
    view_mode: adw::ToggleGroup,
    /// Compatibility toggle kept in sync with [`Self::view_mode`] for [`Self::diff_toggle`].
    diff_toggle: gtk::ToggleButton,
    syncing_view: Cell<bool>,
    diff: sourceview5::Buffer,
    /// Per-line `(document_path, 0-based line)` jump targets for the unified diff view.
    diff_targets: RefCell<Vec<Option<(PathBuf, u32)>>>,
    /// The plain diff was not rebuilt because the page was not shown (or is still computing); it
    /// is built when the page is shown (or synchronously if its text is asked for).
    diff_stale: Cell<bool>,
    /// Bumped whenever a diff build is started or invalidated so stale worker results are dropped.
    diff_generation: Cell<u64>,
    /// Fingerprint of the documents rendered in `diff` (or currently in flight).
    diff_fingerprint: RefCell<DiffFingerprint>,
    state: Weak<WindowState>,
    /// What the widgets show.
    shown: RefCell<Option<Model>>,
    /// What they will show once the page is shown (or its rows are asked for): the model of a
    /// refresh while it was hidden.
    pending: RefCell<Option<Model>>,
    /// The widgets of `shown`'s groups, in order.
    groups: RefCell<Vec<GroupWidgets>>,
}

impl ChangesPanel {
    fn new(state: &Rc<WindowState>) -> Rc<Self> {
        let title = gtk::Label::builder()
            .label("Pending Changes")
            .css_classes(["heading"])
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        let undo_turn = gtk::Button::builder()
            .icon_name("document-revert-symbolic")
            .action_name("win.review-undo-turn")
            .css_classes(["flat"])
            .visible(false)
            .build();
        undo_turn.update_property(&[gtk::accessible::Property::Label("Undo Last Turn")]);
        let history_button = gtk::Button::builder()
            .icon_name("document-open-recent-symbolic")
            .action_name("win.project-history")
            .css_classes(["flat"])
            .tooltip_text("Project Diff History (Ctrl+Alt+H)")
            .build();
        history_button.update_property(&[gtk::accessible::Property::Label("Project Diff History")]);
        let view_mode = adw::ToggleGroup::builder()
            .valign(gtk::Align::Center)
            .sensitive(false)
            .build();
        view_mode.add(
            adw::Toggle::builder()
                .name(VIEW_LIST)
                .icon_name("view-list-symbolic")
                .tooltip("File List")
                .build(),
        );
        view_mode.add(
            adw::Toggle::builder()
                .name(VIEW_DIFF)
                .icon_name("document-edit-symbolic")
                .tooltip("Unified Diff")
                .build(),
        );
        view_mode.set_active_name(Some(VIEW_LIST));
        let diff_toggle = gtk::ToggleButton::new();
        let header = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .margin_start(12)
            .margin_end(6)
            .margin_top(6)
            .margin_bottom(6)
            .build();
        header.append(&title);
        header.append(&history_button);
        header.append(&view_mode);

        let action_tip =
            |label: &str, action: &str| match review_ui::shortcut_label(&state.app, action) {
                Some(keys) => format!("{label} ({keys})"),
                None => label.to_owned(),
            };
        let prev_hunk = gtk::Button::builder()
            .icon_name("go-up-symbolic")
            .action_name("win.review-prev")
            .tooltip_text(action_tip("Previous Change", "win.review-prev"))
            .build();
        prev_hunk.update_property(&[gtk::accessible::Property::Label("Previous Change")]);
        let next_hunk = gtk::Button::builder()
            .icon_name("go-down-symbolic")
            .action_name("win.review-next")
            .tooltip_text(action_tip("Next Change", "win.review-next"))
            .build();
        next_hunk.update_property(&[gtk::accessible::Property::Label("Next Change")]);
        let hunk_nav = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .css_classes(["linked"])
            .valign(gtk::Align::Center)
            .build();
        hunk_nav.append(&prev_hunk);
        hunk_nav.append(&next_hunk);
        let reading_mode = gtk::ToggleButton::builder()
            .icon_name("view-reveal-symbolic")
            .action_name("win.review-reading-mode")
            .tooltip_text(action_tip("Reading Mode", "win.review-reading-mode"))
            .css_classes(["flat"])
            .valign(gtk::Align::Center)
            .build();
        reading_mode.update_property(&[gtk::accessible::Property::Label("Reading Mode")]);
        let review_spacer = gtk::Box::builder().hexpand(true).build();
        let review_bar = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .margin_start(8)
            .margin_end(6)
            .margin_bottom(6)
            .visible(false)
            .build();
        review_bar.append(&hunk_nav);
        review_bar.append(&reading_mode);
        review_bar.append(&review_spacer);
        review_bar.append(&undo_turn);

        let lists = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(18)
            .build();
        let tooltip = |what: &str, action: &str| match review_ui::shortcut_label(&state.app, action)
        {
            Some(keys) => format!("{what} every change in every file ({keys})"),
            None => format!("{what} every change in every file"),
        };
        let accept_all = gtk::Button::builder()
            .label("Accept All")
            .action_name("win.review-accept-all")
            .tooltip_text(tooltip("Accept", "win.review-accept-all"))
            .hexpand(true)
            .build();
        let reject_all = gtk::Button::builder()
            .label("Reject All")
            .action_name("win.review-reject-all")
            .tooltip_text(tooltip("Reject", "win.review-reject-all"))
            .css_classes(["destructive-action"])
            .hexpand(true)
            .build();
        let buttons = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .homogeneous(true)
            .margin_start(8)
            .margin_end(8)
            .margin_top(8)
            .margin_bottom(8)
            .build();
        buttons.append(&accept_all);
        buttons.append(&reject_all);
        let bottom_bar = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .visible(false)
            .build();
        bottom_bar.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        bottom_bar.append(&buttons);
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_start(8)
            .margin_end(8)
            .margin_top(4)
            .margin_bottom(8)
            .build();
        content.append(&lists);
        let list_page = gtk::ScrolledWindow::builder()
            .child(&content)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .build();

        let diff = sourceview5::Buffer::new(None::<&gtk::TextTagTable>);
        let diff_view = gtk::TextView::builder()
            .buffer(&diff)
            .editable(false)
            .cursor_visible(false)
            .monospace(true)
            .wrap_mode(gtk::WrapMode::None)
            .left_margin(8)
            .right_margin(8)
            .top_margin(6)
            .bottom_margin(6)
            .build();
        diff_view.update_property(&[gtk::accessible::Property::Label(
            "Unified diff of the agent's changes",
        )]);
        let diff_page = gtk::ScrolledWindow::builder()
            .child(&diff_view)
            .vexpand(true)
            .build();

        let empty_history = gtk::Button::builder()
            .label("Diff History")
            .action_name("win.project-history")
            .css_classes(["pill"])
            .halign(gtk::Align::Center)
            .build();
        let empty = adw::StatusPage::builder()
            .icon_name("document-edit-symbolic")
            .title("No Changes")
            .description("Edits made by the agent appear here for review.")
            .child(&empty_history)
            .css_classes(["compact"])
            .build();
        let stack = gtk::Stack::builder().vexpand(true).build();
        stack.add_named(&empty, Some("empty"));
        stack.add_named(&list_page, Some("list"));
        stack.add_named(&diff_page, Some("diff"));

        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.append(&header);
        root.append(&review_bar);
        root.append(&stack);
        root.append(&bottom_bar);

        let panel = Rc::new_cyclic(|me| Self {
            me: me.clone(),
            root,
            title,
            stack,
            bottom_bar,
            review_bar,
            lists,
            undo_turn,
            view_mode,
            diff_toggle,
            syncing_view: Cell::new(false),
            diff,
            diff_targets: RefCell::new(Vec::new()),
            diff_stale: Cell::new(false),
            diff_generation: Cell::new(0),
            diff_fingerprint: RefCell::new(Vec::new()),
            state: Rc::downgrade(state),
            shown: RefCell::new(None),
            pending: RefCell::new(None),
            groups: RefCell::new(Vec::new()),
        });
        let click = gtk::GestureClick::builder().button(1).build();
        let weak = Rc::downgrade(&panel);
        let view_ref = diff_view.clone();
        click.connect_released(move |_, n_press, x, y| {
            if n_press != 1 {
                return;
            }
            let Some(panel) = weak.upgrade() else {
                return;
            };
            if panel.diff.has_selection() {
                return;
            }
            let (_, by) =
                view_ref.window_to_buffer_coords(gtk::TextWindowType::Widget, x as i32, y as i32);
            let (iter, _) = view_ref.line_at_y(by);
            let Ok(line_idx) = usize::try_from(iter.line()) else {
                return;
            };
            let target = panel
                .diff_targets
                .borrow()
                .get(line_idx)
                .and_then(|t| t.clone());
            if let Some((path, target_line)) = target
                && let Some((state, doc)) = document(&panel.state, &path)
            {
                state.sidebar.dismiss_overlay();
                review_ui::show_line(&state, &doc, target_line);
            }
        });
        diff_view.add_controller(click);
        panel.restyle_diff();
        let weak = Rc::downgrade(&panel);
        let style = adw::StyleManager::default().connect_dark_notify(move |_| {
            if let Some(panel) = weak.upgrade() {
                panel.restyle_diff();
            }
        });
        let style = RefCell::new(Some(style));
        state.window.connect_destroy(move |_| {
            if let Some(id) = style.take() {
                adw::StyleManager::default().disconnect(id);
            }
        });
        let (weak, state_weak) = (Rc::downgrade(&panel), Rc::downgrade(state));
        panel.view_mode.connect_active_name_notify(move |group| {
            let Some(panel) = weak.upgrade() else {
                return;
            };
            if panel.syncing_view.replace(true) {
                return;
            }
            let is_diff = group.active_name().as_deref() == Some(VIEW_DIFF);
            panel.diff_toggle.set_active(is_diff);
            panel.syncing_view.set(false);
            if let Some(state) = state_weak.upgrade() {
                panel.refresh(&state, &review_ui::review_summary(&state));
            }
        });
        let (weak, state_weak) = (Rc::downgrade(&panel), Rc::downgrade(state));
        panel.diff_toggle.connect_toggled(move |toggle| {
            let Some(panel) = weak.upgrade() else {
                return;
            };
            if panel.syncing_view.replace(true) {
                return;
            }
            panel.view_mode.set_active_name(Some(if toggle.is_active() {
                VIEW_DIFF
            } else {
                VIEW_LIST
            }));
            panel.syncing_view.set(false);
            if let Some(state) = state_weak.upgrade() {
                panel.refresh(&state, &review_ui::review_summary(&state));
            }
        });
        // The rows and the plain diff are only built while the page is shown.
        let (weak, state_weak) = (Rc::downgrade(&panel), Rc::downgrade(state));
        panel.root.connect_map(move |_| {
            if let (Some(panel), Some(state)) = (weak.upgrade(), state_weak.upgrade()) {
                panel.show_pending(&state);
                if panel.diff_toggle.is_active() && panel.diff_stale.get() {
                    panel.schedule_diff(&state, &review_ui::reviewed_documents(&state.workspace));
                }
            }
        });
        let weak = Rc::downgrade(&panel);
        panel.root.connect_unmap(move |_| {
            if let Some(panel) = weak.upgrade() {
                panel.clear_diff(panel.diff_toggle.is_active());
            }
        });
        panel
    }

    /// The page's root widget.
    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    /// The "Plain diff" toggle.
    pub fn diff_toggle(&self) -> &gtk::ToggleButton {
        &self.diff_toggle
    }

    /// The header's "Undo Last Turn" button (shown while some turn has pending changes).
    pub fn undo_turn_button(&self) -> &gtk::Button {
        &self.undo_turn
    }

    /// Title (relative path) and subtitle (counts) of every file row, in order (with turns, the
    /// rows of every group in turn).
    pub fn rows(&self) -> Vec<(String, String)> {
        if let Some(state) = self.state.upgrade() {
            self.show_pending(&state);
        }
        self.shown.borrow().as_ref().map_or_else(Vec::new, |m| {
            m.groups
                .iter()
                .flat_map(|g| g.rows.iter().map(|r| (r.title.clone(), r.subtitle.clone())))
                .collect()
        })
    }

    /// With turns, each group's title ("Turn 3 · 4 changes in 2 files") and its file rows; empty
    /// for the list without turns.
    pub fn groups(&self) -> Vec<(String, Vec<(String, String)>)> {
        if let Some(state) = self.state.upgrade() {
            self.show_pending(&state);
        }
        self.shown.borrow().as_ref().map_or_else(Vec::new, |m| {
            if !m.grouped {
                return Vec::new();
            }
            m.groups
                .iter()
                .map(|g| {
                    let rows = g
                        .rows
                        .iter()
                        .map(|r| (r.title.clone(), r.subtitle.clone()))
                        .collect();
                    (g.title.clone(), rows)
                })
                .collect()
        })
    }

    /// The text of the plain diff view (filled while the toggle is on).
    pub fn diff_text(&self) -> String {
        if self.diff_stale.get()
            && let Some(state) = self.state.upgrade()
        {
            self.fill_diff_sync(&state, &review_ui::reviewed_documents(&state.workspace));
        }
        let (start, end) = self.diff.bounds();
        self.diff.text(&start, &end, false).into()
    }

    /// The page shown: `"list"`, `"diff"` or `"empty"`.
    pub fn page(&self) -> Option<String> {
        self.stack.visible_child_name().map(String::from)
    }

    /// Shows `summary` (see [`review_ui::review_summary`]); while the page is hidden, only
    /// remembers it.
    pub fn refresh(&self, state: &Rc<WindowState>, summary: &ReviewSummary) {
        let total_hunks = u32::try_from(summary.hunks).unwrap_or(u32::MAX);
        state.set_sidebar_badge(PAGE_CHANGES, total_hunks, total_hunks > 0);
        let model = model(state, summary);
        let has_changes = !summary.docs.is_empty();
        let has_named = model.groups.iter().any(|g| g.named);
        self.title.set_label(if has_changes && !has_named {
            "Agent Changes"
        } else {
            "Pending Changes"
        });
        self.bottom_bar.set_visible(has_changes);
        self.review_bar.set_visible(has_changes);
        self.view_mode.set_sensitive(has_changes);
        // The header's button follows at once, shown or not (one widget).
        match &model.latest {
            Some((_, label, running)) => {
                self.undo_turn.set_visible(true);
                self.undo_turn.set_sensitive(!running);
                let what = if *running {
                    format!("{label} is still running")
                } else {
                    format!("reject every change of {label}")
                };
                self.undo_turn
                    .set_tooltip_text(Some(&format!("Undo Last Turn: {what}")));
            }
            None => self.undo_turn.set_visible(false),
        }
        if self.shown.borrow().as_ref() == Some(&model) {
            self.pending.replace(None);
        } else if self.root.is_mapped() {
            self.pending.replace(None);
            self.update(state, &model);
            self.shown.replace(Some(model));
        } else {
            self.pending.replace(Some(model));
        }
        if self.diff_toggle.is_active() {
            if summary.docs.is_empty() {
                self.clear_diff(false);
            } else if self.root.is_mapped() {
                self.schedule_diff(state, &summary.docs);
            } else {
                // Built when the page is shown (every recompute refreshes the panel).
                self.diff_stale.set(true);
            }
            // Nothing to show as a diff either: the page says so.
            self.stack
                .set_visible_child_name(if summary.docs.is_empty() {
                    "empty"
                } else {
                    "diff"
                });
        } else {
            self.clear_diff(false);
            self.stack
                .set_visible_child_name(if summary.docs.is_empty() {
                    "empty"
                } else {
                    "list"
                });
        }
    }

    /// Shows the model a refresh left while the page was hidden.
    fn show_pending(&self, state: &Rc<WindowState>) {
        let pending = self.pending.take();
        if let Some(model) = pending {
            self.update(state, &model);
            self.shown.replace(Some(model));
        }
    }

    /// Makes the lists show `model`: groups and rows are kept by kind and file, those whose
    /// texts changed are updated in place, and only those that came or went are added or
    /// removed.
    fn update(&self, state: &Rc<WindowState>, model: &Model) {
        let lost_focus = Cell::new(false);
        // The focus must not follow a removed widget to whatever comes next (see the module
        // docs): it is let go first.
        let remove = |parent: &gtk::Widget, widget: &gtk::Widget| {
            let focus = gtk::prelude::GtkWindowExt::focus(&state.window);
            if focus.is_some_and(|f| &f == widget || f.is_ancestor(widget)) {
                gtk::prelude::GtkWindowExt::set_focus(&state.window, None::<&gtk::Widget>);
                lost_focus.set(true);
            }
            if let Some(list) = parent.downcast_ref::<gtk::ListBox>() {
                list.remove(widget);
            } else if let Some(lists) = parent.downcast_ref::<gtk::Box>() {
                lists.remove(widget);
            }
        };
        let lists = self.lists.clone().upcast::<gtk::Widget>();
        // Grouped and plain lists have different rows: nothing is kept between them.
        let regrouped = self
            .shown
            .borrow()
            .as_ref()
            .is_none_or(|shown| shown.grouped != model.grouped);
        let mut old = self.groups.take();
        let mut groups = Vec::with_capacity(model.groups.len());
        for group in &model.groups {
            let kept = (!regrouped)
                .then(|| old.iter().position(|g| g.model.kind == group.kind))
                .flatten()
                .map(|i| old.remove(i));
            let widgets = match kept {
                Some(mut widgets) => {
                    self.update_group(state, &mut widgets, group, model.grouped, &remove);
                    widgets
                }
                None => {
                    let widgets = new_group(state, group, model.grouped);
                    if let Some(header) = &widgets.header {
                        self.lists.append(&header.root);
                    }
                    self.lists.append(&widgets.list);
                    widgets
                }
            };
            groups.push(widgets);
        }
        for gone in old {
            if let Some(header) = &gone.header {
                remove(&lists, header.root.upcast_ref());
            }
            remove(&lists, gone.list.upcast_ref());
        }
        // In the model's order: each group's header, then its list.
        let mut previous: Option<gtk::Widget> = None;
        for widgets in &groups {
            let parts = widgets
                .header
                .iter()
                .map(|h| h.root.clone().upcast::<gtk::Widget>())
                .chain([widgets.list.clone().upcast()]);
            for part in parts {
                self.lists.reorder_child_after(&part, previous.as_ref());
                previous = Some(part);
            }
        }
        let first_row = groups
            .iter()
            .find_map(|g| g.rows.first().map(|r| r.row.clone()));
        self.groups.replace(groups);
        if lost_focus.get() {
            // A row, whose activation only shows a change; never a decision button, where a
            // stray key would decide something.
            let focused = first_row.is_some_and(|row| row.grab_focus());
            if !focused && let Some(editor) = state.active_editor() {
                editor.view().grab_focus();
            }
        }
    }

    /// Makes `widgets` (a group of the same kind) show `group`. A new header replaces the old
    /// one when its texts or buttons change; rows are kept by file, their texts updated in
    /// place, and only the rows of files that came or went are added or removed (`remove` takes
    /// a widget out of its parent).
    fn update_group(
        &self,
        state: &Rc<WindowState>,
        widgets: &mut GroupWidgets,
        group: &GroupModel,
        grouped: bool,
        remove: &dyn Fn(&gtk::Widget, &gtk::Widget),
    ) {
        let old = &widgets.model;
        let (lists, list) = (
            self.lists.clone().upcast::<gtk::Widget>(),
            widgets.list.clone().upcast::<gtk::Widget>(),
        );
        // Update the header title in place when its button state did not change; only rebuild
        // the header widget tree when `running`, `named` or grouping changes.
        let same_header_shape = old.running == group.running
            && old.named == group.named
            && widgets.header.is_some() == grouped;
        if same_header_shape {
            if old.title != group.title
                && let Some(header) = &widgets.header
            {
                header.title.set_label(&group.title);
                widgets
                    .list
                    .update_property(&[gtk::accessible::Property::Label(&group.title)]);
            }
        } else {
            if let Some(header) = widgets.header.take() {
                remove(&lists, header.root.upcast_ref());
            }
            if grouped {
                let header = group_header(group);
                self.lists.append(&header.root);
                widgets.header = Some(header);
                widgets
                    .list
                    .update_property(&[gtk::accessible::Property::Label(&group.title)]);
            }
        }
        // A running turn's rows have their buttons off: rows of another state are new rows.
        let keep_rows = old.running == group.running;
        let mut rows: Vec<Option<FileRowWidgets>> = (0..group.rows.len()).map(|_| None).collect();
        let mut at = 0;
        for (row, widget) in old.rows.iter().zip(widgets.rows.drain(..)) {
            // Both lists are by path: a kept row is found at or after the last one.
            let found = keep_rows
                .then(|| group.rows[at..].iter().position(|r| r.path == row.path))
                .flatten()
                .map(|i| at + i);
            match found {
                Some(i) => {
                    let new = &group.rows[i];
                    if new.title != row.title {
                        widget.row.set_title(&new.title);
                        widget.row.set_tooltip_text(Some(&format!(
                            "{} — Show the first change",
                            new.title
                        )));
                        widget
                            .accept
                            .update_property(&[gtk::accessible::Property::Label(&format!(
                                "{}: {}",
                                widget.accept_tip, new.title
                            ))]);
                        widget
                            .reject
                            .update_property(&[gtk::accessible::Property::Label(&format!(
                                "{}: {}",
                                widget.reject_tip, new.title
                            ))]);
                    }
                    if new.subtitle != row.subtitle {
                        widget.row.set_subtitle(&new.subtitle);
                    }
                    if new.added != row.added || new.removed != row.removed {
                        update_diffstat(&widget.added, &widget.removed, new.added, new.removed);
                    }
                    rows[i] = Some(widget);
                    at = i + 1;
                }
                None => remove(&list, widget.row.upcast_ref()),
            }
        }
        let rows: Vec<FileRowWidgets> = rows
            .into_iter()
            .zip(&group.rows)
            .enumerate()
            .map(|(i, (kept, row))| {
                kept.unwrap_or_else(|| {
                    let widget = file_row(state, group, row);
                    widgets
                        .list
                        .insert(&widget.row, i32::try_from(i).unwrap_or(-1));
                    widget
                })
            })
            .collect();
        widgets.rows = rows;
        widgets.model = group.clone();
    }

    /// Styles the unified diff text tags from the review palette for the current light/dark theme.
    fn restyle_diff(&self) {
        let palette = Palette::new(None, &self.diff);
        let table = self.diff.tag_table();
        let tag = |name: &str| {
            table.lookup(name).unwrap_or_else(|| {
                let tag = gtk::TextTag::new(Some(name));
                table.add(&tag);
                tag
            })
        };
        let fg = if palette.dark {
            gtk::gdk::RGBA::WHITE
        } else {
            gtk::gdk::RGBA::BLACK
        };
        let dim = gtk::gdk::RGBA::new(fg.red(), fg.green(), fg.blue(), 0.55);
        tag("added").set_paragraph_background_rgba(Some(&palette.added));
        tag("added_word").set_background_rgba(Some(&palette.added_word));
        tag("removed").set_paragraph_background_rgba(Some(&palette.deleted_bg));
        tag("removed").set_foreground_rgba(Some(&palette.deleted_fg));
        let removed_word = crate::history_ui::removed_word_rgba(palette.dark);
        tag("removed_word").set_background_rgba(Some(&removed_word));
        let hunk = tag("hunk");
        hunk.set_foreground_rgba(Some(&dim));
        hunk.set_paragraph_background_rgba(Some(&palette.band));
        hunk.set_pixels_above_lines(6);
        let file_header = tag("file_header");
        file_header.set_weight(700);
        file_header.set_paragraph_background_rgba(Some(&palette.band));
        file_header.set_pixels_above_lines(8);
        file_header.set_pixels_below_lines(2);
    }

    /// Clears the diff buffer and invalidates any in-flight background build.
    fn clear_diff(&self, mark_stale: bool) {
        self.diff_generation.set(self.diff_generation.get() + 1);
        self.diff_stale.set(mark_stale);
        self.diff_fingerprint.borrow_mut().clear();
        self.diff_targets.borrow_mut().clear();
        self.diff.set_text("");
    }

    /// Computes the unified diff off-thread unless `docs` match what is already rendered.
    fn schedule_diff(&self, state: &WindowState, docs: &[DocRef]) {
        let fp = diff_fingerprint(docs);
        if !self.diff_stale.get() && *self.diff_fingerprint.borrow() == fp {
            return;
        }
        let generation = self.diff_generation.get() + 1;
        self.diff_generation.set(generation);
        // Remain stale until the background diff lands so synchronous `diff_text()` reads stay exact.
        self.diff_stale.set(true);
        let (inputs, name_to_path) = collect_diff_inputs(state, docs);
        let weak = self.me.clone();
        glib::spawn_future_local(async move {
            let Ok(text) = gio::spawn_blocking(move || compute_unified_diff(&inputs)).await else {
                return;
            };
            let Some(panel) = weak.upgrade() else {
                return;
            };
            if panel.diff_generation.get() != generation
                || !panel.diff_toggle.is_active()
                || !panel.root.is_mapped()
            {
                return;
            }
            panel.set_diff_text(&text, &name_to_path);
            panel.diff_fingerprint.replace(fp);
            panel.diff_stale.set(false);
        });
    }

    /// Synchronous fallback used by [`Self::diff_text`] for deterministic test assertions.
    fn fill_diff_sync(&self, state: &WindowState, docs: &[DocRef]) {
        self.diff_generation.set(self.diff_generation.get() + 1);
        let fp = diff_fingerprint(docs);
        let (inputs, name_to_path) = collect_diff_inputs(state, docs);
        let text = compute_unified_diff(&inputs);
        self.set_diff_text(&text, &name_to_path);
        self.diff_fingerprint.replace(fp);
        self.diff_stale.set(false);
    }

    /// Sets `text` on the diff buffer, applies diff + intra-line token tags, and records per-line
    /// jump targets.
    fn set_diff_text(&self, text: &str, name_to_path: &HashMap<String, PathBuf>) {
        self.diff.set_text(text);
        self.diff_targets
            .replace(parse_diff_targets(text, name_to_path));
        if text.is_empty() {
            return;
        }
        let mut runs: Vec<(&'static str, i32, i32)> = Vec::new();
        let mut lines: Vec<(i32, &str)> = Vec::new();
        let mut offset: i32 = 0;
        for line in text.split_inclusive('\n') {
            lines.push((offset, line));
            let len = i32::try_from(line.chars().count()).unwrap_or(0);
            let tag = if line.starts_with("--- ") || line.starts_with("+++ ") {
                Some("file_header")
            } else if line.starts_with("@@") {
                Some("hunk")
            } else if line.starts_with('+') {
                Some("added")
            } else if line.starts_with('-') {
                Some("removed")
            } else {
                None
            };
            let next = offset.saturating_add(len);
            if let Some(tag) = tag {
                if let Some(last) = runs.last_mut()
                    && last.0 == tag
                    && last.2 == offset
                {
                    last.2 = next;
                } else {
                    runs.push((tag, offset, next));
                }
            }
            offset = next;
        }
        let mut word_runs: Vec<(&'static str, i32, i32)> = Vec::new();
        let is_rem = |line: &str| line.starts_with('-') && !line.starts_with("--- ");
        let is_add = |line: &str| line.starts_with('+') && !line.starts_with("+++ ");
        let mut idx = 0;
        while idx < lines.len() {
            if is_rem(lines[idx].1) {
                let rem_start = idx;
                while idx < lines.len() && is_rem(lines[idx].1) {
                    idx += 1;
                }
                let rem_end = idx;
                let add_start = idx;
                while idx < lines.len() && is_add(lines[idx].1) {
                    idx += 1;
                }
                let add_end = idx;
                let paired = (rem_end - rem_start).min(add_end - add_start);
                for k in 0..paired {
                    let (rem_off, rem_line) = lines[rem_start + k];
                    let (add_off, add_line) = lines[add_start + k];
                    let (old_body, rem_prefix) = crate::history_ui::strip_diff_prefix(rem_line);
                    let (new_body, add_prefix) = crate::history_ui::strip_diff_prefix(add_line);
                    let (old_spans, new_spans) =
                        crate::history_ui::token_diff_spans(old_body, new_body);
                    for span in old_spans {
                        let s = rem_off
                            .saturating_add(rem_prefix)
                            .saturating_add(crate::history_ui::byte_to_chars(old_body, span.start));
                        let e = rem_off
                            .saturating_add(rem_prefix)
                            .saturating_add(crate::history_ui::byte_to_chars(old_body, span.end));
                        if s < e {
                            word_runs.push(("removed_word", s, e));
                        }
                    }
                    for span in new_spans {
                        let s = add_off
                            .saturating_add(add_prefix)
                            .saturating_add(crate::history_ui::byte_to_chars(new_body, span.start));
                        let e = add_off
                            .saturating_add(add_prefix)
                            .saturating_add(crate::history_ui::byte_to_chars(new_body, span.end));
                        if s < e {
                            word_runs.push(("added_word", s, e));
                        }
                    }
                }
            } else {
                idx += 1;
            }
        }
        let table = self.diff.tag_table();
        for (name, start, end) in runs.into_iter().chain(word_runs) {
            if let Some(tag) = table.lookup(name) {
                let a = self.diff.iter_at_offset(start);
                let b = self.diff.iter_at_offset(end);
                self.diff.apply_tag(&tag, &a, &b);
            }
        }
    }
}

/// The model of `summary`.
fn model(state: &WindowState, summary: &ReviewSummary) -> Model {
    let grouped = summary.has_turns();
    let groups = if grouped {
        let turns = review_ui::turn_infos(state);
        summary
            .groups
            .iter()
            .map(|g| GroupModel {
                kind: g.kind,
                title: group_title(g),
                running: g.running,
                named: matches!(g.kind, GroupKind::Turn(t)
                    if turns.get(&t).is_some_and(|i| i.name.is_some())),
                rows: g
                    .files
                    .iter()
                    .map(|f| RowModel {
                        path: f.doc.path().to_path_buf(),
                        title: review_ui::relative_name(state, f.doc.path()),
                        subtitle: counts(f.hunks.len()),
                        added: f.added,
                        removed: f.removed,
                        group: Some(g.kind),
                    })
                    .collect(),
            })
            .collect()
    } else if summary.docs.is_empty() {
        Vec::new()
    } else {
        vec![GroupModel {
            kind: GroupKind::Other,
            title: String::new(),
            running: false,
            named: false,
            rows: summary
                .docs
                .iter()
                .map(|doc| whole_file_row(state, doc))
                .collect(),
        }]
    };
    let latest = summary.latest_turn.map(|t| {
        let running = summary
            .groups
            .iter()
            .any(|g| g.kind == GroupKind::Turn(t) && g.running);
        (t, review_ui::turn_label(state, t), running)
    });
    Model {
        grouped,
        groups,
        latest,
    }
}

/// "Turn 3 · 4 changes in 2 files" (with "running" while the turn runs).
fn group_title(g: &TurnGroup) -> String {
    if g.running {
        format!("{} · running", g.title())
    } else {
        g.title()
    }
}

/// A row for every hunk of `doc` (the list without turns).
fn whole_file_row(state: &WindowState, doc: &Document) -> RowModel {
    let review = doc.review.borrow();
    let hunks = review.as_ref().map_or(&[][..], |r| r.hunks());
    let added: u32 = hunks.iter().map(|h| h.cur_lines.len() as u32).sum();
    let removed: u32 = hunks.iter().map(|h| h.base_lines.len() as u32).sum();
    RowModel {
        path: doc.path().to_path_buf(),
        title: review_ui::relative_name(state, doc.path()),
        subtitle: counts(hunks.len()),
        added,
        removed,
        group: None,
    }
}

/// "1 change" or "3 changes" (the colored `+A −R` diffstat is shown on the right).
fn counts(n: usize) -> String {
    match n {
        1 => "1 change".to_owned(),
        n => format!("{n} changes"),
    }
}

/// The widgets of a new group: its header (with turns), and its list of file rows.
fn new_group(state: &Rc<WindowState>, group: &GroupModel, grouped: bool) -> GroupWidgets {
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    let rows: Vec<FileRowWidgets> = group
        .rows
        .iter()
        .map(|row| {
            let widget = file_row(state, group, row);
            list.append(&widget.row);
            widget
        })
        .collect();
    if grouped {
        list.update_property(&[gtk::accessible::Property::Label(&group.title)]);
    }
    GroupWidgets {
        model: group.clone(),
        header: grouped.then(|| group_header(group)),
        list,
        rows,
    }
}

/// The heading of a group, with Keep Turn / Reject Turn for a turn.
fn group_header(group: &GroupModel) -> GroupHeader {
    let header = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .margin_start(4)
        .margin_end(4)
        .build();
    let title = gtk::Label::builder()
        .label(&group.title)
        .css_classes(["heading"])
        .xalign(0.0)
        .wrap(true)
        .build();
    header.append(&title);
    match group.kind {
        GroupKind::Turn(turn) => {
            let button = |label: &str, action: &str, tooltip: &str| {
                let button = gtk::Button::builder()
                    .label(label)
                    .action_name(action)
                    .tooltip_text(tooltip)
                    .sensitive(!group.running)
                    .build();
                button.set_action_target_value(Some(&turn.to_variant()));
                button
            };
            let buttons = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .spacing(6)
                .homogeneous(true)
                .build();
            let what = |verb: &str| {
                if group.running {
                    "The turn is still running".to_owned()
                } else if group.named {
                    format!("{verb} every change of this group, in every file")
                } else {
                    format!("{verb} every change this turn alone made, in every file")
                }
            };
            // A named turn (Replace in Project, Rename Label, a quick fix) is not the agent's
            // (and "Reject All" below the groups rejects every change).
            let (keep, reject) = if group.named {
                ("Keep", "Reject")
            } else {
                ("Keep Turn", "Reject Turn")
            };
            buttons.append(&button(keep, "win.review-keep-turn", &what("Accept")));
            let reject = button(reject, "win.review-reject-turn", &what("Reject"));
            reject.add_css_class("destructive-action");
            buttons.append(&reject);
            header.append(&buttons);
        }
        GroupKind::Mixed => {
            header.append(
                &gtk::Label::builder()
                    .label("Several turns edited these lines: decide them one by one or per file.")
                    .css_classes(["dim-label", "caption"])
                    .xalign(0.0)
                    .wrap(true)
                    .build(),
            );
        }
        GroupKind::Other => {}
    }
    GroupHeader {
        root: header,
        title,
    }
}

fn update_diffstat(added_label: &gtk::Label, removed_label: &gtk::Label, added: u32, removed: u32) {
    added_label.set_label(&format!("+{added}"));
    added_label.set_visible(added > 0);
    removed_label.set_label(&format!("−{removed}"));
    removed_label.set_visible(removed > 0);
}

fn file_row(state: &Rc<WindowState>, group: &GroupModel, row: &RowModel) -> FileRowWidgets {
    let widget = adw::ActionRow::builder()
        .title(&row.title)
        .subtitle(&row.subtitle)
        .use_markup(false)
        .activatable(true)
        .tooltip_text(format!("{} — Show the first change", row.title))
        .build();
    let added = gtk::Label::builder()
        .css_classes(["success", "numeric", "caption"])
        .valign(gtk::Align::Center)
        .build();
    let removed = gtk::Label::builder()
        .css_classes(["error", "numeric", "caption"])
        .valign(gtk::Align::Center)
        .build();
    update_diffstat(&added, &removed, row.added, row.removed);
    let diffstat = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(4)
        .valign(gtk::Align::Center)
        .margin_end(2)
        .build();
    diffstat.append(&added);
    diffstat.append(&removed);
    widget.add_suffix(&diffstat);
    // A running turn's changes are decided once it has ended, as its header says ("· running").
    let running = matches!(row.group, Some(GroupKind::Turn(_))) && group.running;
    let (accept_tip, reject_tip) = match row.group {
        None => (
            "Accept all changes in this file",
            "Reject all changes in this file",
        ),
        // A named turn (Replace in Project, a quick fix) is not one the agent ran.
        Some(GroupKind::Turn(_)) if !group.named => (
            "Keep this turn's changes in this file",
            "Reject this turn's changes in this file",
        ),
        Some(_) => (
            "Accept these changes in this file",
            "Reject these changes in this file",
        ),
    };
    let button = |icon: &str, tooltip: &str, decision: Decision| {
        let button = gtk::Button::builder()
            .icon_name(icon)
            .tooltip_text(tooltip)
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .sensitive(!running)
            .build();
        button.update_property(&[gtk::accessible::Property::Label(&format!(
            "{tooltip}: {}",
            row.title
        ))]);
        let (state, path, kind) = (Rc::downgrade(state), row.path.clone(), row.group);
        button.connect_clicked(move |_| {
            let Some((state, doc)) = document(&state, &path) else {
                return;
            };
            match kind {
                Some(GroupKind::Turn(turn)) if review_ui::is_turn_running(&state, turn) => {
                    let label = review_ui::turn_label(&state, turn);
                    state.toast(&format!("{label} is still running; stop it first"));
                }
                Some(kind) => {
                    let ids = review_ui::group_hunks(&doc, kind);
                    review_ui::decide_hunks(&state, &doc, &ids, decision);
                }
                None => review_ui::decide_document(&state, &doc, decision),
            }
        });
        button
    };
    let accept = button("object-select-symbolic", accept_tip, Decision::Accept);
    let reject = button("edit-undo-symbolic", reject_tip, Decision::Reject);
    widget.add_suffix(&accept);
    widget.add_suffix(&reject);
    let (state, path, kind) = (Rc::downgrade(state), row.path.clone(), row.group);
    widget.connect_activated(move |_| {
        let Some((state, doc)) = document(&state, &path) else {
            return;
        };
        let ids = kind.map(|kind| review_ui::group_hunks(&doc, kind));
        let first = doc.review.borrow().as_ref().and_then(|r| {
            let mine = ids
                .as_ref()
                .and_then(|ids| ids.iter().filter_map(|id| r.hunk(*id)).next());
            mine.or_else(|| r.hunks().first())
                .map(|h| h.cur_lines.start)
        });
        if let Some(line) = first {
            state.sidebar.dismiss_overlay();
            review_ui::show_line(&state, &doc, line);
        }
    });
    FileRowWidgets {
        row: widget,
        added,
        removed,
        accept,
        reject,
        accept_tip,
        reject_tip,
    }
}

fn diff_fingerprint(docs: &[DocRef]) -> DiffFingerprint {
    docs.iter()
        .filter_map(|doc| {
            let review = doc.review.borrow();
            let baseline_len = review.as_ref()?.baseline().len();
            Some((doc.path().to_path_buf(), doc.version(), baseline_len))
        })
        .collect()
}

type DiffInputs = (Vec<(String, String, String)>, HashMap<String, PathBuf>);

fn collect_diff_inputs(state: &WindowState, docs: &[DocRef]) -> DiffInputs {
    let mut inputs = Vec::with_capacity(docs.len());
    let mut name_to_path = HashMap::with_capacity(docs.len());
    for doc in docs {
        let review = doc.review.borrow();
        if let Some(review) = review.as_ref() {
            let name = review_ui::relative_name(state, doc.path());
            name_to_path.insert(name.clone(), doc.path().to_path_buf());
            let baseline = review.baseline().to_owned();
            let current = doc.text();
            inputs.push((name, baseline, current));
        }
    }
    (inputs, name_to_path)
}

fn compute_unified_diff(inputs: &[(String, String, String)]) -> String {
    let mut text = String::new();
    for (name, baseline, current) in inputs {
        text.push_str(&lemma_review::unified_diff(name, baseline, current));
    }
    text
}

/// Parses `@@ -a,b +c,d @@` and returns the 0-based line number in the new document (`c - 1`).
fn parse_hunk_new_start(header: &str) -> Option<u32> {
    let after_plus = header.split('+').nth(1)?;
    let digits: String = after_plus
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    let one_based: u32 = digits.parse().ok()?;
    Some(one_based.saturating_sub(1))
}

/// Maps each line of a unified diff to its `(document_path, 0-based line)` jump target.
fn parse_diff_targets(
    text: &str,
    name_to_path: &HashMap<String, PathBuf>,
) -> Vec<Option<(PathBuf, u32)>> {
    let mut targets = Vec::new();
    let mut current_path: Option<PathBuf> = None;
    let mut cur_new_line: u32 = 0;
    for raw_line in text.split_inclusive('\n') {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        if let Some(rest) = line.strip_prefix("--- ") {
            let name = rest.strip_prefix("a/").unwrap_or(rest);
            current_path = name_to_path.get(name).cloned();
            cur_new_line = 0;
            targets.push(current_path.clone().map(|p| (p, 0)));
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            let name = rest.strip_prefix("b/").unwrap_or(rest);
            if let Some(path) = name_to_path.get(name) {
                current_path = Some(path.clone());
            }
            cur_new_line = 0;
            targets.push(current_path.clone().map(|p| (p, 0)));
        } else if line.starts_with("@@") {
            if let Some(start) = parse_hunk_new_start(line) {
                cur_new_line = start;
            }
            targets.push(current_path.clone().map(|p| (p, cur_new_line)));
        } else if line.starts_with('+') || line.starts_with(' ') {
            targets.push(current_path.clone().map(|p| (p, cur_new_line)));
            cur_new_line = cur_new_line.saturating_add(1);
        } else if line.starts_with('-') {
            targets.push(current_path.clone().map(|p| (p, cur_new_line)));
        } else {
            targets.push(None);
        }
    }
    targets
}

/// The window and its document of `path`, looked up when a row is used: rows stay while the
/// counts change, and the document of a path may be another one by then.
fn document(state: &Weak<WindowState>, path: &Path) -> Option<(Rc<WindowState>, DocRef)> {
    let state = state.upgrade()?;
    let doc = state.workspace.get(path)?;
    Some((state, doc))
}

/// Called once per window; fills `state.sidebar.changes` and registers the panel with the review
/// controller.
pub fn install(state: &Rc<WindowState>) {
    let panel = ChangesPanel::new(state);
    state.sidebar.changes.set_child(Some(panel.widget()));
    if let Some(review) = state.review.get() {
        review.set_changes_panel(panel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_diff_targets_tracks_files_hunks_and_lines() {
        let diff = "\
--- a/sec/proof.tex
+++ b/sec/proof.tex
@@ -10,3 +12,4 @@
 context
-old
+new1
+new2
";
        let mut map = HashMap::new();
        let path = PathBuf::from("/proj/sec/proof.tex");
        map.insert("sec/proof.tex".to_owned(), path.clone());
        let targets = parse_diff_targets(diff, &map);
        assert_eq!(
            targets,
            vec![
                Some((path.clone(), 0)),  // ---
                Some((path.clone(), 0)),  // +++
                Some((path.clone(), 11)), // @@ +12 -> 0-based 11
                Some((path.clone(), 11)), // context -> 11, next 12
                Some((path.clone(), 12)), // -old -> stays at 12
                Some((path.clone(), 12)), // +new1 -> 12, next 13
                Some((path, 13)),         // +new2 -> 13, next 14
            ]
        );
    }
}
