//! Widget construction for the main window (`window.rs` wires actions and signals).

use super::{
    AgentPane, CLOSED_TAB_TRIM_DELAY, Header, INACTIVE_TRIM_DELAY, Inner, PAGE_CHANGES, PAGE_FILES,
    PAGE_OUTLINE, PAGE_PROBLEMS, PAGE_REFERENCES, PAGE_SEARCH, PdfSidebar, SESSION_DEBOUNCE,
    Sidebar, StatusBar, WelcomeRecent, WindowState,
};
use crate::settings::{LiveConfig, Settings};
use crate::workspace::Workspace;
use adw::prelude::*;
use lemma_config::{Config, Paths};
use std::cell::{Cell, OnceCell, RefCell};
use std::rc::Rc;

const MIN_W: i32 = 640;
const MIN_H: i32 = 400;
const HEADER_CSS: &str = "\
headerbar splitbutton > button { min-width: 26px; padding-left: 5px; padding-right: 5px; }
headerbar splitbutton > menubutton > button { min-width: 16px; padding-left: 1px; padding-right: 1px; }
";

macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let w = $w; $(w.$m($($a),*);)* w }};
}

macro_rules! menu {
    ($($l:literal => $a:literal),* $(,)?) => {{ let m = gio::Menu::new(); $(m.append(Some($l), Some($a));)* m }};
}

macro_rules! widget {
    (a11y $w:expr, $l:expr) => {{ let w = $w; w.upcast_ref::<gtk::Widget>().update_property(&[gtk::accessible::Property::Label($l)]); w }};
    (toggle $i:expr, $t:expr, $l:expr, $a:expr $(, $c:expr)*) => {
        widget!(a11y set! { gtk::ToggleButton::new(); set_icon_name($i), set_tooltip_text(Some($t)), set_action_name(Some($a)) $(, add_css_class($c))* }, $l)
    };
    (split $i:expr, $t:expr, $d:expr, $l:expr, $a:expr, [$($s:expr),+]) => {{
        let m = gio::Menu::new(); $(m.append_section(None, &$s);)+
        widget!(a11y set! { adw::SplitButton::new(); set_icon_name($i), set_tooltip_text(Some($t)), set_dropdown_tooltip($d), set_action_name(Some($a)), set_menu_model(Some(&m)) }, $l)
    }};
    (overlay $s:expr, $p:ident, $sh:expr, $mn:expr, $mx:expr, $f:expr $(; $($m:ident($($a:expr),*)),*)?) => {
        set! { adw::OverlaySplitView::new(); set_sidebar(Some($s)), set_sidebar_position(gtk::PackType::$p), set_show_sidebar($sh), set_min_sidebar_width($mn), set_max_sidebar_width($mx), set_sidebar_width_fraction($f) $(, $($m($($a),*)),*)? }
    };
}

macro_rules! init_struct {
    ($ty:ident { $($f:ident $(: $v:expr)?),* $(,)? }) => { $ty { $($f $(: $v)?),* } };
}

