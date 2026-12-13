//! The local-history timeline.
//!
//! `win.history` ("Local History…" in the main menu's file section) opens a dialog over the
//! window:
//!
//! - **Files:** a drop-down in the sidebar's header lists every file of the project that has
//!   snapshots (`index.jsonl` of `agent::history::project_dir`, read on the jobs thread after
//!   [`history::flush`]): the open documents first, then the other files, then the files deleted
//!   since their last snapshot (marked "Deleted"). It starts at the active document.
//! - **Snapshots:** [`history::entries`] of that file, newest first, grouped by day, each with
//!   its time and reason (saved, before agent turn N, before a reject); those that hold the
//!   current text say so ("same as now", known from their hash). The newest snapshot that
//!   differs from the current text is selected first.
//! - **Preview:** the selected snapshot against the current text (the live buffer when the file
//!   is open, else the file; nothing for a deleted file) as a unified diff in the editor's font,
//!   coloured like the review: red lines are current text a restore removes, green lines are
//!   what it brings back. The header says when and why the snapshot was taken and how many
//!   lines a restore adds and removes (`+12 −3`). Diffs are computed on the jobs thread; the newest
//!   selection wins. Very long diffs are cut after [`MAX_PREVIEW_LINES`]. A snapshot whose text
//!   differs from now only in its line breaks has the same text: the page says how the line
//!   breaks differ (a diff would mark every line, none of them visibly changed, and a restore
//!   make a hunk of each), and there is nothing to restore.
//! - **Restore as Hunks** opens the file and applies the snapshot as reviewable hunks
//!   ([`history::restore`]): every change can be accepted or rejected, and rejecting them all
//!   gives the current text back. A deleted file comes back as a new file under review
//!   (rejecting it moves it to the trash again). The cursor goes to the first hunk.
//!
//! M2's "Restore from History…" (`win.history-restore`, a plain list) stays as it was.
//!
//! Hooks: [`install`] once per window (the menu item); [`show`] is the action. Tests:
//! [`timeline`] gives the open dialog's [`Timeline`].

use crate::agent::history::{self, HistoryEntry, HistoryReason};
use crate::editor::review_overlay::Palette;
use crate::review_ui;
use crate::window::WindowState;
use crate::workspace::normalize;
use adw::prelude::*;
use lemma_core::fnv1a64;
use serde::Deserialize;
use sourceview5::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

/// The preview shows at most this many diff lines.
pub const MAX_PREVIEW_LINES: usize = 4000;

/// One file of the drop-down.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryFile {
    pub path: PathBuf,
    /// False for a file deleted since its last snapshot.
    pub exists: bool,
}

/// Adds "Local History…" and "Project Diff History…" to the main menu's file section and
/// registers `win.project-history` (Ctrl+Alt+H).
pub fn install(state: &Rc<WindowState>) {
    let action = gio::SimpleAction::new("project-history", None);
    let weak = Rc::downgrade(state);
    action.connect_activate(move |_, _| {
        if let Some(state) = weak.upgrade() {
            show_project(&state);
        }
    });
    state.window.add_action(&action);
    crate::app::describe_action(
        "win.project-history",
        "Project Diff History",
        crate::app::ShortcutGroup::Review,
        None,
    );
    crate::app::set_default_accels(state, &[("win.project-history", &["<Control><Alt>h"])]);
    state
        .header
        .menu_files
        .append(Some("_Local History…"), Some("win.history"));
    state
        .header
        .menu_files
        .append(Some("Project Diff _History…"), Some("win.project-history"));
}

/// `win.history`: opens the timeline at the active document.
pub fn show(state: &Rc<WindowState>) {
    let path = state
        .active_editor()
        .map(|e| e.document().path().to_path_buf());
    show_for(state, path.as_deref());
}

/// `win.project-history` (Ctrl+Alt+H): opens the timeline in project-wide chronological mode
/// showing step-by-step diffs across all files.
pub fn show_project(state: &Rc<WindowState>) {
    if let Some(open) = timeline(state) {
        open.set_project_mode(true);
        open.set_step_diff(true);
        open.dialog.present(Some(&state.window));
        return;
    }
    if state.paths.is_none() {
        state.toast("Local history is not available (no home directory)");
        return;
    }
    let timeline = Timeline::new(state);
    timeline.filling.set(true);
    timeline.project_mode.set(true);
    timeline.step_diff.set(true);
    timeline.scope_group.set_active_name(Some(SCOPE_ALL));
    timeline.diff_group.set_active_name(Some(DIFF_PREV));
    timeline.dropdown_revealer.set_reveal_child(false);
    timeline.dropdown.set_sensitive(false);
    timeline.update_restore_button(false, false);
    timeline.filling.set(false);
    TIMELINES.with(|list| list.borrow_mut().push(timeline.clone()));
    timeline.dialog.present(Some(&state.window));
    let t = timeline.clone();
    timeline.run(async move { t.load_project().await });
}

/// Opens the timeline at `path` (or at the first file with snapshots); an open one is shown
/// again.
pub fn show_for(state: &Rc<WindowState>, path: Option<&Path>) {
    if let Some(open) = timeline(state) {
        if open.is_project_mode() {
            open.filling.set(true);
            open.project_mode.set(false);
            open.scope_group.set_active_name(Some(SCOPE_FILE));
            open.dropdown_revealer.set_reveal_child(true);
            open.update_restore_button(false, false);
            open.filling.set(false);
            let wanted = path.map(normalize);
            let t = open.clone();
            open.run(async move { t.load_files(wanted).await });
        } else if let Some(path) = path {
            open.select_file(path);
        }
        open.dialog.present(Some(&state.window));
        return;
    }
    if state.paths.is_none() {
        state.toast("Local history is not available (no home directory)");
        return;
    }
    let timeline = Timeline::new(state);
    TIMELINES.with(|list| list.borrow_mut().push(timeline.clone()));
    timeline.dialog.present(Some(&state.window));
    let path = path.map(normalize);
    let t = timeline.clone();
    timeline.run(async move { t.load_files(path).await });
}

/// The timeline open over `state`'s window (tests).
pub fn timeline(state: &WindowState) -> Option<Rc<Timeline>> {
    TIMELINES.with(|list| {
        list.borrow()
            .iter()
            .find(|t| std::ptr::eq(t.state.as_ptr(), state))
            .cloned()
    })
}

thread_local! {
    static TIMELINES: RefCell<Vec<Rc<Timeline>>> = const { RefCell::new(Vec::new()) };
    /// How long a preview loads before the spinner shows (see [`set_spinner_delay`]).
    static SPINNER_DELAY: Cell<std::time::Duration> =
        const { Cell::new(std::time::Duration::from_millis(150)) };
}

/// Shows the spinner of a loading preview after `delay` instead of 150 ms (tests: a slow load,
/// with `Duration::ZERO`).
pub fn set_spinner_delay(delay: std::time::Duration) {
    SPINNER_DELAY.with(|d| d.set(delay));
}

/// One chronological event across one or more files in Project Timeline mode.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ProjectEvent {
    unix: u64,
    reason: HistoryReason,
    /// Snapshots belonging to this event (one per file, in path order).
    entries: Vec<HistoryEntry>,
}

/// What the preview shows for the selected snapshot or project event.
struct Selected {
    /// One entry in single-file mode, or every file's entry in Project Timeline mode.
    entries: Vec<HistoryEntry>,
    /// It equals the current text (nothing to restore).
    same: bool,
}

const SCOPE_FILE: &str = "file";
const SCOPE_ALL: &str = "all";
const REASON_ALL: &str = "all";
const REASON_AGENT: &str = "agent";
const DIFF_CURRENT: &str = "current";
const DIFF_PREV: &str = "previous";

/// The open timeline dialog.
pub struct Timeline {
    state: Weak<WindowState>,
    pub dialog: adw::Dialog,
    files_model: gtk::StringList,
    files: RefCell<Vec<HistoryFile>>,
    /// Precomputed display names of deleted files for O(1) lookup in the dropdown factory.
    deleted_names: RefCell<HashSet<String>>,
    dropdown: gtk::DropDown,
    dropdown_revealer: gtk::Revealer,
    scope_group: adw::ToggleGroup,
    reason_group: adw::ToggleGroup,
    diff_group: adw::ToggleGroup,
    prev_hunk: gtk::Button,
    next_hunk: gtk::Button,
    list: gtk::ListBox,
    /// Filtered entries currently listed in single-file mode.
    entries: RefCell<Vec<HistoryEntry>>,
    /// All unfiltered entries of the selected file (for instant re-filtering and step diffs).
    all_file_entries: RefCell<Vec<HistoryEntry>>,
    current_file_path: RefCell<Option<PathBuf>>,
    /// All project snapshots (newest first), used in Project Timeline mode and for Step Diff.
    all_entries: RefCell<Rc<Vec<HistoryEntry>>>,
    /// Filtered grouped project events currently listed when `project_mode` is true.
    project_events: RefCell<Vec<ProjectEvent>>,
    /// All unfiltered grouped project events.
    all_project_events: RefCell<Vec<ProjectEvent>>,
    project_mode: Cell<bool>,
    agent_only: Cell<bool>,
    step_diff: Cell<bool>,
    /// Currently selected row index in `list`.
    selected_index: Cell<Option<usize>>,
    title: adw::WindowTitle,
    restore_button: gtk::Button,
    banner: adw::Banner,
    stack: gtk::Stack,
    empty: adw::StatusPage,
    same: adw::StatusPage,
    error: adw::StatusPage,
    preview: sourceview5::View,
    buffer: sourceview5::Buffer,
    /// 0-based buffer line indices of each `@@` hunk header in the current preview.
    hunk_lines: RefCell<Vec<i32>>,
    /// Index into `hunk_lines` of the hunk jumped to last.
    current_hunk: Cell<Option<usize>>,
    /// The current text of the selected file (`None` while it is read).
    current: RefCell<Option<String>>,
    selected: RefCell<Option<Selected>>,
    /// Bumped by every selection: older loads are dropped.
    generation: Cell<u64>,
    /// Loads running.
    busy: Cell<u32>,
    /// Set while the drop-down or toggles are updated programmatically.
    filling: Cell<bool>,
    style_handler: RefCell<Option<glib::SignalHandlerId>>,
}

