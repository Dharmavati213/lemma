//! Widget construction for the main window. No behaviour lives here: `window.rs` connects the
//! actions and signals.

use super::{
    AgentPane, Header, PAGE_CHANGES, PAGE_FILES, PAGE_OUTLINE, PAGE_PROBLEMS, PAGE_REFERENCES,
    PAGE_SEARCH, PdfSidebar, Sidebar, StatusBar, WelcomeRecent,
};
use adw::prelude::*;
use std::cell::Cell;

const DEFAULT_WIDTH: i32 = 1360;
const DEFAULT_HEIGHT: i32 = 860;
const MIN_WIDTH: i32 = 640;
const MIN_HEIGHT: i32 = 400;
/// Share of the editor/PDF split that the editor gets at start-up.
const EDITOR_SHARE: f64 = 0.55;
/// Below this window width (in sp) both sidebars become overlays and the left one starts hidden.
const NARROW_WIDTH_SP: f64 = 1100.0;

/// Keeps headerbar split buttons compact so even a 640 px window with the review summary shown
/// fits with zero overflow warnings.
const HEADER_CSS: &str = "\
headerbar splitbutton > button { min-width: 26px; padding-left: 5px; padding-right: 5px; }
headerbar splitbutton > menubutton > button { min-width: 16px; padding-left: 1px; padding-right: 1px; }
";

/// Every widget of a new window.
pub(super) struct Layout {
    pub window: adw::ApplicationWindow,
    pub toasts: adw::ToastOverlay,
    pub banner: adw::Banner,
    pub header: Header,
    pub sidebar: Sidebar,
    pub agent: AgentPane,
    pub paned: gtk::Paned,
    pub pdf_pane: adw::Bin,
    pub pdf_sidebar: PdfSidebar,
    pub tab_view: adw::TabView,
    pub tab_bar: adw::TabBar,
    pub tab_overview: adw::TabOverview,
    /// Between the tab bar and the tab view; holds the find bar.
    pub find_slot: adw::Bin,
    /// "empty" (a status page), "opening" (blank, while the first documents open) or "tabs"
    /// (tab bar, find bar and tab view).
    pub editor_stack: gtk::Stack,
    pub welcome_recent: WelcomeRecent,
    pub status: StatusBar,
}