pub(super) fn build(
    app: &adw::Application,
    config: Rc<Config>,
    settings: Option<&Settings>,
    paths: Option<Paths>,
    workspace: Rc<Workspace>,
    scripted: bool,
) -> WindowState {
    crate::ui::install_css_once("window-header", HEADER_CSS);
    let (header, sep) = build_header();
    let sidebar = build_sidebar();
    let status = build_status_bar();
    let pdf_slot = set! { adw::Bin::new(); add_css_class("lemma-pdf-sidebar") };
    let pdf_sidebar = init_struct! { PdfSidebar {
        split: widget! { overlay &pdf_slot, Start, config.pdf.thumbnails, 110.0, 220.0, 0.25; set_collapsed(false), set_vexpand(true) },
        slot: pdf_slot,
        toggle: set! { widget! { toggle "sidebar-show-symbolic", "Thumbnails and Bookmarks", "Thumbnails and Bookmarks", "win.toggle-pdf-sidebar", "flat" }; set_valign(gtk::Align::Center) },
    } };
    let banner = adw::Banner::new("");
    let tab_view = set! { adw::TabView::new(); set_vexpand(true) };
    let new_tab = widget! { a11y set! { gtk::Button::from_icon_name("tab-new-symbolic"); set_tooltip_text(Some("Go to File (Ctrl+P)")), set_action_name(Some("win.quick-open")), add_css_class("flat") }, "Go to File" };
    let tab_btn = widget! { a11y set! { adw::TabButton::new(); set_view(Some(&tab_view)), set_tooltip_text(Some("View Open Tabs")) }, "View Open Tabs" };
    let tab_actions =
        set! { gtk::Box::new(gtk::Orientation::Horizontal, 2); append(&new_tab), append(&tab_btn) };
    let tab_bar = set! { adw::TabBar::new(); set_view(Some(&tab_view)), set_autohide(false), set_expand_tabs(false), set_end_action_widget(Some(&tab_actions)) };
    let find_slot = adw::Bin::new();
    let tabs = set! { gtk::Box::new(gtk::Orientation::Vertical, 0); append(&tab_bar), append(&find_slot), append(&tab_view) };
    let (empty, welcome_recent) = build_welcome();
    let editor_stack = set! { gtk::Stack::new(); set_hexpand(true), set_hhomogeneous(false), set_vhomogeneous(false), set_width_request(280), add_named(&empty, Some("empty")), add_named(&adw::Bin::new(), Some("opening")), add_named(&tabs, Some("tabs")) };

    let pdf_pane = set! { adw::Bin::new(); set_width_request(200) };
    let paned = set! { gtk::Paned::new(gtk::Orientation::Horizontal); set_start_child(Some(&editor_stack)), set_end_child(Some(&pdf_pane)), set_resize_start_child(true), set_resize_end_child(true), set_shrink_start_child(false), set_shrink_end_child(true) };
    let done = Cell::new(false);
    paned.connect_max_position_notify(move |p| {
        if !done.get() && p.width() > 0 {
            done.set(true);
            p.set_position((f64::from(p.width()) * 0.55).round() as i32);
        }
    });

    let agent_slot = adw::Bin::new();
    let agent_split =
        widget! { overlay &agent_slot, End, false, 320.0, 480.0, 0.3; set_content(Some(&paned)) };
    sidebar.split.set_content(Some(&agent_split));
    let toolbar = set! { adw::ToolbarView::new(); add_top_bar(&header.bar), add_top_bar(&banner), set_content(Some(&sidebar.split)), add_bottom_bar(&status.bar) };
    let toasts = set! { adw::ToastOverlay::new(); set_child(Some(&toolbar)) };
    let tab_overview = set! { adw::TabOverview::new(); set_enable_search(true), set_enable_new_tab(true), set_child(Some(&toasts)) };
    let (ov_w, tv_w) = (tab_overview.downgrade(), tab_view.downgrade());
    tab_btn.connect_clicked(move |_| {
        if let (Some(ov), Some(tv)) = (ov_w.upgrade(), tv_w.upgrade()) {
            set! { &ov; set_view(Some(&tv)), set_open(true) };
        }
    });
    tab_overview.connect_open_notify(|ov| {
        if !ov.is_open() {
            ov.set_view(None);
        }
    });
    tab_overview.connect_unrealize(|ov| ov.set_view(None));

    let (w, h) = size_from_env().unwrap_or((1360, 860));
    let window = set! { adw::ApplicationWindow::new(app); set_title(Some("Lemma")), set_default_size(w, h), set_size_request(MIN_W, MIN_H), set_content(Some(&tab_overview)) };
    let agent = init_struct! { AgentPane { split: agent_split, slot: agent_slot, controller: OnceCell::new() } };
    let bp = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        1100.0,
        adw::LengthUnit::Sp,
    ));
    set! { &bp; add_setter(&sidebar.split, "collapsed", Some(&true.to_value())), add_setter(&sidebar.split, "show-sidebar", Some(&false.to_value())), add_setter(&agent.split, "collapsed", Some(&true.to_value())), add_setter(&sep, "visible", Some(&false.to_value())) };
    window.add_breakpoint(bp);
    let editor_pdf_menu = menu! { "_Show in PDF" => "win.sync-forward" };
    let inner = Inner {
        vim_enabled: Cell::new(config.editor.vim),
        snippets: RefCell::new(settings.map(|s| s.snippets.clone())),
        prompts: RefCell::new(settings.map(|s| s.prompts.clone())),
        trim_delay: Cell::new(INACTIVE_TRIM_DELAY),
        closed_tab_trim_delay: Cell::new(CLOSED_TAB_TRIM_DELAY),
        session_debounce: Cell::new(SESSION_DEBOUNCE),
        ..Inner::default()
    };
    init_struct! { WindowState {
        app: app.clone(), window, config: LiveConfig::new(config), paths, workspace, toasts, banner,
        header, sidebar, agent, paned, pdf_pane, pdf_sidebar, tab_view, tab_bar, tab_overview,
        find_slot, status, scripted, build: OnceCell::new(), review: OnceCell::new(),
        pdf: OnceCell::new(), editor_menu: gio::Menu::new(), editor_pdf_menu, editor_stack,
        welcome_recent, inner,
    } }
}