impl Timeline {
    fn new(state: &Rc<WindowState>) -> Rc<Self> {
        let files_model = gtk::StringList::new(&[]);
        let dropdown = gtk::DropDown::builder()
            .model(&files_model)
            .enable_search(true)
            .expression(gtk::PropertyExpression::new(
                gtk::StringObject::static_type(),
                None::<gtk::Expression>,
                "string",
            ))
            .tooltip_text("File")
            .hexpand(true)
            .build();
        dropdown.update_property(&[gtk::accessible::Property::Label("History file")]);
        let dropdown_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(0)
            .build();
        let dropdown_wrap = gtk::Box::builder()
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(10)
            .margin_end(10)
            .build();
        dropdown_wrap.append(&dropdown);
        dropdown_box.append(&dropdown_wrap);
        dropdown_box.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        let dropdown_revealer = gtk::Revealer::builder()
            .child(&dropdown_box)
            .transition_type(gtk::RevealerTransitionType::SlideDown)
            .reveal_child(true)
            .build();
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::Single)
            .css_classes(["navigation-sidebar"])
            .build();
        list.update_property(&[gtk::accessible::Property::Label("Snapshots")]);
        list.set_placeholder(Some(
            &gtk::Label::builder()
                .label("No snapshots")
                .css_classes(["dim-label"])
                .margin_top(24)
                .build(),
        ));
        let list_scroller = gtk::ScrolledWindow::builder()
            .child(&list)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .build();
        let scope_group = adw::ToggleGroup::builder().homogeneous(true).build();
        scope_group.add(
            adw::Toggle::builder()
                .name(SCOPE_FILE)
                .label("This File")
                .tooltip("Show snapshots for a single file")
                .build(),
        );
        scope_group.add(
            adw::Toggle::builder()
                .name(SCOPE_ALL)
                .label("All Files")
                .tooltip("Show chronological diff history across all project files")
                .build(),
        );
        scope_group.set_active_name(Some(SCOPE_FILE));
        scope_group
            .upcast_ref::<gtk::Widget>()
            .update_property(&[gtk::accessible::Property::Label("History scope")]);
        let sidebar_header = adw::HeaderBar::builder()
            .show_end_title_buttons(false)
            .title_widget(&scope_group)
            .build();
        let reason_group = adw::ToggleGroup::builder()
            .homogeneous(true)
            .hexpand(true)
            .build();
        reason_group.add(
            adw::Toggle::builder()
                .name(REASON_ALL)
                .label("All")
                .tooltip("Show all snapshots")
                .build(),
        );
        reason_group.add(
            adw::Toggle::builder()
                .name(REASON_AGENT)
                .label("Agent & Reviews")
                .tooltip("Show only agent turns and review actions")
                .build(),
        );
        reason_group.set_active_name(Some(REASON_ALL));
        reason_group
            .upcast_ref::<gtk::Widget>()
            .update_property(&[gtk::accessible::Property::Label("Snapshot filter")]);
        let reason_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(0)
            .build();
        let reason_wrap = gtk::Box::builder()
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(10)
            .margin_end(10)
            .build();
        reason_wrap.append(&reason_group);
        reason_box.append(&reason_wrap);
        reason_box.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        let sidebar = adw::ToolbarView::new();
        sidebar.add_top_bar(&sidebar_header);
        sidebar.add_top_bar(&dropdown_revealer);
        sidebar.add_top_bar(&reason_box);
        sidebar.set_content(Some(&list_scroller));

        let title = adw::WindowTitle::new("Local History", "");
        let diff_group = adw::ToggleGroup::builder().homogeneous(false).build();
        diff_group.add(
            adw::Toggle::builder()
                .name(DIFF_CURRENT)
                .label("vs Current")
                .tooltip("Compare each snapshot against the current file")
                .build(),
        );
        diff_group.add(
            adw::Toggle::builder()
                .name(DIFF_PREV)
                .label("vs Previous")
                .tooltip("Compare each snapshot against the previous snapshot")
                .build(),
        );
        diff_group.set_active_name(Some(DIFF_CURRENT));
        diff_group
            .upcast_ref::<gtk::Widget>()
            .update_property(&[gtk::accessible::Property::Label("Diff comparison")]);
        let prev_hunk = gtk::Button::builder()
            .icon_name("go-up-symbolic")
            .tooltip_text("Previous Hunk")
            .sensitive(false)
            .valign(gtk::Align::Center)
            .build();
        prev_hunk.update_property(&[gtk::accessible::Property::Label("Previous Hunk")]);
        let next_hunk = gtk::Button::builder()
            .icon_name("go-down-symbolic")
            .tooltip_text("Next Hunk")
            .sensitive(false)
            .valign(gtk::Align::Center)
            .build();
        next_hunk.update_property(&[gtk::accessible::Property::Label("Next Hunk")]);
        let hunk_nav = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .css_classes(["linked"])
            .valign(gtk::Align::Center)
            .build();
        hunk_nav.append(&prev_hunk);
        hunk_nav.append(&next_hunk);
        let restore_button = gtk::Button::builder()
            .label("_Restore as Hunks")
            .use_underline(true)
            .tooltip_text("Select a snapshot that differs from the current file")
            .css_classes(["suggested-action"])
            .sensitive(false)
            .build();
        let content_header = adw::HeaderBar::builder()
            .show_start_title_buttons(false)
            .title_widget(&title)
            .build();
        content_header.pack_start(&diff_group);
        content_header.pack_start(&hunk_nav);
        content_header.pack_end(&restore_button);
        let banner = adw::Banner::builder()
            .title("Lemma is not recording local history in this window")
            .revealed(false)
            .build();

        let buffer = sourceview5::Buffer::new(None::<&gtk::TextTagTable>);
        buffer.set_highlight_matching_brackets(false);
        let preview = sourceview5::View::builder()
            .buffer(&buffer)
            .editable(false)
            .cursor_visible(false)
            .monospace(true)
            .wrap_mode(gtk::WrapMode::None)
            .left_margin(12)
            .right_margin(12)
            .top_margin(8)
            .bottom_margin(24)
            .css_classes(["lemma-editor", "lemma-history-preview"])
            .build();
        preview
            .upcast_ref::<gtk::Widget>()
            .update_property(&[gtk::accessible::Property::Label("Snapshot diff preview")]);
        let preview_scroller = gtk::ScrolledWindow::builder()
            .child(&preview)
            .vexpand(true)
            .hexpand(true)
            .build();
        let status = |icon: &str, title: &str| {
            adw::StatusPage::builder()
                .icon_name(icon)
                .title(title)
                .css_classes(["compact"])
                .build()
        };
        let empty = status("document-open-recent-symbolic", "No History Yet");
        let same = status("object-select-symbolic", "Same as Now");
        let error = status("dialog-warning-symbolic", "Cannot Show This Snapshot");
        let pick = status("document-open-recent-symbolic", "No Snapshot Selected");
        let spinner = adw::Spinner::builder()
            .width_request(32)
            .height_request(32)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build();
        let stack = gtk::Stack::new();
        stack.add_named(&spinner, Some("loading"));
        stack.add_named(&preview_scroller, Some("preview"));
        stack.add_named(&empty, Some("empty"));
        stack.add_named(&same, Some("same"));
        stack.add_named(&error, Some("error"));
        stack.add_named(&pick, Some("pick"));
        stack.set_visible_child_name("loading");
        let content = adw::ToolbarView::new();
        content.add_top_bar(&content_header);
        content.add_top_bar(&banner);
        content.set_content(Some(&stack));