/// Builds the window's widget tree (see the diagram in `window.rs`).
pub(super) fn build(app: &adw::Application) -> Layout {
    crate::build_ui::install_css_once("window-header", HEADER_CSS);
    let (header, pane_separator) = build_header();
    let sidebar = build_sidebar();
    let status = build_status_bar();
    let pdf_sidebar = build_pdf_sidebar();
    let banner = adw::Banner::builder().revealed(false).build();

    let tab_view = adw::TabView::builder().vexpand(true).build();
    let new_tab_button = gtk::Button::builder()
        .icon_name("tab-new-symbolic")
        .tooltip_text("Go to File (Ctrl+P)")
        .action_name("win.quick-open")
        .css_classes(["flat"])
        .build();
    new_tab_button.update_property(&[gtk::accessible::Property::Label("Go to File")]);
    let tab_button = adw::TabButton::builder()
        .view(&tab_view)
        .tooltip_text("View Open Tabs")
        .build();
    tab_button
        .upcast_ref::<gtk::Widget>()
        .update_property(&[gtk::accessible::Property::Label("View Open Tabs")]);
    let tab_actions = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    tab_actions.append(&new_tab_button);
    tab_actions.append(&tab_button);
    let tab_bar = adw::TabBar::builder()
        .view(&tab_view)
        .autohide(false)
        .expand_tabs(false)
        .end_action_widget(&tab_actions)
        .build();
    let find_slot = adw::Bin::new();
    let tabs = gtk::Box::new(gtk::Orientation::Vertical, 0);
    tabs.append(&tab_bar);
    tabs.append(&find_slot);
    tabs.append(&tab_view);
    let open_button = gtk::Button::builder()
        .label("_Open File…")
        .use_underline(true)
        .action_name("app.open")
        .css_classes(["pill", "suggested-action"])
        .build();
    let folder_button = gtk::Button::builder()
        .label("Open _Folder…")
        .use_underline(true)
        .action_name("win.open-folder")
        .css_classes(["pill"])
        .build();
    let template_button = gtk::Button::builder()
        .label("New from _Template…")
        .use_underline(true)
        .action_name("win.new-from-template")
        .css_classes(["pill"])
        .build();
    let empty_actions = adw::WrapBox::builder()
        .child_spacing(10)
        .line_spacing(10)
        .align(0.5)
        .halign(gtk::Align::Center)
        .build();
    empty_actions.append(&open_button);
    empty_actions.append(&folder_button);
    empty_actions.append(&template_button);
    let recent_list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    let recent_group = adw::PreferencesGroup::builder()
        .title("Recent Projects")
        .visible(false)
        .build();
    recent_group.add(&recent_list);
    let (shortcuts_grid, shortcuts) = build_welcome_shortcuts();
    let welcome_body = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(24)
        .build();
    welcome_body.append(&empty_actions);
    welcome_body.append(&recent_group);
    welcome_body.append(&shortcuts_grid);
    let welcome_clamp = adw::Clamp::builder()
        .maximum_size(520)
        .tightening_threshold(240)
        .child(&welcome_body)
        .build();
    let empty = adw::StatusPage::builder()
        .icon_name("text-editor-symbolic")
        .title("No Document Open")
        .description("Open a LaTeX file, a project folder, or start from a template")
        .child(&welcome_clamp)
        .build();
    let welcome_recent = WelcomeRecent {
        group: recent_group,
        list: recent_list,
        open_button,
        shortcuts,
    };
    let editor_stack = gtk::Stack::builder()
        .hexpand(true)
        .hhomogeneous(false)
        .vhomogeneous(false)
        .width_request(280)
        .build();
    editor_stack.add_named(&empty, Some("empty"));
    editor_stack.add_named(&adw::Bin::new(), Some("opening"));
    editor_stack.add_named(&tabs, Some("tabs"));

    let pdf_pane = adw::Bin::builder().width_request(200).build();
    let paned = gtk::Paned::builder()
        .orientation(gtk::Orientation::Horizontal)
        .start_child(&editor_stack)
        .end_child(&pdf_pane)
        .resize_start_child(true)
        .resize_end_child(true)
        .shrink_start_child(false)
        .shrink_end_child(true)
        .build();
    set_initial_split(&paned);

    let agent_slot = adw::Bin::new();
    let agent_split = adw::OverlaySplitView::builder()
        .sidebar(&agent_slot)
        .content(&paned)
        .sidebar_position(gtk::PackType::End)
        .show_sidebar(false)
        .min_sidebar_width(320.0)
        .max_sidebar_width(480.0)
        .sidebar_width_fraction(0.3)
        .build();
    sidebar.split.set_content(Some(&agent_split));

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header.bar);
    toolbar.add_top_bar(&banner);
    toolbar.set_content(Some(&sidebar.split));
    toolbar.add_bottom_bar(&status.bar);
    // Keep `toasts.child()` as `ToolbarView` so `agent::watcher` and `recovery` can attach their
    // top bars directly; `TabOverview` wraps `toasts` as the top-level window content.
    // Bind `tab_overview` to `tab_view` lazily only while open so closed windows and normal
    // editing never allocate or snapshot `AdwTabThumbnail` textures against a torn-down renderer.
    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&toolbar));
    let tab_overview = adw::TabOverview::builder()
        .enable_search(true)
        .enable_new_tab(true)
        .child(&toasts)
        .build();
    let overview_ref = tab_overview.downgrade();
    let view_ref = tab_view.downgrade();
    tab_button.connect_clicked(move |_| {
        if let (Some(overview), Some(view)) = (overview_ref.upgrade(), view_ref.upgrade()) {
            overview.set_view(Some(&view));
            overview.set_open(true);
        }
    });
    tab_overview.connect_open_notify(|overview| {
        if !overview.is_open() {
            overview.set_view(None);
        }
    });
    tab_overview.connect_unrealize(|overview| {
        overview.set_view(None);
    });

    let (width, height) = initial_size();
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Lemma")
        .default_width(width)
        .default_height(height)
        .width_request(MIN_WIDTH)
        .height_request(MIN_HEIGHT)
        .content(&tab_overview)
        .build();
    let agent = AgentPane {
        split: agent_split,
        slot: agent_slot,
        controller: std::cell::OnceCell::new(),
    };
    add_narrow_breakpoint(&window, &sidebar, &agent, &pane_separator);
    Layout {
        window,
        toasts,
        banner,
        header,
        sidebar,
        agent,
        paned,
        pdf_pane,
        pdf_sidebar,
        tab_view,
        tab_bar,
        tab_overview,
        find_slot,
        editor_stack,
        welcome_recent,
        status,
    }
}