fn build_welcome() -> (adw::StatusPage, WelcomeRecent) {
    let open_button = set! { gtk::Button::with_mnemonic("_Open File…"); set_action_name(Some("app.open")), add_css_class("pill"), add_css_class("suggested-action") };
    let folder = set! { gtk::Button::with_mnemonic("Open _Folder…"); set_action_name(Some("win.open-folder")), add_css_class("pill") };
    let tmpl = set! { gtk::Button::with_mnemonic("New from _Template…"); set_action_name(Some("win.new-from-template")), add_css_class("pill") };
    let actions = set! { adw::WrapBox::new(); set_child_spacing(10), set_line_spacing(10), set_align(0.5), set_halign(gtk::Align::Center), append(&open_button), append(&folder), append(&tmpl) };
    let list = set! { gtk::ListBox::new(); set_selection_mode(gtk::SelectionMode::None), add_css_class("boxed-list") };
    let group = set! { adw::PreferencesGroup::new(); set_title("Recent Projects"), set_visible(false), add(&list) };
    let wrap = set! { adw::WrapBox::new(); set_child_spacing(20), set_line_spacing(6), set_align(0.5), set_halign(gtk::Align::Center), add_css_class("dim-label") };
    const HINTS: [(&str, &str); 6] = [
        ("Open File", "app.open"),
        ("Open Folder", "win.open-folder"),
        ("New File", "win.new-file"),
        ("Go to File", "win.quick-open"),
        ("Command Palette", "win.command-palette"),
        ("Keyboard Shortcuts", "win.shortcuts"),
    ];
    let shortcuts = HINTS
        .into_iter()
        .map(|(t, a)| {
            let l = set! { gtk::Label::new(Some(t)); set_xalign(0.0), add_css_class("caption") };
            let sc = set! { adw::ShortcutLabel::new(""); set_halign(gtk::Align::End) };
            wrap.append(
                &set! { gtk::Box::new(gtk::Orientation::Horizontal, 8); append(&l), append(&sc) },
            );
            (a, sc)
        })
        .collect();
    let body = set! { gtk::Box::new(gtk::Orientation::Vertical, 24); append(&actions), append(&group), append(&wrap) };
    let clamp = set! { adw::Clamp::new(); set_maximum_size(520), set_tightening_threshold(240), set_child(Some(&body)) };
    let page = set! { adw::StatusPage::new(); set_icon_name(Some("text-editor-symbolic")), set_title("No Document Open"), set_description(Some("Open a LaTeX file, a project folder, or start from a template")), set_child(Some(&clamp)) };
    (
        page,
        init_struct! { WelcomeRecent { group, list, open_button, shortcuts } },
    )
}