        let split = adw::OverlaySplitView::builder()
            .sidebar(&sidebar)
            .content(&content)
            .min_sidebar_width(250.0)
            .max_sidebar_width(320.0)
            .sidebar_width_fraction(0.3)
            .collapsed(false)
            .build();
        let dialog = adw::Dialog::builder()
            .title("Local History")
            .content_width(920)
            .content_height(600)
            .child(&split)
            .build();
        let timeline = Rc::new(Self {
            state: Rc::downgrade(state),
            dialog,
            files_model,
            files: RefCell::new(Vec::new()),
            deleted_names: RefCell::new(HashSet::new()),
            dropdown,
            dropdown_revealer,
            scope_group,
            reason_group,
            diff_group,
            prev_hunk,
            next_hunk,
            list,
            entries: RefCell::new(Vec::new()),
            all_file_entries: RefCell::new(Vec::new()),
            current_file_path: RefCell::new(None),
            all_entries: RefCell::new(Rc::new(Vec::new())),
            project_events: RefCell::new(Vec::new()),
            all_project_events: RefCell::new(Vec::new()),
            project_mode: Cell::new(false),
            agent_only: Cell::new(false),
            step_diff: Cell::new(false),
            selected_index: Cell::new(None),
            title,
            restore_button,
            banner,
            stack,
            empty,
            same,
            error,
            preview,
            buffer,
            hunk_lines: RefCell::new(Vec::new()),
            current_hunk: Cell::new(None),
            current: RefCell::new(None),
            selected: RefCell::new(None),
            generation: Cell::new(0),
            busy: Cell::new(0),
            filling: Cell::new(false),
            style_handler: RefCell::new(None),
        });
        timeline.banner.set_revealed(!state.config.history.enabled);
        timeline.connect();
        timeline.restyle();
        timeline
    }

    fn connect(self: &Rc<Self>) {
        let factory = gtk::SignalListItemFactory::new();
        let weak = Rc::downgrade(self);
        factory.connect_setup(|_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().expect("a list item");
            let name = gtk::Label::builder()
                .xalign(0.0)
                .ellipsize(pango::EllipsizeMode::Start)
                .max_width_chars(28)
                .build();
            let deleted = gtk::Label::builder()
                .label("Deleted")
                .css_classes(["caption", "dim-label"])
                .visible(false)
                .build();
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.append(&name);
            row.append(&deleted);
            item.set_child(Some(&row));
        });
        factory.connect_bind(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().expect("a list item");
            let (Some(row), Some(timeline)) = (item.child(), weak.upgrade()) else {
                return;
            };
            let Some(name) = row.first_child().and_downcast::<gtk::Label>() else {
                return;
            };
            let Some(deleted) = name.next_sibling() else {
                return;
            };
            // The popup's list is filtered by the search: find the file by its name.
            let Some(shown) = item.item().and_downcast::<gtk::StringObject>() else {
                return;
            };
            let shown = shown.string();
            let is_deleted = timeline.deleted_names.borrow().contains(shown.as_str());
            name.set_label(&shown);
            deleted.set_visible(is_deleted);
        });
        self.dropdown.set_factory(Some(&factory));

        let weak = Rc::downgrade(self);
        self.scope_group.connect_active_name_notify(move |group| {
            if let Some(timeline) = weak.upgrade()
                && !timeline.filling.get()
            {
                let on = group.active_name().as_deref() == Some(SCOPE_ALL);
                timeline.project_mode.set(on);
                timeline.dropdown_revealer.set_reveal_child(!on);
                let files_len = timeline.files.borrow().len();
                timeline.dropdown.set_sensitive(!on && files_len > 1);
                timeline.update_restore_button(false, false);
                let t = timeline.clone();
                if on {
                    timeline.run(async move { t.load_project().await });
                } else {
                    let wanted = timeline.selected_file().map(|f| f.path).or_else(|| {
                        timeline
                            .state
                            .upgrade()
                            .and_then(|s| s.active_editor())
                            .map(|e| e.document().path().to_path_buf())
                    });
                    timeline.run(async move { t.load_files(wanted).await });
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.reason_group.connect_active_name_notify(move |group| {
            if let Some(timeline) = weak.upgrade()
                && !timeline.filling.get()
            {
                let agent_only = group.active_name().as_deref() == Some(REASON_AGENT);
                timeline.agent_only.set(agent_only);
                if timeline.project_mode.get() {
                    timeline.populate_project_list();
                } else {
                    timeline.populate_file_list();
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.prev_hunk.connect_clicked(move |_| {
            if let Some(timeline) = weak.upgrade() {
                timeline.jump_hunk(false);
            }
        });
        let weak = Rc::downgrade(self);
        self.next_hunk.connect_clicked(move |_| {
            if let Some(timeline) = weak.upgrade() {
                timeline.jump_hunk(true);
            }
        });
        let weak = Rc::downgrade(self);
        self.diff_group.connect_active_name_notify(move |group| {
            if let Some(timeline) = weak.upgrade()
                && !timeline.filling.get()
            {
                timeline
                    .step_diff
                    .set(group.active_name().as_deref() == Some(DIFF_PREV));
                if let Some(index) = timeline.selected_index.get() {
                    let t = timeline.clone();
                    if timeline.project_mode.get() {
                        timeline.run(async move { t.load_project_preview(index).await });
                    } else {
                        timeline.run(async move { t.load_preview(index).await });
                    }
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.dropdown.connect_selected_notify(move |dropdown| {
            if let Some(timeline) = weak.upgrade()
                && !timeline.filling.get()
                && !timeline.project_mode.get()
            {
                let file = timeline
                    .files
                    .borrow()
                    .get(dropdown.selected() as usize)
                    .cloned();
                if let Some(file) = file {
                    let t = timeline.clone();
                    timeline.run(async move { t.load_entries(file).await });
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.list.set_header_func(move |row, before| {
            let Some(timeline) = weak.upgrade() else {
                return;
            };
            let unix_of = |row: &gtk::ListBoxRow| -> Option<u64> {
                let idx = usize::try_from(row.index()).ok()?;
                if timeline.project_mode.get() {
                    timeline.project_events.borrow().get(idx).map(|e| e.unix)
                } else {
                    timeline.entries.borrow().get(idx).map(|e| e.unix)
                }
            };
            let day = |row: &gtk::ListBoxRow| unix_of(row).map(day_key);
            let this = day(row);
            if this.is_some() && before.and_then(day) != this {
                let label = gtk::Label::builder()
                    .label(unix_of(row).map_or_else(String::new, day_label))
                    .xalign(0.0)
                    .css_classes(["caption-heading", "dim-label"])
                    .margin_top(if row.index() == 0 { 6 } else { 14 })
                    .margin_bottom(4)
                    .margin_start(12)
                    .build();
                row.set_header(Some(&label));
            } else {
                row.set_header(None::<&gtk::Widget>);
            }
        });
        let weak = Rc::downgrade(self);
        self.list.connect_row_selected(move |_, row| {
            let Some(timeline) = weak.upgrade() else {
                return;
            };
            if let Some(row) = row {
                let index = usize::try_from(row.index()).unwrap_or(usize::MAX);
                timeline.selected_index.set(Some(index));
                let t = timeline.clone();
                if timeline.project_mode.get() {
                    timeline.run(async move { t.load_project_preview(index).await });
                } else {
                    timeline.run(async move { t.load_preview(index).await });
                }
            } else if !timeline.filling.get() {
                timeline.generation.set(timeline.generation.get() + 1);
                timeline.selected_index.set(None);
                timeline.selected.replace(None);
                timeline.update_restore_button(false, false);
                timeline.clear_hunk_nav();
                timeline.title.set_subtitle("");
                timeline.stack.set_visible_child_name("pick");
            }
        });
        let weak = Rc::downgrade(self);
        self.restore_button.connect_clicked(move |_| {
            if let Some(timeline) = weak.upgrade() {
                glib::spawn_future_local(async move {
                    let _ = timeline.restore().await;
                });
            }
        });
        let weak = Rc::downgrade(self);
        let handler = adw::StyleManager::default().connect_dark_notify(move |_| {
            if let Some(timeline) = weak.upgrade() {
                timeline.restyle();
            }
        });
        self.style_handler.replace(Some(handler));
        let weak = Rc::downgrade(self);
        self.dialog.connect_closed(move |_| {
            if let Some(timeline) = weak.upgrade() {
                timeline.closed();
            }
        });
    }

    /// Runs `load` (a load of the dialog), counted in [`Timeline::is_busy`] from now on.
    fn run(self: &Rc<Self>, load: impl std::future::Future<Output = ()> + 'static) {
        self.busy.set(self.busy.get() + 1);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            load.await;
            if let Some(timeline) = weak.upgrade() {
                timeline.busy.set(timeline.busy.get().saturating_sub(1));
            }
        });
    }

    fn closed(&self) {
        if let Some(handler) = self.style_handler.take() {
            adw::StyleManager::default().disconnect(handler);
        }
        // Loads still running find nothing to update.
        self.generation.set(self.generation.get() + 1);
        TIMELINES.with(|list| {
            list.borrow_mut()
                .retain(|t| !std::ptr::eq(Rc::as_ptr(t), self))
        });
    }

    fn display_name(&self, path: &Path) -> String {
        match self.state.upgrade() {
            Some(state) => review_ui::relative_name(&state, path),
            None => path.display().to_string(),
        }
    }

    fn clear_hunk_nav(&self) {
        self.hunk_lines.borrow_mut().clear();
        self.current_hunk.set(None);
        self.prev_hunk.set_sensitive(false);
        self.next_hunk.set_sensitive(false);
    }

    fn jump_hunk(&self, forward: bool) {
        let lines = self.hunk_lines.borrow();
        let n = lines.len();
        if n == 0 {
            return;
        }
        let next = match self.current_hunk.get() {
            Some(i) if forward => (i + 1) % n,
            Some(i) => (i + n - 1) % n,
            None if forward => 0,
            None => n - 1,
        };
        self.current_hunk.set(Some(next));
        let line = lines[next];
        if let Some(mut iter) = self.buffer.iter_at_line(line) {
            self.buffer.place_cursor(&iter);
            self.preview.scroll_to_iter(&mut iter, 0.0, true, 0.0, 0.15);
        }
    }

    fn update_restore_button(&self, enabled: bool, same: bool) {
        self.restore_button.set_sensitive(enabled);
        let project = self.project_mode.get();
        let tooltip = match (enabled, project, same) {
            (true, true, _) => "Apply this event's snapshots as changes to review",
            (true, false, _) => "Apply this snapshot as changes to review",
            (false, true, true) => "This snapshot already matches the current files",
            (false, false, true) => "This snapshot already matches the current file",
            (false, true, false) => "Select a snapshot that differs from the current files",
            (false, false, false) => "Select a snapshot that differs from the current file",
        };
        self.restore_button.set_tooltip_text(Some(tooltip));
    }

    // ----- loading -----

    /// Lists the files with snapshots and selects `wanted` (else the first).
    async fn load_files(self: &Rc<Self>, wanted: Option<PathBuf>) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let files = history_files(&state, wanted.as_deref()).await;
        self.filling.set(true);
        let mut deleted = HashSet::new();
        let names: Vec<String> = files
            .iter()
            .map(|f| {
                let name = self.display_name(&f.path);
                if !f.exists {
                    deleted.insert(name.clone());
                }
                name
            })
            .collect();
        self.deleted_names.replace(deleted);
        self.files.replace(files.clone());
        let old = self.files_model.n_items();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        self.files_model.splice(0, old, &names);
        let index = wanted
            .as_ref()
            .and_then(|w| files.iter().position(|f| &f.path == w))
            .unwrap_or(0);
        if !files.is_empty() {
            self.dropdown.set_selected(index as u32);
        }
        self.filling.set(false);
        self.dropdown.set_sensitive(files.len() > 1);
        match files.get(index).cloned() {
            Some(file) => {
                self.load_entries(file).await;
                // The keyboard starts in the list (Up and Down go through the snapshots).
                if let Some(row) = self.list.selected_row() {
                    row.grab_focus();
                }
            }
            None => {
                self.show_empty(None);
                self.update_restore_button(false, false);
            }
        }
    }

    /// Lists the snapshots of `file` and selects the newest.
    async fn load_entries(self: &Rc<Self>, file: HistoryFile) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        self.stack.set_visible_child_name("loading");
        self.update_restore_button(false, false);
        self.clear_hunk_nav();
        self.selected.replace(None);
        self.current.replace(None);
        self.current_file_path.replace(Some(file.path.clone()));
        let entries = history::entries(&state, &file.path).await;
        let current = current_text(&state, &file.path).await;
        if self.generation.get() != generation {
            return;
        }
        self.current.replace(Some(current));
        self.all_file_entries.replace(entries);
        self.populate_file_list();
    }

    fn populate_file_list(&self) {
        let agent_only = self.agent_only.get();
        let now = self
            .current
            .borrow()
            .as_deref()
            .map(|c| fnv1a64(&[c.as_bytes()]));
        let entries: Vec<HistoryEntry> = self
            .all_file_entries
            .borrow()
            .iter()
            .filter(|e| matches_reason_filter(e.reason, agent_only))
            .cloned()
            .collect();
        self.filling.set(true);
        self.list.remove_all();
        self.filling.set(false);
        self.entries.replace(entries.clone());
        for entry in &entries {
            self.list.append(&entry_row(entry, now == Some(entry.hash)));
        }
        if entries.is_empty() {
            let path = self.current_file_path.borrow().clone();
            if agent_only && !self.all_file_entries.borrow().is_empty() {
                self.show_filtered_empty();
            } else {
                self.show_empty(path.as_deref());
            }
            return;
        }
        // The newest snapshot that differs from now (the newest is usually the last save).
        let first = entries
            .iter()
            .position(|e| now != Some(e.hash))
            .unwrap_or(0);
        if let Some(row) = i32::try_from(first)
            .ok()
            .and_then(|i| self.list.row_at_index(i))
        {
            // Selecting it loads the preview.
            self.list.select_row(Some(&row));
        }
    }

    fn show_filtered_empty(&self) {
        self.clear_hunk_nav();
        self.update_restore_button(false, false);
        self.selected.replace(None);
        self.selected_index.set(None);
        self.empty
            .set_description(Some("No agent or review snapshots match this filter."));
        self.title.set_subtitle("");
        self.stack.set_visible_child_name("empty");
    }

    fn show_empty(&self, path: Option<&Path>) {
        self.clear_hunk_nav();
        let description = match path {
            Some(path) => format!(
                "Lemma keeps a copy of {} each time it is saved and before every agent turn.",
                glib::markup_escape_text(
                    &path
                        .file_name()
                        .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
                )
            ),
            None => "Lemma keeps a copy of each file of the project when it is saved and \
                     before every agent turn."
                .to_owned(),
        };
        self.empty.set_description(Some(&description));
        if let Some(path) = path {
            self.title.set_title(&self.display_name(path));
        }
        self.title.set_subtitle("");
        self.stack.set_visible_child_name("empty");
    }

    /// Loads the project-wide chronological diff history across all files.
    async fn load_project(self: &Rc<Self>) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        self.stack.set_visible_child_name("loading");
        self.update_restore_button(false, false);
        self.clear_hunk_nav();
        self.selected.replace(None);
        self.selected_index.set(None);
        history::flush(&state).await;
        let all = history::all_entries(&state).await;
        if self.generation.get() != generation {
            return;
        }
        let events = group_project_events(&all);
        self.all_entries.replace(Rc::new(all));
        self.all_project_events.replace(events);
        self.populate_project_list();
    }

    fn populate_project_list(&self) {
        let agent_only = self.agent_only.get();
        let events: Vec<ProjectEvent> = self
            .all_project_events
            .borrow()
            .iter()
            .filter(|e| matches_reason_filter(e.reason, agent_only))
            .cloned()
            .collect();
        self.filling.set(true);
        self.list.remove_all();
        self.filling.set(false);
        self.project_events.replace(events.clone());
        for event in &events {
            self.list.append(&project_event_row(self, event));
        }
        if events.is_empty() {
            self.title.set_title("Project Diff History");
            if agent_only && !self.all_project_events.borrow().is_empty() {
                self.show_filtered_empty();
            } else {
                self.show_empty(None);
            }
            return;
        }
        if let Some(row) = self.list.row_at_index(0) {
            self.list.select_row(Some(&row));
            row.grab_focus();
        }
    }

    /// Shows the diff of project event `index` across every file it touched.
    async fn load_project_preview(self: &Rc<Self>, index: usize) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let Some(event) = self.project_events.borrow().get(index).cloned() else {
            return;
        };
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        self.update_restore_button(false, false);
        self.selected.replace(None);
        let spinner = SpinnerGuard::arm(self, generation);
        let step_diff = self.step_diff.get();
        let all = self.all_entries.borrow().clone();
        let mut pairs: Vec<(String, String, String)> = Vec::with_capacity(event.entries.len());
        let mut any_differs_from_current = false;
        let mut load_err: Option<String> = None;
        for entry in &event.entries {
            let snapshot = match history::load(&state, entry).await {
                Ok(text) => text,
                Err(e) => {
                    load_err = Some(e);
                    break;
                }
            };
            let current = current_text(&state, &entry.path).await;
            if texts_differ(&current, &snapshot) {
                any_differs_from_current = true;
            }
            let base = if step_diff {
                match previous_distinct_entry(&all, entry) {
                    Some(prev) => history::load(&state, prev).await.unwrap_or_default(),
                    None => String::new(),
                }
            } else {
                current
            };
            pairs.push((self.display_name(&entry.path), base, snapshot));
        }
        let diff = match load_err {
            Some(e) => Err(e),
            None => gio::spawn_blocking(move || compare_multi(&pairs))
                .await
                .map_err(|_| "computing the differences failed".to_owned()),
        };
        drop(spinner);
        if self.generation.get() != generation {
            return;
        }
        let when = time_label(event.unix);
        let reason = event.reason.label();
        let files_note = if event.entries.len() == 1 {
            self.display_name(&event.entries[0].path)
        } else {
            format!("{} files", event.entries.len())
        };
        match diff {
            Err(e) => {
                self.clear_hunk_nav();
                self.error
                    .set_description(Some(&glib::markup_escape_text(&e)));
                self.title.set_title(&when);
                self.title.set_subtitle(&format!("{reason} · {files_note}"));
                self.stack.set_visible_child_name("error");
            }
            Ok(preview) => {
                let empty_diff = preview.lines == 0;
                if empty_diff {
                    self.clear_hunk_nav();
                    let description = if step_diff {
                        "No text difference from the previous snapshot."
                    } else {
                        "This snapshot has the same text as the files now; there is nothing to \
                         restore."
                    };
                    self.same.set_description(Some(description));
                    self.title.set_title(&when);
                    self.title.set_subtitle(&format!("{reason} · {files_note}"));
                    self.stack.set_visible_child_name("same");
                } else {
                    self.title.set_title(&when);
                    self.title.set_subtitle(&format!(
                        "{reason} · {files_note} · +{} −{}",
                        preview.added, preview.removed
                    ));
                    self.fill_preview(&preview);
                    self.stack.set_visible_child_name("preview");
                }
                let can_restore = any_differs_from_current;
                self.update_restore_button(can_restore, !can_restore);
                self.selected.replace(Some(Selected {
                    entries: event.entries,
                    same: !can_restore,
                }));
            }
        }
    }

    /// Shows the diff of entry `index` against the current text (or against the previous snapshot
    /// when `Step Diff` is active).
    async fn load_preview(self: &Rc<Self>, index: usize) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let Some(entry) = self.entries.borrow().get(index).cloned() else {
            return;
        };
        let Some(current) = self.current.borrow().clone() else {
            return;
        };
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        self.update_restore_button(false, false);
        self.selected.replace(None);
        let spinner = SpinnerGuard::arm(self, generation);
        let step_diff = self.step_diff.get();
        let prev_entry = if step_diff {
            let all = self.all_file_entries.borrow();
            all.iter()
                .position(|e| e == &entry)
                .and_then(|pos| all.iter().skip(pos + 1).find(|e| e.hash != entry.hash))
                .cloned()
        } else {
            None
        };
        let loaded = history::load(&state, &entry).await;
        let base_text = if step_diff {
            match prev_entry {
                Some(prev) => Some(history::load(&state, &prev).await.unwrap_or_default()),
                None => Some(String::new()),
            }
        } else {
            None
        };
        let rel = self.display_name(&entry.path);
        let diff = match loaded {
            Ok(snapshot) => gio::spawn_blocking(move || match base_text {
                Some(base) => {
                    let preview = compare(&rel, &base, &snapshot);
                    let differs_from_current = texts_differ(&current, &snapshot);
                    (preview, differs_from_current)
                }
                None => {
                    let preview = compare(&rel, &current, &snapshot);
                    let differs_from_current = preview.lines > 0;
                    (preview, differs_from_current)
                }
            })
            .await
            .map_err(|_| "computing the differences failed".to_owned()),
            Err(e) => Err(e),
        };
        drop(spinner);
        if self.generation.get() != generation {
            return;
        }
        let reason = entry.reason.label();
        let when = time_label(entry.unix);
        match diff {
            Err(e) => {
                self.clear_hunk_nav();
                self.error
                    .set_description(Some(&glib::markup_escape_text(&e)));
                self.title.set_title(&when);
                self.title.set_subtitle(&reason);
                self.stack.set_visible_child_name("error");
            }
            Ok((preview, differs_from_current)) => {
                let same_view = preview.lines == 0;
                if same_view {
                    self.clear_hunk_nav();
                    let description = match &preview.line_breaks {
                        // Restoring would make a hunk of every line, each with no visible change.
                        Some((then, now)) => format!(
                            "This snapshot differs from the file now only in its line breaks: \
                             {then} in the snapshot, {now} now. Its text is the same, so there \
                             is nothing to restore."
                        ),
                        None if step_diff => {
                            "No text difference from the previous snapshot.".to_owned()
                        }
                        None => "This snapshot has the same text as the file now; there is \
                                 nothing to restore."
                            .to_owned(),
                    };
                    self.same.set_description(Some(&description));
                    self.title.set_title(&when);
                    self.title.set_subtitle(&reason);
                    self.stack.set_visible_child_name("same");
                } else {
                    self.title.set_title(&when);
                    self.title.set_subtitle(&format!(
                        "{reason} · +{} −{}",
                        preview.added, preview.removed
                    ));
                    self.fill_preview(&preview);
                    self.stack.set_visible_child_name("preview");
                }
                self.update_restore_button(differs_from_current, !differs_from_current);
                self.selected.replace(Some(Selected {
                    entries: vec![entry],
                    same: !differs_from_current,
                }));
            }
        }
    }

    // ----- the preview -----

    fn fill_preview(&self, preview: &Preview) {
        let buffer = &self.buffer;
        let capacity: usize = preview.rows.iter().map(|(line, _)| line.len() + 1).sum();
        let mut text = String::with_capacity(capacity);
        let mut runs: Vec<(&'static str, i32, i32)> = Vec::new();
        let mut line_starts: Vec<i32> = Vec::with_capacity(preview.rows.len());
        let mut hunk_lines: Vec<i32> = Vec::new();
        let mut offset: i32 = 0;
        for (idx, (line, kind)) in preview.rows.iter().enumerate() {
            line_starts.push(offset);
            if *kind == RowKind::Hunk
                && let Ok(line_i) = i32::try_from(idx)
            {
                hunk_lines.push(line_i);
            }
            let len = i32::try_from(line.chars().count() + 1).unwrap_or(0);
            text.push_str(line);
            text.push('\n');
            let tag = match kind {
                RowKind::Added => Some("added"),
                RowKind::Removed => Some("removed"),
                RowKind::Hunk => Some("hunk"),
                RowKind::FileHeader => Some("file_header"),
                RowKind::Note => Some("note"),
                RowKind::Context => None,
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
        buffer.set_text(&text);
        let table = buffer.tag_table();
        for (name, start, end) in runs {
            if let Some(tag) = table.lookup(name) {
                let a = buffer.iter_at_offset(start);
                let b = buffer.iter_at_offset(end);
                buffer.apply_tag(&tag, &a, &b);
            }
        }
        // Intra-line LaTeX/math-token diff highlighting for paired Removed/Added runs.
        if let (Some(rem_tag), Some(add_tag)) =
            (table.lookup("removed_word"), table.lookup("added_word"))
        {
            let rows = &preview.rows;
            let mut i = 0;
            while i < rows.len() {
                if rows[i].1 != RowKind::Removed {
                    i += 1;
                    continue;
                }
                let rem_start = i;
                while i < rows.len() && rows[i].1 == RowKind::Removed {
                    i += 1;
                }
                let rem_end = i;
                let add_start = i;
                while i < rows.len() && rows[i].1 == RowKind::Added {
                    i += 1;
                }
                let pairs = (rem_end - rem_start).min(i - add_start);
                for k in 0..pairs {
                    let old_line = rows[rem_start + k].0.as_str();
                    let new_line = rows[add_start + k].0.as_str();
                    let (old_body, old_prefix_chars) = strip_diff_prefix(old_line);
                    let (new_body, new_prefix_chars) = strip_diff_prefix(new_line);
                    let (rem_spans, add_spans) = token_diff_spans(old_body, new_body);
                    let rem_base = line_starts[rem_start + k] + old_prefix_chars;
                    for span in rem_spans {
                        let a =
                            buffer.iter_at_offset(rem_base + byte_to_chars(old_body, span.start));
                        let b = buffer.iter_at_offset(rem_base + byte_to_chars(old_body, span.end));
                        buffer.apply_tag(&rem_tag, &a, &b);
                    }
                    let add_base = line_starts[add_start + k] + new_prefix_chars;
                    for span in add_spans {
                        let a =
                            buffer.iter_at_offset(add_base + byte_to_chars(new_body, span.start));
                        let b = buffer.iter_at_offset(add_base + byte_to_chars(new_body, span.end));
                        buffer.apply_tag(&add_tag, &a, &b);
                    }
                }
            }
        }
        let has_hunks = !hunk_lines.is_empty();
        self.hunk_lines.replace(hunk_lines);
        self.current_hunk.set(None);
        self.prev_hunk.set_sensitive(has_hunks);
        self.next_hunk.set_sensitive(has_hunks);
        buffer.place_cursor(&buffer.start_iter());
        if let Some(adjustment) = self.preview.vadjustment() {
            adjustment.set_value(0.0);
        }
    }

    /// The preview's colours, from the editor's style scheme and the review palette.
    fn restyle(&self) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let dark = adw::StyleManager::default().is_dark();
        let scheme = crate::editor::style_scheme(&state.config.editor, dark);
        self.buffer.set_style_scheme(scheme.as_ref());
        let palette = Palette::new(None, &self.buffer);
        let table = self.buffer.tag_table();
        let tag = |name: &str| {
            table.lookup(name).unwrap_or_else(|| {
                let tag = gtk::TextTag::new(Some(name));
                table.add(&tag);
                tag
            })
        };
        tag("added").set_paragraph_background_rgba(Some(&palette.added));
        tag("added_word").set_background_rgba(Some(&palette.added_word));
        tag("removed").set_paragraph_background_rgba(Some(&palette.deleted_bg));
        tag("removed").set_foreground_rgba(Some(&palette.deleted_fg));
        tag("removed_word").set_background_rgba(Some(&removed_word_rgba(palette.dark)));
        let fg = scheme
            .as_ref()
            .and_then(|s| s.style("text"))
            .filter(|s| s.is_foreground_set())
            .and_then(|s| s.foreground())
            .and_then(|v| gtk::gdk::RGBA::parse(&v).ok())
            .unwrap_or(if palette.dark {
                gtk::gdk::RGBA::WHITE
            } else {
                gtk::gdk::RGBA::BLACK
            });
        let dim = gtk::gdk::RGBA::new(fg.red(), fg.green(), fg.blue(), 0.55);
        let hunk = tag("hunk");
        hunk.set_foreground_rgba(Some(&dim));
        hunk.set_paragraph_background_rgba(Some(&palette.band));
        hunk.set_pixels_above_lines(6);
        let file_header = tag("file_header");
        file_header.set_weight(700);
        file_header.set_paragraph_background_rgba(Some(&palette.band));
        file_header.set_pixels_above_lines(10);
        file_header.set_pixels_below_lines(2);
        let note = tag("note");
        note.set_foreground_rgba(Some(&dim));
        note.set_style(pango::Style::Italic);
    }

    // ----- restoring -----

    /// Restores the selected snapshot (or every file in the selected project event) as reviewable
    /// hunks (the dialog closes first); resolves to the total number of hunks afterwards.
    pub async fn restore(self: &Rc<Self>) -> Result<usize, String> {
        let state = self.state.upgrade().ok_or("the window is gone")?;
        let Some((entries, same)) = self
            .selected
            .borrow()
            .as_ref()
            .map(|s| (s.entries.clone(), s.same))
        else {
            return Err("no snapshot is selected".to_owned());
        };
        if same || entries.is_empty() {
            return Ok(0);
        }
        self.dialog.close();
        if entries.len() == 1 {
            let entry = &entries[0];
            let result = restore_entry(&state, entry).await;
            match &result {
                Ok(0) => state.toast(&format!(
                    "{} already has the text of {}",
                    review_ui::relative_name(&state, &entry.path),
                    time_label(entry.unix)
                )),
                Ok(_) => state.toast(&format!(
                    "Restored {} from {}: review the changes",
                    review_ui::relative_name(&state, &entry.path),
                    time_label(entry.unix)
                )),
                Err(e) => state.toast(e),
            }
            return result;
        }
        let unix = entries[0].unix;
        let mut total = 0usize;
        let mut restored_files = 0usize;
        for entry in &entries {
            match restore_entry(&state, entry).await {
                Ok(n) => {
                    if n > 0 {
                        restored_files += 1;
                    }
                    total += n;
                }
                Err(e) => {
                    state.toast(&e);
                    return Err(e);
                }
            }
        }
        if restored_files == 0 {
            state.toast(&format!("All files already match {}", time_label(unix)));
        } else {
            state.toast(&format!(
                "Restored {} from {}: review the changes",
                if restored_files == 1 {
                    "1 file".to_owned()
                } else {
                    format!("{restored_files} files")
                },
                time_label(unix)
            ));
        }
        Ok(total)
    }

    // ----- for tests -----

    /// The files of the drop-down.
    pub fn files(&self) -> Vec<HistoryFile> {
        self.files.borrow().clone()
    }

    /// The file shown.
    pub fn selected_file(&self) -> Option<HistoryFile> {
        self.files
            .borrow()
            .get(self.dropdown.selected() as usize)
            .cloned()
    }

    /// Shows the snapshots of `path` (false when the drop-down does not have it).
    pub fn select_file(&self, path: &Path) -> bool {
        let path = normalize(path);
        let index = self.files.borrow().iter().position(|f| f.path == path);
        match index {
            Some(i) => {
                self.dropdown.set_selected(i as u32);
                true
            }
            None => false,
        }
    }

    /// The snapshots listed, newest first.
    pub fn entries(&self) -> Vec<HistoryEntry> {
        self.entries.borrow().clone()
    }

    /// Selects snapshot `index` (its preview loads).
    pub fn select_entry(&self, index: usize) -> bool {
        let row = i32::try_from(index)
            .ok()
            .and_then(|i| self.list.row_at_index(i));
        match row {
            Some(row) => {
                self.list.select_row(Some(&row));
                true
            }
            None => false,
        }
    }

    /// The snapshot whose preview is shown (first entry of the selection in Project Timeline mode).
    pub fn selected_entry(&self) -> Option<HistoryEntry> {
        self.selected
            .borrow()
            .as_ref()
            .and_then(|s| s.entries.first().cloned())
    }

    /// True when showing the project-wide chronological timeline across all files.
    pub fn is_project_mode(&self) -> bool {
        self.project_mode.get()
    }

    /// Switches between Project Timeline mode (`true`) and single-file mode (`false`).
    pub fn set_project_mode(&self, on: bool) {
        self.scope_group
            .set_active_name(Some(if on { SCOPE_ALL } else { SCOPE_FILE }));
    }

    /// Alias for [`Self::set_project_mode`] (switches between All Files and This File).
    pub fn set_all_files(&self, on: bool) {
        self.set_project_mode(on);
    }

    /// True when showing step-by-step diffs (vs. previous snapshot) rather than vs. current file.
    pub fn is_step_diff(&self) -> bool {
        self.step_diff.get()
    }

    /// Switches between Step Diff (`true`) and vs. Current (`false`).
    pub fn set_step_diff(&self, on: bool) {
        self.diff_group
            .set_active_name(Some(if on { DIFF_PREV } else { DIFF_CURRENT }));
    }

    /// The grouped project events currently listed (in Project Timeline mode).
    pub fn project_events(&self) -> Vec<(HistoryReason, Vec<PathBuf>)> {
        self.project_events
            .borrow()
            .iter()
            .map(|e| (e.reason, e.entries.iter().map(|i| i.path.clone()).collect()))
            .collect()
    }

    /// What the page of a snapshot with the text of now says.
    pub fn same_text(&self) -> String {
        self.same
            .description()
            .map(|d| d.to_string())
            .unwrap_or_default()
    }

    /// The text of the preview.
    pub fn preview_text(&self) -> String {
        let (start, end) = self.buffer.bounds();
        self.buffer.text(&start, &end, false).to_string()
    }

    /// What the content area shows: `loading`, `preview`, `empty`, `same`, `error` or `pick`.
    pub fn page(&self) -> String {
        self.stack
            .visible_child_name()
            .map(|n| n.to_string())
            .unwrap_or_default()
    }

    /// The header's title and subtitle.
    pub fn heading(&self) -> (String, String) {
        (
            self.title.title().to_string(),
            self.title.subtitle().to_string(),
        )
    }

    /// True while something loads.
    pub fn is_busy(&self) -> bool {
        self.busy.get() > 0
    }

    /// True when "Restore as Hunks" can be pressed.
    pub fn can_restore(&self) -> bool {
        self.restore_button.is_sensitive()
    }

    /// True when the "not recording" banner is shown.
    pub fn banner_shown(&self) -> bool {
        self.banner.is_revealed()
    }
}

// ----- helpers -----

fn matches_reason_filter(reason: HistoryReason, agent_only: bool) -> bool {
    !agent_only || !matches!(reason, HistoryReason::Save)
}

/// Stronger red background for intra-line removed tokens, paired with `Palette::added_word`.
pub(crate) fn removed_word_rgba(dark: bool) -> gtk::gdk::RGBA {
    if dark {
        gtk::gdk::RGBA::new(
            0xf6 as f32 / 255.0,
            0x61 as f32 / 255.0,
            0x51 as f32 / 255.0,
            0.34,
        )
    } else {
        gtk::gdk::RGBA::new(
            0xe0 as f32 / 255.0,
            0x1b as f32 / 255.0,
            0x24 as f32 / 255.0,
            0.26,
        )
    }
}

pub(crate) fn strip_diff_prefix(line: &str) -> (&str, i32) {
    match line.as_bytes().first() {
        Some(b'+' | b'-' | b' ') => (&line[1..], 1),
        _ => (line, 0),
    }
}

pub(crate) fn byte_to_chars(s: &str, byte: usize) -> i32 {
    let clamped = byte.min(s.len());
    i32::try_from(s[..clamped].chars().count()).unwrap_or(0)
}

/// Tokenizes a LaTeX/math line into byte ranges: `\command` control sequences are atomic,
/// alphanumeric words/numbers stay grouped, whitespace runs stay grouped, and braces/operators/
/// subscripts/superscripts (`{`, `}`, `_`, `^`, `$`, `+`, `=`, …) are single tokens.
fn tokenize_latex_line(s: &str) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        let b = bytes[i];
        if b == b'\\' {
            i += 1;
            if i < bytes.len() {
                if bytes[i].is_ascii_alphabetic() {
                    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                        i += 1;
                    }
                } else if let Some(c) = s[i..].chars().next() {
                    i += c.len_utf8();
                }
            }
            out.push(start..i);
        } else if b.is_ascii_whitespace() {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            out.push(start..i);
        } else if let Some(c) = s[i..].chars().next() {
            if c.is_alphanumeric() {
                i += c.len_utf8();
                while let Some(next) = s[i..].chars().next() {
                    if next.is_alphanumeric() {
                        i += next.len_utf8();
                    } else {
                        break;
                    }
                }
            } else {
                i += c.len_utf8();
            }
            out.push(start..i);
        } else {
            break;
        }
    }
    out
}

/// Intra-line changed byte ranges for paired `(old, new)` lines, tokenized cleanly on LaTeX
/// control sequences, math operators, braces, and words. Returns empty vectors when the entire
/// line was rewritten (>80% of non-blank bytes changed) so whole-line rewrites stay uncluttered.
pub(crate) fn token_diff_spans(
    old: &str,
    new: &str,
) -> (Vec<std::ops::Range<usize>>, Vec<std::ops::Range<usize>>) {
    if old == new || old.trim().is_empty() || new.trim().is_empty() {
        return (Vec::new(), Vec::new());
    }
    let a = tokenize_latex_line(old);
    let b = tokenize_latex_line(new);
    let mut prefix = 0;
    while prefix < a.len() && prefix < b.len() && old[a[prefix].clone()] == new[b[prefix].clone()] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < a.len() - prefix
        && suffix < b.len() - prefix
        && old[a[a.len() - 1 - suffix].clone()] == new[b[b.len() - 1 - suffix].clone()]
    {
        suffix += 1;
    }
    let a_mid = &a[prefix..a.len() - suffix];
    let b_mid = &b[prefix..b.len() - suffix];
    let mut rem = Vec::new();
    let mut add = Vec::new();
    let (m, n) = (a_mid.len(), b_mid.len());
    if m == 0 || n == 0 || m.saturating_mul(n) > 16_384 {
        if let (Some(first), Some(last)) = (a_mid.first(), a_mid.last()) {
            rem.push(first.start..last.end);
        }
        if let (Some(first), Some(last)) = (b_mid.first(), b_mid.last()) {
            add.push(first.start..last.end);
        }
    } else {
        // LCS over middle tokens to highlight only the genuinely changed tokens.
        let cols = n + 1;
        let mut dp = vec![0u16; (m + 1) * cols];
        for i in (0..m).rev() {
            let ti = &old[a_mid[i].clone()];
            for j in (0..n).rev() {
                dp[i * cols + j] = if ti == &new[b_mid[j].clone()] {
                    dp[(i + 1) * cols + (j + 1)] + 1
                } else {
                    dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
                };
            }
        }
        let push_range = |out: &mut Vec<std::ops::Range<usize>>, r: std::ops::Range<usize>| {
            if let Some(last) = out.last_mut()
                && last.end == r.start
            {
                last.end = r.end;
            } else {
                out.push(r);
            }
        };
        let (mut i, mut j) = (0, 0);
        while i < m && j < n {
            if old[a_mid[i].clone()] == new[b_mid[j].clone()] {
                i += 1;
                j += 1;
            } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
                push_range(&mut rem, a_mid[i].clone());
                i += 1;
            } else {
                push_range(&mut add, b_mid[j].clone());
                j += 1;
            }
        }
        while i < m {
            push_range(&mut rem, a_mid[i].clone());
            i += 1;
        }
        while j < n {
            push_range(&mut add, b_mid[j].clone());
            j += 1;
        }
    }
    let non_blank = |s: &str| s.bytes().filter(|b| !b.is_ascii_whitespace()).count();
    let changed_non_blank = |s: &str, spans: &[std::ops::Range<usize>]| -> usize {
        spans.iter().map(|r| non_blank(&s[r.clone()])).sum()
    };
    let old_nb = non_blank(old);
    let new_nb = non_blank(new);
    if (old_nb > 0 && changed_non_blank(old, &rem) * 5 > old_nb * 4)
        && (new_nb > 0 && changed_non_blank(new, &add) * 5 > new_nb * 4)
    {
        return (Vec::new(), Vec::new());
    }
    (rem, add)
}

/// Cancels a delayed loading spinner when dropped (or already fired).
///
/// A short load keeps the old preview on screen instead of flashing the spinner. Once the timer
/// has run its id is no source any more, and removing it again would panic: the callback takes
/// its id out itself.
struct SpinnerGuard(Rc<Cell<Option<glib::SourceId>>>);

impl SpinnerGuard {
    fn arm(timeline: &Rc<Timeline>, generation: u64) -> Self {
        let slot: Rc<Cell<Option<glib::SourceId>>> = Rc::default();
        let (weak, fired) = (Rc::downgrade(timeline), slot.clone());
        let id = glib::timeout_add_local_once(SPINNER_DELAY.with(Cell::get), move || {
            fired.take();
            if let Some(timeline) = weak.upgrade()
                && timeline.generation.get() == generation
            {
                timeline.stack.set_visible_child_name("loading");
            }
        });
        slot.set(Some(id));
        Self(slot)
    }
}

impl Drop for SpinnerGuard {
    fn drop(&mut self) {
        if let Some(id) = self.0.take() {
            id.remove();
        }
    }
}

/// One index line, as far as the timeline reads it.
#[derive(Deserialize)]
struct IndexLine {
    path: PathBuf,
}

/// The files of `state`'s project that have snapshots, plus `wanted` (see the module docs).
async fn history_files(state: &Rc<WindowState>, wanted: Option<&Path>) -> Vec<HistoryFile> {
    history::flush(state).await;
    let open: Vec<PathBuf> = state
        .editors()
        .iter()
        .map(|e| e.document().path().to_path_buf())
        .collect();
    let dir = state
        .paths
        .as_ref()
        .map(|p| history::project_dir(&p.history_dir(), state.workspace.root().path()));
    let wanted = wanted.map(Path::to_path_buf);
    gio::spawn_blocking(move || {
        let mut paths: HashSet<PathBuf> = HashSet::new();
        if let Some(dir) = dir
            && let Ok(text) = std::fs::read_to_string(dir.join("index.jsonl"))
        {
            for line in text.lines() {
                if let Ok(line) = serde_json::from_str::<IndexLine>(line) {
                    paths.insert(line.path);
                }
            }
        }
        paths.extend(wanted);
        let mut files: Vec<(u8, PathBuf, bool)> = paths
            .into_iter()
            .map(|path| {
                let exists = path.is_file();
                let rank = match open.iter().position(|p| *p == path) {
                    Some(_) => 0,
                    None if exists => 1,
                    None => 2,
                };
                (rank, path, exists)
            })
            .collect();
        files.sort_by(|a, b| {
            let tab = |p: &Path| open.iter().position(|o| o == p).unwrap_or(usize::MAX);
            (a.0, tab(&a.1), &a.1).cmp(&(b.0, tab(&b.1), &b.1))
        });
        files
            .into_iter()
            .map(|(_, path, exists)| HistoryFile { path, exists })
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// The text a snapshot of `path` is compared with: the document's (unsaved changes included),
/// else the file's, else nothing (deleted).
async fn current_text(state: &Rc<WindowState>, path: &Path) -> String {
    if let Some(doc) = state.workspace.get(path) {
        return doc.text();
    }
    let path = path.to_path_buf();
    gio::spawn_blocking(move || {
        std::fs::read(&path)
            .ok()
            .and_then(|bytes| crate::saver::decode(&bytes, None).ok())
            .map(|d| d.text)
            .unwrap_or_default()
    })
    .await
    .unwrap_or_default()
}

/// Opens `entry`'s file and applies the snapshot as hunks; a deleted file comes back as a new
/// file under review. Moves the cursor to the first hunk.
async fn restore_entry(state: &Rc<WindowState>, entry: &HistoryEntry) -> Result<usize, String> {
    let path = entry.path.clone();
    let deleted = state.workspace.get(&path).is_none() && !path.exists();
    if deleted
        && let Some(parent) = path.parent()
        && path.starts_with(state.workspace.root().path())
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
    }
    let editor = state.open_file(&path).await?;
    let doc = editor.document().clone();
    if deleted {
        review_ui::start_review(&doc, true);
    }
    let count = history::restore(state, &doc, entry).await?;
    let first = doc
        .review
        .borrow()
        .as_ref()
        .and_then(|r| r.hunks().first().map(|h| h.cur_lines.start));
    if let Some(line) = first {
        review_ui::show_line(state, &doc, line);
    }
    Ok(count)
}

/// How a diff line is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowKind {
    Context,
    Added,
    Removed,
    Hunk,
    FileHeader,
    Note,
}

/// A diff prepared for the preview.
struct Preview {
    rows: Vec<(String, RowKind)>,
    /// Diff lines (0: the texts are equal).
    lines: usize,
    added: usize,
    removed: usize,
    /// The texts are equal but for their line breaks: those of the snapshot and of now
    /// ([`line_breaks`]).
    line_breaks: Option<(&'static str, &'static str)>,
}

/// Bytes of `s` with `\r\n` and `\r` normalized to `\n`, without allocating.
fn normalized_bytes(s: &str) -> impl Iterator<Item = u8> + '_ {
    let bytes = s.as_bytes();
    let mut i = 0;
    std::iter::from_fn(move || {
        let &b = bytes.get(i)?;
        if b == b'\r' {
            i += if bytes.get(i + 1) == Some(&b'\n') {
                2
            } else {
                1
            };
            Some(b'\n')
        } else {
            i += 1;
            Some(b)
        }
    })
}

/// Fast O(N) check whether `a` and `b` differ in anything other than line endings.
fn texts_differ(a: &str, b: &str) -> bool {
    if a == b {
        return false;
    }
    if !a.contains('\r') && !b.contains('\r') {
        return true;
    }
    !normalized_bytes(a).eq(normalized_bytes(b))
}

/// The preview of `snapshot` against `current` (of the file `rel`). Texts that differ only in
/// their line breaks have no diff to show (each line would be a change with no visible
/// difference): they count as equal, and the preview says how their line breaks differ.
fn compare(rel: &str, current: &str, snapshot: &str) -> Preview {
    let breaks_only = current != snapshot
        && (current.contains('\r') || snapshot.contains('\r'))
        && normalized_bytes(current).eq(normalized_bytes(snapshot));
    if breaks_only {
        return Preview {
            rows: Vec::new(),
            lines: 0,
            added: 0,
            removed: 0,
            line_breaks: Some((line_breaks(snapshot), line_breaks(current))),
        };
    }
    preview_of(&lemma_review::unified_diff(rel, current, snapshot))
}

/// How the lines of `text` end, for the preview: "Windows (CRLF)", "Unix (LF)", "old Mac (CR)"
/// or "mixed".
fn line_breaks(text: &str) -> &'static str {
    let crlf = text.matches("\r\n").count();
    let cr = text.matches('\r').count() - crlf;
    let lf = text.matches('\n').count() - crlf;
    match (crlf > 0, lf > 0, cr > 0) {
        (true, false, false) => "Windows (CRLF)",
        (false, _, false) => "Unix (LF)",
        (false, false, true) => "old Mac (CR)",
        _ => "mixed",
    }
}

/// The rows of `diff` (a unified diff; its `---`/`+++` header is left out), cut after
/// [`MAX_PREVIEW_LINES`].
fn preview_of(diff: &str) -> Preview {
    let mut rows = Vec::new();
    let (mut added, mut removed, mut lines) = (0, 0, 0);
    let body = diff
        .lines()
        .skip_while(|l| l.starts_with("--- ") || l.starts_with("+++ "));
    for line in body {
        lines += 1;
        let kind = match line.as_bytes().first() {
            Some(b'+') => {
                added += 1;
                RowKind::Added
            }
            Some(b'-') => {
                removed += 1;
                RowKind::Removed
            }
            Some(b'@') => RowKind::Hunk,
            Some(b'\\') => RowKind::Note,
            _ => RowKind::Context,
        };
        if rows.len() < MAX_PREVIEW_LINES {
            rows.push((line.to_owned(), kind));
        }
    }
    if lines > rows.len() {
        rows.push((
            format!("… {} more lines", lines - rows.len()),
            RowKind::Note,
        ));
    }
    Preview {
        rows,
        lines,
        added,
        removed,
        line_breaks: None,
    }
}

/// Groups project-wide snapshots (`all`, newest first) into chronological [`ProjectEvent`]s:
/// entries sharing a `group` id (or adjacent `Turn(n)`/`TurnAfter(n)` entries from the same turn
/// within two seconds) form one multi-file event, with each file listed once in path order.
fn group_project_events(all: &[HistoryEntry]) -> Vec<ProjectEvent> {
    let mut events: Vec<ProjectEvent> = Vec::new();
    for entry in all {
        let same_event = events.last().is_some_and(|prev| {
            if let (Some(a), Some(b)) = (prev.entries.first().and_then(|e| e.group), entry.group) {
                return a == b && prev.reason == entry.reason;
            }
            matches!(
                entry.reason,
                HistoryReason::Turn(_) | HistoryReason::TurnAfter(_)
            ) && prev.reason == entry.reason
                && prev.unix.abs_diff(entry.unix) <= 2
        });
        if same_event {
            let last = events.last_mut().expect("checked above");
            if !last.entries.iter().any(|e| e.path == entry.path) {
                last.entries.push(entry.clone());
            }
        } else {
            events.push(ProjectEvent {
                unix: entry.unix,
                reason: entry.reason,
                entries: vec![entry.clone()],
            });
        }
    }
    for event in &mut events {
        event.entries.sort_by(|a, b| a.path.cmp(&b.path));
    }
    events
}

/// Finds the newest snapshot of `entry.path` strictly older than `entry` in `all` (newest first)
/// whose content hash differs from `entry.hash`: for a step diff of an Accept or TurnAfter
/// milestone, this gives the pre-change text that was actually modified.
fn previous_distinct_entry<'a>(
    all: &'a [HistoryEntry],
    entry: &HistoryEntry,
) -> Option<&'a HistoryEntry> {
    let pos = all.iter().position(|e| e == entry)?;
    all.iter()
        .skip(pos + 1)
        .find(|e| e.path == entry.path && e.hash != entry.hash)
}

/// Combines unified diffs for one or more `(rel, base, snapshot)` file triples.
fn compare_multi(files: &[(String, String, String)]) -> Preview {
    if files.len() == 1 {
        let (rel, base, snap) = &files[0];
        return compare(rel, base, snap);
    }
    let mut rows = Vec::new();
    let (mut added, mut removed, mut lines) = (0usize, 0usize, 0usize);
    for (rel, base, snap) in files {
        let sub = compare(rel, base, snap);
        if sub.lines == 0 {
            continue;
        }
        added += sub.added;
        removed += sub.removed;
        lines += sub.lines;
        if rows.len() < MAX_PREVIEW_LINES {
            rows.push((
                format!("── {rel}  (+{} −{}) ──", sub.added, sub.removed),
                RowKind::FileHeader,
            ));
        }
        for row in sub.rows {
            if rows.len() >= MAX_PREVIEW_LINES {
                break;
            }
            rows.push(row);
        }
    }
    if lines > rows.len() && rows.len() == MAX_PREVIEW_LINES {
        rows.push((
            format!("… {} more lines", lines.saturating_sub(rows.len())),
            RowKind::Note,
        ));
    }
    Preview {
        rows,
        lines,
        added,
        removed,
        line_breaks: None,
    }
}

fn reason_icon(reason: HistoryReason) -> &'static str {
    match reason {
        HistoryReason::Save => "document-save-symbolic",
        HistoryReason::Turn(_) | HistoryReason::TurnAfter(_) => "chat-message-new-symbolic",
        HistoryReason::Accept => "object-select-symbolic",
        HistoryReason::Reject => "edit-undo-symbolic",
    }
}

/// Shared row assembly for single-file snapshots and project-wide timeline events.
fn timeline_row(unix: u64, reason: HistoryReason, caption: &str) -> gtk::ListBoxRow {
    let icon = reason_icon(reason);
    let time = gtk::Label::builder()
        .label(clock_label(unix))
        .xalign(0.0)
        .css_classes(["numeric"])
        .build();
    let reason_label = gtk::Label::builder()
        .label(caption)
        .xalign(0.0)
        .ellipsize(pango::EllipsizeMode::End)
        .css_classes(["caption", "dim-label"])
        .build();
    let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
    text.append(&time);
    text.append(&reason_label);
    let row_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(10)
        .margin_top(4)
        .margin_bottom(4)
        .build();
    row_box.append(
        &gtk::Image::builder()
            .icon_name(icon)
            .css_classes(["dim-label"])
            .build(),
    );
    row_box.append(&text);
    let row = gtk::ListBoxRow::builder().child(&row_box).build();
    row.update_property(&[gtk::accessible::Property::Label(&format!(
        "{}, {caption}",
        time_label(unix)
    ))]);
    row
}

/// One row of the Project Timeline list.
fn project_event_row(timeline: &Timeline, event: &ProjectEvent) -> gtk::ListBoxRow {
    let files_summary = match event.entries.as_slice() {
        [only] => timeline.display_name(&only.path),
        many => format!("{} files", many.len()),
    };
    let caption = format!("{} · {files_summary}", event.reason.label());
    timeline_row(event.unix, event.reason, &caption)
}

/// A snapshot's row; `same` when it holds the current text.
fn entry_row(entry: &HistoryEntry, same: bool) -> gtk::ListBoxRow {
    let caption = if same {
        format!("{} · same as now", entry.reason.label())
    } else {
        entry.reason.label()
    };
    timeline_row(entry.unix, entry.reason, &caption)
}

fn local(unix: u64) -> Option<glib::DateTime> {
    i64::try_from(unix)
        .ok()
        .and_then(|u| glib::DateTime::from_unix_local(u).ok())
}

/// `14:32:10`.
fn clock_label(unix: u64) -> String {
    local(unix)
        .and_then(|t| t.format("%H:%M:%S").ok())
        .map_or_else(|| unix.to_string(), |s| s.to_string())
}

/// The day of `unix`, for grouping.
fn day_key(unix: u64) -> Option<(i32, i32)> {
    local(unix).map(|t| (t.year(), t.day_of_year()))
}

/// `Today`, `Yesterday`, `Thursday 9 October`, or `9 October 2025` for an earlier year.
fn day_label(unix: u64) -> String {
    let Some(t) = local(unix) else {
        return String::new();
    };
    let Ok(now) = glib::DateTime::now_local() else {
        return String::new();
    };
    let days_ago = {
        let midnight = |d: &glib::DateTime| {
            glib::DateTime::from_local(d.year(), d.month(), d.day_of_month(), 0, 0, 0.0).ok()
        };
        match (midnight(&now), midnight(&t)) {
            (Some(a), Some(b)) => (a.difference(&b).as_seconds() + 43_200) / 86_400,
            _ => i64::MAX,
        }
    };
    let format = |f: &str| {
        t.format(f)
            .map_or_else(|_| String::new(), |s| s.trim().to_owned())
    };
    match days_ago {
        0 => "Today".to_owned(),
        1 => "Yesterday".to_owned(),
        2..=6 => format("%A"),
        _ if t.year() == now.year() => format("%A %e %B"),
        _ => format("%e %B %Y"),
    }
}

/// `Today, 14:32`, `Thursday 9 October, 14:32`.
fn time_label(unix: u64) -> String {
    let day = day_label(unix);
    let clock = local(unix)
        .and_then(|t| t.format("%H:%M").ok())
        .map_or_else(String::new, |s| s.to_string());
    if day.is_empty() {
        clock
    } else {
        format!("{day}, {clock}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts_that_differ_only_in_line_breaks_are_the_same() {
        let crlf = "one\r\ntwo\r\n";
        let lf = "one\ntwo\n";
        let preview = compare("a.tex", lf, crlf);
        assert_eq!((preview.lines, preview.added, preview.removed), (0, 0, 0));
        assert_eq!(preview.line_breaks, Some(("Windows (CRLF)", "Unix (LF)")));
        assert_eq!(
            compare("a.tex", "one\rtwo\r\n", lf).line_breaks,
            Some(("Unix (LF)", "mixed"))
        );
        assert_eq!(line_breaks("one\rtwo\r"), "old Mac (CR)");
        assert_eq!(line_breaks("no break"), "Unix (LF)");
        // Equal texts, and texts with other changes too, are compared as they are.
        assert_eq!(compare("a.tex", crlf, crlf).line_breaks, None);
        let changed = compare("a.tex", lf, "one\r\nTWO\r\n");
        assert_eq!(changed.line_breaks, None);
        assert_eq!((changed.added, changed.removed), (2, 2));
    }

    #[test]
    fn previews_count_and_cut_lines() {
        let diff =
            lemma_review::unified_diff("a.tex", "one\ntwo\nthree\n", "one\n2\nthree\nfour\n");
        let preview = preview_of(&diff);
        assert_eq!((preview.added, preview.removed), (2, 1));
        assert!(preview.rows.iter().all(|(l, _)| !l.starts_with("+++")));
        assert_eq!(preview.rows[0].1, RowKind::Hunk);
        assert!(
            preview
                .rows
                .contains(&("-two".to_owned(), RowKind::Removed))
        );
        assert!(preview.rows.contains(&("+four".to_owned(), RowKind::Added)));
        assert_eq!(preview_of("").lines, 0);
        let long: String = (0..MAX_PREVIEW_LINES + 10)
            .map(|i| format!("{i}\n"))
            .collect();
        let preview = preview_of(&lemma_review::unified_diff("a.tex", "", &long));
        assert_eq!(preview.rows.len(), MAX_PREVIEW_LINES + 1);
        let (note, kind) = preview.rows.last().unwrap();
        assert_eq!(*kind, RowKind::Note);
        assert!(note.contains("more lines"), "{note}");
        assert_eq!(preview.added, MAX_PREVIEW_LINES + 10);
    }

    #[test]
    fn reasons_and_days_read_well() {
        assert_eq!(HistoryReason::Turn(3).label(), "Before agent turn 3");
        assert_eq!(HistoryReason::TurnAfter(3).label(), "After agent turn 3");
        assert_eq!(HistoryReason::Accept.label(), "Accepted changes");
        let now = glib::DateTime::now_local().unwrap().to_unix() as u64;
        assert_eq!(day_label(now), "Today");
        assert_eq!(day_label(now - 86_400), "Yesterday");
        assert!(time_label(now).starts_with("Today, "));
        assert_eq!(clock_label(now).len(), 8);
        assert_ne!(day_key(now), day_key(now - 86_400));
    }

    #[test]
    fn project_events_group_same_group_and_reason() {
        let mk = |path: &str, unix: u64, hash: u64, reason: HistoryReason, group: Option<u64>| {
            HistoryEntry {
                path: PathBuf::from(path),
                unix,
                hash,
                reason,
                group,
            }
        };
        let entries = vec![
            mk("/p/b.tex", 300, 3, HistoryReason::Accept, Some(99)),
            mk("/p/a.tex", 300, 4, HistoryReason::Accept, Some(99)),
            mk("/p/b.tex", 200, 2, HistoryReason::TurnAfter(1), None),
            mk("/p/a.tex", 200, 1, HistoryReason::TurnAfter(1), None),
            mk("/p/a.tex", 100, 0, HistoryReason::Save, None),
        ];
        let grouped = group_project_events(&entries);
        assert_eq!(grouped.len(), 3);
        assert_eq!(grouped[0].reason, HistoryReason::Accept);
        assert_eq!(grouped[0].entries.len(), 2);
        assert_eq!(grouped[1].reason, HistoryReason::TurnAfter(1));
        assert_eq!(grouped[1].entries.len(), 2);
        assert_eq!(grouped[2].reason, HistoryReason::Save);
        assert_eq!(grouped[2].entries.len(), 1);

        // previous_distinct_entry skips same-hash snapshots.
        let same_hash = vec![
            mk("/p/a.tex", 300, 4, HistoryReason::Accept, Some(99)),
            mk("/p/a.tex", 250, 4, HistoryReason::TurnAfter(1), None),
            mk("/p/a.tex", 100, 1, HistoryReason::Turn(1), None),
        ];
        let prev = previous_distinct_entry(&same_hash, &same_hash[0]).unwrap();
        assert_eq!(prev.hash, 1);

        // Multi-file diff combines headers and counts.
        let multi = compare_multi(&[
            (
                "a.tex".to_owned(),
                "old a\n".to_owned(),
                "new a\n".to_owned(),
            ),
            ("b.tex".to_owned(), "same\n".to_owned(), "same\n".to_owned()),
            (
                "c.tex".to_owned(),
                "old c\n".to_owned(),
                "new c\nline2\n".to_owned(),
            ),
        ]);
        assert_eq!((multi.added, multi.removed), (3, 2));
        let headers: Vec<&str> = multi
            .rows
            .iter()
            .filter_map(|(s, k)| (*k == RowKind::FileHeader).then_some(s.as_str()))
            .collect();
        assert_eq!(headers.len(), 2);
        assert!(headers[0].contains("a.tex"), "{headers:?}");
        assert!(headers[1].contains("c.tex"), "{headers:?}");
    }

    #[test]
    fn token_diff_highlights_math_commands_and_subscripts() {
        let old = r"Let $\alpha_1 + \beta = \gamma$ be exact.";
        let new = r"Let $\alpha_2 + \delta = \gamma$ be exact.";
        let (rem, add) = token_diff_spans(old, new);
        let rem_strs: Vec<&str> = rem.iter().map(|r| &old[r.clone()]).collect();
        let add_strs: Vec<&str> = add.iter().map(|r| &new[r.clone()]).collect();
        assert_eq!(rem_strs, vec!["1", r"\beta"]);
        assert_eq!(add_strs, vec!["2", r"\delta"]);
        // Completely rewritten line returns no intra-line highlight spans.
        let (r2, a2) = token_diff_spans("Completely old sentence here.", "Totally unrelated text.");
        assert!(r2.is_empty() && a2.is_empty());
    }
}