fn build_welcome_shortcuts() -> (adw::WrapBox, Vec<(&'static str, adw::ShortcutLabel)>) {
    const ITEMS: [(&str, &str); 6] = [
        ("Open File", "app.open"),
        ("Open Folder", "win.open-folder"),
        ("New File", "win.new-file"),
        ("Go to File", "win.quick-open"),
        ("Command Palette", "win.command-palette"),
        ("Keyboard Shortcuts", "win.shortcuts"),
    ];
    let wrap = adw::WrapBox::builder()
        .child_spacing(20)
        .line_spacing(6)
        .align(0.5)
        .halign(gtk::Align::Center)
        .css_classes(["dim-label"])
        .build();
    let mut shortcuts = Vec::with_capacity(ITEMS.len());
    for (title, action) in ITEMS {
        let name = gtk::Label::builder()
            .label(title)
            .xalign(0.0)
            .css_classes(["caption"])
            .build();
        let shortcut = adw::ShortcutLabel::new("");
        shortcut.set_halign(gtk::Align::End);
        let row = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(8)
            .build();
        row.append(&name);
        row.append(&shortcut);
        wrap.append(&row);
        shortcuts.push((action, shortcut));
    }
    (wrap, shortcuts)
}

fn build_header() -> (Header, gtk::Separator) {
    let bar = adw::HeaderBar::new();
    let sidebar_button = gtk::ToggleButton::builder()
        .icon_name("sidebar-show-symbolic")
        .tooltip_text("Sidebar (F9)")
        .action_name("win.toggle-sidebar")
        .build();
    sidebar_button.update_property(&[gtk::accessible::Property::Label("Toggle Sidebar")]);
    let open_menu = gio::Menu::new();
    let open_actions = gio::Menu::new();
    open_actions.append(Some("_New File…"), Some("win.new-file"));
    open_actions.append(Some("Open _Folder…"), Some("win.open-folder"));
    open_actions.append(Some("Open Reference _PDF…"), Some("win.pdf-open-reference"));
    open_actions.append(Some("New from _Template…"), Some("win.new-from-template"));
    open_menu.append_section(None, &open_actions);
    let open_button = adw::SplitButton::builder()
        .icon_name("document-open-symbolic")
        .tooltip_text("Open File (Ctrl+O)")
        .dropdown_tooltip("More Open Options")
        .action_name("app.open")
        .menu_model(&open_menu)
        .build();
    open_button
        .upcast_ref::<gtk::Widget>()
        .update_property(&[gtk::accessible::Property::Label("Open File")]);
    let save_button = gtk::Button::builder()
        .icon_name("document-save-symbolic")
        .tooltip_text("Save (Ctrl+S)")
        .action_name("win.save")
        .build();
    save_button.update_property(&[gtk::accessible::Property::Label("Save")]);
    bar.pack_start(&sidebar_button);
    bar.pack_start(&open_button);
    bar.pack_start(&save_button);

    let title = adw::WindowTitle::new("Lemma", "");
    bar.set_title_widget(Some(&title));

    let menu = gio::Menu::new();
    let files = gio::Menu::new();
    files.append(Some("_New File…"), Some("win.new-file"));
    files.append(Some("Save _As…"), Some("win.save-as"));
    files.append(Some("Save A_ll"), Some("win.save-all"));
    files.append(Some("_Close Tab"), Some("win.close-tab"));
    menu.append_section(None, &files);
    let go = gio::Menu::new();
    go.append(Some("Command _Palette…"), Some("win.command-palette"));
    go.append(Some("_Go to File…"), Some("win.quick-open"));
    go.append(Some("_Find in Project…"), Some("win.project-search"));
    menu.append_section(None, &go);
    let view = gio::Menu::new();
    view.append(Some("_Vim Mode"), Some("win.toggle-vim"));
    view.append(Some("_Sidebar"), Some("win.toggle-sidebar"));
    view.append(Some("_PDF Preview"), Some("win.toggle-pdf"));
    view.append(Some("PDF in Separate _Window"), Some("win.pdf-detach"));
    view.append(Some("_Agent Panel"), Some("win.toggle-agent"));
    view.append(Some("_Focus Mode"), Some("win.toggle-focus-mode"));
    menu.append_section(None, &view);
    let app = gio::Menu::new();
    app.append(Some("_Preferences"), Some("win.preferences"));
    app.append(Some("_Keyboard Shortcuts"), Some("win.shortcuts"));
    app.append(Some("_Quit"), Some("app.quit"));
    menu.append_section(None, &app);
    let menu_button = gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .tooltip_text("Main Menu")
        .menu_model(&menu)
        .build();
    menu_button.update_property(&[gtk::accessible::Property::Label("Main Menu")]);
    let agent_button = gtk::ToggleButton::builder()
        .icon_name("sidebar-show-right-symbolic")
        .tooltip_text("Agent Panel (F10)")
        .action_name("win.toggle-agent")
        .build();
    agent_button.update_property(&[gtk::accessible::Property::Label("Toggle Agent Panel")]);
    let pdf_button = gtk::ToggleButton::builder()
        .icon_name("view-dual-symbolic")
        .tooltip_text("PDF Preview (F8)")
        .action_name("win.toggle-pdf")
        .build();
    pdf_button.update_property(&[gtk::accessible::Property::Label("Toggle PDF Preview")]);
    let pane_separator = gtk::Separator::builder()
        .orientation(gtk::Orientation::Vertical)
        .margin_top(6)
        .margin_bottom(6)
        .build();
    let build_menu = gio::Menu::new();
    let build_actions = gio::Menu::new();
    build_actions.append(Some("_Build on Save"), Some("win.toggle-auto-build"));
    build_actions.append(
        Some("_Clean Build Files and Rebuild"),
        Some("win.clean-build"),
    );
    build_actions.append(Some("Show _Problems"), Some("win.show-problems"));
    build_actions.append(Some("View Build _Log"), Some("win.show-build-log"));
    build_menu.append_section(None, &build_actions);
    let pdf_actions = gio::Menu::new();
    pdf_actions.append(Some("Show Cursor in _PDF"), Some("win.sync-forward"));
    pdf_actions.append(
        Some("_Open PDF in Another App"),
        Some("win.pdf-open-external"),
    );
    build_menu.append_section(None, &pdf_actions);
    let build_button = adw::SplitButton::builder()
        .icon_name("media-playback-start-symbolic")
        .tooltip_text("Build Document (F5)")
        .dropdown_tooltip("Build Options")
        .action_name("win.build")
        .menu_model(&build_menu)
        .build();
    build_button
        .upcast_ref::<gtk::Widget>()
        .update_property(&[gtk::accessible::Property::Label("Build Document")]);
    let build_indicator = auto_hide_bin();
    let review_summary = auto_hide_bin();
    bar.pack_end(&menu_button);
    bar.pack_end(&agent_button);
    bar.pack_end(&pdf_button);
    bar.pack_end(&pane_separator);
    bar.pack_end(&build_button);
    bar.pack_end(&build_indicator);
    bar.pack_end(&review_summary);
    (
        Header {
            bar,
            title,
            open_button,
            save_button,
            build_button,
            build_indicator,
            review_summary,
            menu,
            menu_files: files,
            menu_go: go,
            menu_view: view,
        },
        pane_separator,
    )
}

/// An `adw::Bin` whose visibility mirrors its child's `visible` property (and stays hidden while
/// empty), so hidden header slots do not reserve spacing in `adw::HeaderBar`.
fn auto_hide_bin() -> adw::Bin {
    let bin = adw::Bin::builder().visible(false).build();
    let binding: std::cell::RefCell<Option<glib::Binding>> = std::cell::RefCell::new(None);
    bin.connect_child_notify(move |bin| {
        if let Some(old) = binding.take() {
            old.unbind();
        }
        if let Some(child) = bin.child() {
            let b = child
                .bind_property("visible", bin, "visible")
                .sync_create()
                .build();
            binding.replace(Some(b));
        } else {
            bin.set_visible(false);
        }
    });
    bin
}

fn build_sidebar() -> Sidebar {
    let stack = adw::ViewStack::builder().vexpand(true).build();
    // The switcher shows each page's icon, with its title as the tooltip. Each slot starts as an
    // empty `adw::Bin`; its panel fills it during `WindowState::install_hooks`.
    let page = |name: &str, title: &str, icon: &str| {
        let bin = adw::Bin::new();
        let page = stack.add_titled_with_icon(&bin, Some(name), title, icon);
        page.set_use_underline(false);
        bin
    };
    let files = page(PAGE_FILES, "Files", "folder-symbolic");
    let outline = page(PAGE_OUTLINE, "Outline", "view-list-bullet-symbolic");
    let references = page(PAGE_REFERENCES, "References", "user-bookmarks-symbolic");
    let changes = page(PAGE_CHANGES, "Changes", "document-edit-symbolic");
    let problems = page(PAGE_PROBLEMS, "Problems", "dialog-warning-symbolic");
    let search = page(PAGE_SEARCH, "Search", "edit-find-symbolic");
    // Keep Outline as the default startup page so startup state and snapshots stay unchanged.
    stack.set_visible_child_name(PAGE_OUTLINE);
    let switcher = adw::InlineViewSwitcher::builder()
        .stack(&stack)
        .display_mode(adw::InlineViewSwitcherDisplayMode::Icons)
        .homogeneous(true)
        .css_classes(["lemma-sidebar-switcher"])
        .build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.add_css_class("lemma-sidebar");
    content.append(&switcher);
    content.append(&stack);
    let split = adw::OverlaySplitView::builder()
        .sidebar(&content)
        .sidebar_position(gtk::PackType::Start)
        .show_sidebar(true)
        .min_sidebar_width(200.0)
        .max_sidebar_width(360.0)
        .sidebar_width_fraction(0.18)
        .build();
    Sidebar {
        split,
        stack,
        files,
        outline,
        references,
        changes,
        problems,
        search,
    }
}

/// The PDF pane's strip of thumbnails and bookmarks (hidden): a split view whose content the
/// PDF controller sets to the PDF view, its slot, and the toolbar button that shows it.
fn build_pdf_sidebar() -> PdfSidebar {
    let slot = adw::Bin::new();
    slot.add_css_class("lemma-pdf-sidebar");
    let split = adw::OverlaySplitView::builder()
        .sidebar(&slot)
        .sidebar_position(gtk::PackType::Start)
        .show_sidebar(false)
        .collapsed(false)
        .min_sidebar_width(110.0)
        .max_sidebar_width(220.0)
        .sidebar_width_fraction(0.25)
        .vexpand(true)
        .build();
    let toggle = gtk::ToggleButton::builder()
        .icon_name("sidebar-show-symbolic")
        .tooltip_text("Thumbnails and Bookmarks")
        .action_name("win.toggle-pdf-sidebar")
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    toggle.update_property(&[gtk::accessible::Property::Label("Thumbnails and Bookmarks")]);
    PdfSidebar {
        split,
        slot,
        toggle,
    }
}

fn build_status_bar() -> StatusBar {
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    bar.add_css_class("lemma-statusbar");
    let label = |classes: &[&str]| {
        gtk::Label::builder()
            .css_classes(classes.iter().map(|c| c.to_string()).collect::<Vec<_>>())
            .build()
    };
    let file = label(&[]);
    file.set_xalign(0.0);
    file.set_hexpand(true);
    file.set_ellipsize(pango::EllipsizeMode::Middle);
    let vim_command = label(&["monospace", "dim-label"]);
    vim_command.set_ellipsize(pango::EllipsizeMode::Start);
    let mode = label(&["mode"]);
    mode.set_visible(false);
    let selection = label(&["dim-label", "numeric"]);
    selection.set_visible(false);
    let latex_context = label(&["dim-label"]);
    latex_context.set_visible(false);
    let spell_language = label(&["dim-label", "lemma-status-clickable"]);
    spell_language.set_cursor_from_name(Some("pointer"));
    spell_language.set_tooltip_text(Some("Spell Checking Language"));
    spell_language.set_visible(false);
    let word_count = adw::Bin::builder().visible(false).build();
    let position = label(&["numeric", "lemma-status-clickable"]);
    position.set_cursor_from_name(Some("pointer"));
    position.set_tooltip_text(Some("Go to Line (Ctrl+G)"));
    let build = label(&["dim-label", "lemma-status-clickable"]);
    build.set_ellipsize(pango::EllipsizeMode::End);
    build.set_cursor_from_name(Some("pointer"));
    build.set_tooltip_text(Some("Show Build Problems"));
    build.set_text("Not built");
    bar.append(&file);
    bar.append(&vim_command);
    bar.append(&mode);
    bar.append(&selection);
    bar.append(&latex_context);
    bar.append(&spell_language);
    bar.append(&word_count);
    bar.append(&position);
    bar.append(&build);
    StatusBar {
        bar,
        file,
        vim_command,
        mode,
        selection,
        latex_context,
        spell_language,
        word_count,
        position,
        build,
    }
}

/// The initial window size: `LEMMA_WINDOW_SIZE=WxH` (a testing aid, e.g. for narrow-window
/// snapshots), else the default (the app may then set the last session's, see
/// `session::remember_window_size`).
fn initial_size() -> (i32, i32) {
    size_from_env().unwrap_or((DEFAULT_WIDTH, DEFAULT_HEIGHT))
}

/// The size `LEMMA_WINDOW_SIZE` asks for, if it is valid.
pub(super) fn size_from_env() -> Option<(i32, i32)> {
    std::env::var("LEMMA_WINDOW_SIZE")
        .ok()
        .and_then(|v| parse_size(&v))
}

fn parse_size(text: &str) -> Option<(i32, i32)> {
    let (w, h) = text.trim().split_once('x')?;
    let (w, h) = (w.parse().ok()?, h.parse().ok()?);
    (w >= MIN_WIDTH && h >= MIN_HEIGHT).then_some((w, h))
}

/// Gives the editor [`EDITOR_SHARE`] of the editor/PDF split when the paned is first allocated.
/// Afterwards GtkPaned keeps the proportion when the window is resized (both children resize).
fn set_initial_split(paned: &gtk::Paned) {
    let done = Cell::new(false);
    paned.connect_max_position_notify(move |paned| {
        let width = paned.width();
        if !done.get() && width > 0 {
            done.set(true);
            paned.set_position((f64::from(width) * EDITOR_SHARE).round() as i32);
        }
    });
}

fn add_narrow_breakpoint(
    window: &adw::ApplicationWindow,
    sidebar: &Sidebar,
    agent: &AgentPane,
    pane_separator: &gtk::Separator,
) {
    let condition = adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        NARROW_WIDTH_SP,
        adw::LengthUnit::Sp,
    );
    let narrow = adw::Breakpoint::new(condition);
    narrow.add_setter(&sidebar.split, "collapsed", Some(&true.to_value()));
    narrow.add_setter(&sidebar.split, "show-sidebar", Some(&false.to_value()));
    narrow.add_setter(&agent.split, "collapsed", Some(&true.to_value()));
    narrow.add_setter(pane_separator, "visible", Some(&false.to_value()));
    window.add_breakpoint(narrow);
}

#[cfg(test)]
mod tests {
    use super::parse_size;

    #[test]
    fn window_sizes() {
        assert_eq!(parse_size("800x600"), Some((800, 600)));
        assert_eq!(parse_size(" 1024x768 "), Some((1024, 768)));
        assert_eq!(parse_size("100x100"), None, "below the minimum size");
        assert_eq!(parse_size("800"), None);
        assert_eq!(parse_size("wide x tall"), None);
    }
}