fn build_header() -> (Header, gtk::Separator) {
    let sb = widget! { toggle "sidebar-show-symbolic", "Sidebar (F9)", "Toggle Sidebar", "win.toggle-sidebar" };
    let open_button = widget! { split "document-open-symbolic", "Open File (Ctrl+O)", "More Open Options", "Open File", "app.open", [
        menu! { "_New File…" => "win.new-file", "Open _Folder…" => "win.open-folder", "Open Reference _PDF…" => "win.pdf-open-reference", "New from _Template…" => "win.new-from-template" }
    ] };
    let save_button = widget! { a11y set! { gtk::Button::from_icon_name("document-save-symbolic"); set_tooltip_text(Some("Save (Ctrl+S)")), set_action_name(Some("win.save")) }, "Save" };
    let title = adw::WindowTitle::new("Lemma", "");
    let menu_files = menu! { "_New File…" => "win.new-file", "Save _As…" => "win.save-as", "Save A_ll" => "win.save-all", "_Close Tab" => "win.close-tab" };
    let menu_go = menu! { "Command _Palette…" => "win.command-palette", "_Go to File…" => "win.quick-open", "_Find in Project…" => "win.project-search" };
    let menu_view = menu! { "_Vim Mode" => "win.toggle-vim", "_Sidebar" => "win.toggle-sidebar", "_PDF Preview" => "win.toggle-pdf", "PDF in Separate _Window" => "win.pdf-detach", "_Agent Panel" => "win.toggle-agent", "_Focus Mode" => "win.toggle-focus-mode" };
    let app_sec = menu! { "_Preferences" => "win.preferences", "_Keyboard Shortcuts" => "win.shortcuts", "_Quit" => "app.quit" };
    let menu = set! { gio::Menu::new(); append_section(None, &menu_files), append_section(None, &menu_go), append_section(None, &menu_view), append_section(None, &app_sec) };
    let menu_btn = widget! { a11y set! { gtk::MenuButton::new(); set_icon_name("open-menu-symbolic"), set_tooltip_text(Some("Main Menu")), set_menu_model(Some(&menu)) }, "Main Menu" };
    let ag = widget! { toggle "sidebar-show-right-symbolic", "Agent Panel (F10)", "Toggle Agent Panel", "win.toggle-agent" };
    let pdf = widget! { toggle "view-dual-symbolic", "PDF Preview (F8)", "Toggle PDF Preview", "win.toggle-pdf" };
    let sep = set! { gtk::Separator::new(gtk::Orientation::Vertical); set_margin_top(6), set_margin_bottom(6) };
    let build_button = widget! { split "media-playback-start-symbolic", "Build Document (F5)", "Build Options", "Build Document", "win.build", [
        menu! { "_Build on Save" => "win.toggle-auto-build", "_Clean Build Files and Rebuild" => "win.clean-build", "Show _Problems" => "win.show-problems", "View Build _Log" => "win.show-build-log" },
        menu! { "Show Cursor in _PDF" => "win.sync-forward", "_Open PDF in Another App" => "win.pdf-open-external" }
    ] };
    let (build_indicator, review_summary) = (auto_hide_bin(), auto_hide_bin());
    let bar = set! { adw::HeaderBar::new(); pack_start(&sb), pack_start(&open_button), pack_start(&save_button), set_title_widget(Some(&title)), pack_end(&menu_btn), pack_end(&ag), pack_end(&pdf), pack_end(&sep), pack_end(&build_button), pack_end(&build_indicator), pack_end(&review_summary) };
    (
        init_struct! { Header { bar, title, open_button, save_button, build_button, build_indicator, review_summary, menu, menu_files, menu_go, menu_view } },
        sep,
    )
}

fn auto_hide_bin() -> adw::Bin {
    let bin = set! { adw::Bin::new(); set_visible(false) };
    let binding: RefCell<Option<glib::Binding>> = RefCell::new(None);
    bin.connect_child_notify(move |b| {
        if let Some(old) = binding.take() {
            old.unbind();
        }
        match b.child() {
            Some(c) => {
                binding.replace(Some(
                    c.bind_property("visible", b, "visible")
                        .sync_create()
                        .build(),
                ));
            }
            None => b.set_visible(false),
        }
    });
    bin
}

fn build_sidebar() -> Sidebar {
    let stack = set! { adw::ViewStack::new(); set_vexpand(true) };
    let p = |n, t, i| {
        let b = adw::Bin::new();
        stack
            .add_titled_with_icon(&b, Some(n), t, i)
            .set_use_underline(false);
        b
    };
    let [files, outline, references, changes, problems, search] = [
        p(PAGE_FILES, "Files", "folder-symbolic"),
        p(PAGE_OUTLINE, "Outline", "view-list-bullet-symbolic"),
        p(PAGE_REFERENCES, "References", "user-bookmarks-symbolic"),
        p(PAGE_CHANGES, "Changes", "document-edit-symbolic"),
        p(PAGE_PROBLEMS, "Problems", "dialog-warning-symbolic"),
        p(PAGE_SEARCH, "Search", "edit-find-symbolic"),
    ];
    stack.set_visible_child_name(PAGE_OUTLINE);
    let sw = set! { adw::InlineViewSwitcher::new(); set_stack(Some(&stack)), set_display_mode(adw::InlineViewSwitcherDisplayMode::Icons), set_homogeneous(true), add_css_class("lemma-sidebar-switcher") };
    let content = set! { gtk::Box::new(gtk::Orientation::Vertical, 0); add_css_class("lemma-sidebar"), append(&sw), append(&stack) };
    let split = widget! { overlay &content, Start, true, 200.0, 360.0, 0.18 };
    init_struct! { Sidebar { split, stack, files, outline, references, changes, problems, search } }
}

fn build_status_bar() -> StatusBar {
    let lbl = |cls: &[&str], tip: Option<&str>, vis: bool| {
        let l = set! { gtk::Label::new(None); set_visible(vis) };
        cls.iter().for_each(|c| l.add_css_class(c));
        if let Some(t) = tip {
            set! { &l; add_css_class("lemma-status-clickable"), set_cursor_from_name(Some("pointer")), set_tooltip_text(Some(t)) };
        }
        l
    };
    let file = set! { lbl(&[], None, true); set_xalign(0.0), set_hexpand(true), set_ellipsize(pango::EllipsizeMode::Middle) };
    let vim_command = set! { lbl(&["monospace", "dim-label"], None, true); set_ellipsize(pango::EllipsizeMode::Start) };
    let (mode, selection, latex_context) = (
        lbl(&["mode"], None, false),
        lbl(&["dim-label", "numeric"], None, false),
        lbl(&["dim-label"], None, false),
    );
    let spell_language = lbl(&["dim-label"], Some("Spell Checking Language"), false);
    let word_count = set! { adw::Bin::new(); set_visible(false) };
    let position = lbl(&["numeric"], Some("Go to Line (Ctrl+G)"), true);
    let build = set! { lbl(&["dim-label"], Some("Show Build Problems"), true); set_ellipsize(pango::EllipsizeMode::End), set_text("Not built") };
    let bar = set! { gtk::Box::new(gtk::Orientation::Horizontal, 12); add_css_class("lemma-statusbar"), append(&file), append(&vim_command), append(&mode), append(&selection), append(&latex_context), append(&spell_language), append(&word_count), append(&position), append(&build) };
    init_struct! { StatusBar { bar, file, vim_command, mode, selection, latex_context, spell_language, word_count, position, build } }
}

pub(super) fn size_from_env() -> Option<(i32, i32)> {
    std::env::var("LEMMA_WINDOW_SIZE")
        .ok()
        .and_then(|v| parse_size(&v))
}

fn parse_size(s: &str) -> Option<(i32, i32)> {
    let (w, h) = s.trim().split_once('x')?;
    let (w, h) = (w.parse().ok()?, h.parse().ok()?);
    (w >= MIN_W && h >= MIN_H).then_some((w, h))
}

#[cfg(test)]
mod tests {
    #[test]
    fn window_sizes() {
        for (s, w) in [
            ("800x600", Some((800, 600))),
            (" 1024x768 ", Some((1024, 768))),
            ("100x100", None),
            ("800", None),
            ("wide x tall", None),
        ] {
            assert_eq!(super::parse_size(s), w, "{s}");
        }
    }
}
