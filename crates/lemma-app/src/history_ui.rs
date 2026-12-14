//! Local-history timeline dialog (`win.history` and `win.project-history`).

use crate::agent::history::{self, HistoryEntry, HistoryReason};
use crate::editor::review_overlay::Palette;
use crate::ui::{add_action, icon_button};
use crate::{review_ui, weak_cb, window::WindowState, workspace::normalize};
use adw::prelude::*;
use gtk::Orientation::{Horizontal as H, Vertical as V};
use lemma_core::fnv1a64;
use serde::Deserialize;
use sourceview5::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;

pub const MAX_PREVIEW_LINES: usize = 4000;

thread_local! {
    static TIMELINES: RefCell<Vec<Rc<Timeline>>> = const { RefCell::new(Vec::new()) };
    static SPINNER_DELAY: Cell<Duration> = const { Cell::new(Duration::from_millis(150)) };
}

macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),+ $(,)?) => {{ $($w.$m($($a),*);)+ }};
}
macro_rules! with {
    ($w:expr; $($m:ident($($a:expr),*)),+ $(,)?) => {{ let w = $w; $(w.$m($($a),*);)+ w }};
}
macro_rules! structs {
    ($($(#[$m:meta])* $v:vis struct $n:ident { $($fv:vis $f:ident : $t:ty),* $(,)? })*) => {
        $($(#[$m])* $v struct $n { $($fv $f: $t),* })*
    };
}
macro_rules! one_liners {
    ($($v:vis fn $n:ident($($p:tt)*) $(-> $r:ty)? $b:block)*) => {
        $($v fn $n($($p)*) $(-> $r)? $b)*
    };
}
macro_rules! async_fns {
    ($($v:vis async fn $n:ident ($($p:tt)*) $(-> $r:ty)? $b:block)*) => {
        $($v async fn $n ($($p)*) $(-> $r)? $b)*
    };
}

structs! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct HistoryFile { pub path: PathBuf, pub exists: bool }
    #[derive(Default)]
    struct State {
        files: Vec<HistoryFile>, deleted: HashSet<String>, entries: Vec<HistoryEntry>,
        all_file_entries: Vec<HistoryEntry>, file_path: Option<PathBuf>,
        all_entries: Rc<Vec<HistoryEntry>>, project_events: Vec<ProjectEvent>,
        all_project_events: Vec<ProjectEvent>, hunk_lines: Vec<i32>, current: Option<String>,
        selected: Option<(Vec<HistoryEntry>, bool)>, style_handler: Option<glib::SignalHandlerId>,
        flags: (bool, bool, bool), selected_index: Option<usize>, current_hunk: Option<usize>,
        generation: u64, busy: u32,
    }
    pub struct Timeline {
        state: Weak<WindowState>, pub dialog: adw::Dialog, dropdown: gtk::DropDown,
        revealer: gtk::Revealer, scope_group: adw::ToggleGroup, diff_group: adw::ToggleGroup,
        hunk_nav: gtk::Box, list: gtk::ListBox, title: adw::WindowTitle,
        restore_button: gtk::Button, banner: adw::Banner, stack: gtk::Stack,
        preview: sourceview5::View, filling: Cell<bool>, st: RefCell<State>,
    }
    #[derive(Deserialize)]
    struct IndexLine { path: PathBuf }
    #[derive(Default)]
    struct Preview {
        rows: Vec<(String, RowKind)>, lines: usize, added: usize, removed: usize,
        line_breaks: Option<(&'static str, &'static str)>,
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct ProjectEvent(u64, HistoryReason, Vec<HistoryEntry>);
struct SpinnerGuard(Rc<Cell<Option<glib::SourceId>>>);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowKind {
    Context,
    Added,
    Removed,
    Hunk,
    FileHeader,
    Note,
}

one_liners! {
    pub fn set_spinner_delay(delay: Duration) { SPINNER_DELAY.with(|d| d.set(delay)); }
    pub fn show(state: &Rc<WindowState>) { show_for(state, state.active_editor().map(|e| e.document().path().to_path_buf()).as_deref()); }
    pub fn show_project(state: &Rc<WindowState>) { show_impl(state, true, None); }
    pub fn show_for(state: &Rc<WindowState>, path: Option<&Path>) { show_impl(state, false, path); }
    pub fn timeline(state: &WindowState) -> Option<Rc<Timeline>> {
        TIMELINES.with_borrow(|l| l.iter().find(|t| std::ptr::eq(t.state.as_ptr(), state)).cloned())
    }
    pub fn install(state: &Rc<WindowState>) {
        add_action(&state.window, "project-history", weak_cb!(state, |s| show_project(&s)));
        crate::app::describe_action("win.project-history", "Project Diff History", crate::app::ShortcutGroup::Review, None);
        crate::app::set_default_accels(state, &[("win.project-history", &["<Control><Alt>h"])]);
        let m = &state.header.menu_files;
        m.append(Some("_Local History…"), Some("win.history"));
        m.append(Some("Project Diff _History…"), Some("win.project-history"));
    }
    fn show_impl(state: &Rc<WindowState>, project: bool, path: Option<&Path>) {
        if let Some(open) = timeline(state) {
            if project { open.set_project_mode(true); open.set_step_diff(true); }
            else if open.is_project_mode() { open.set_mode_silent(false, open.is_step_diff()); open.spawn_load(false, path.map(normalize)); }
            else if let Some(p) = path { open.select_file(p); }
            return open.dialog.present(Some(&state.window));
        }
        if state.paths.is_none() { return state.toast("Local history is not available (no home directory)"); }
        let t = Timeline::new(state);
        TIMELINES.with_borrow_mut(|l| l.push(t.clone()));
        if project { t.set_mode_silent(true, true); }
        t.dialog.present(Some(&state.window));
        t.spawn_load(project, path.map(normalize));
    }
    fn a11y(w: &impl IsA<gtk::Widget>, l: &str) { w.as_ref().update_property(&[gtk::accessible::Property::Label(l)]); }
    fn lbl(text: &str, cls: &[&str], xalign: f32) -> gtk::Label {
        let l = with!(gtk::Label::new(Some(text)); set_xalign(xalign));
        cls.iter().for_each(|c| l.add_css_class(c));
        l
    }
    fn toggle_group(items: &[(&str, &str, &str)], active: &str, label: &str, hom: bool, hexp: bool) -> adw::ToggleGroup {
        let g = with!(adw::ToggleGroup::new(); set_homogeneous(hom), set_hexpand(hexp));
        for &(n, l, tip) in items { g.add(with!(adw::Toggle::new(); set_name(Some(n)), set_label(Some(l)), set_tooltip(tip))); }
        g.set_active_name(Some(active));
        a11y(&g, label);
        g
    }
    fn bar_section(child: &impl IsA<gtk::Widget>) -> gtk::Box {
        let w = with!(gtk::Box::new(H, 0); append(child), set_margin_top(6), set_margin_bottom(6), set_margin_start(10), set_margin_end(10));
        with!(gtk::Box::new(V, 0); append(&w), append(&gtk::Separator::new(H)))
    }
}

impl Timeline {
    one_liners! {
        fn new(state: &Rc<WindowState>) -> Rc<Self> {
            let expr = gtk::PropertyExpression::new(gtk::StringObject::static_type(), None::<gtk::Expression>, "string");
            let dropdown = with!(gtk::DropDown::new(Some(gtk::StringList::new(&[])), Some(expr));
                set_enable_search(true), set_hexpand(true), set_tooltip_text(Some("File")));
            a11y(&dropdown, "History file");
            let revealer = with!(gtk::Revealer::new(); set_child(Some(&bar_section(&dropdown))),
                set_transition_type(gtk::RevealerTransitionType::SlideDown), set_reveal_child(true));
            let ph = with!(lbl("No snapshots", &["dim-label"], 0.5); set_margin_top(24));
            let list = with!(gtk::ListBox::new(); set_selection_mode(gtk::SelectionMode::Single),
                add_css_class("navigation-sidebar"), set_placeholder(Some(&ph)));
            a11y(&list, "Snapshots");
            let list_scroll = with!(gtk::ScrolledWindow::new(); set_child(Some(&list)),
                set_hscrollbar_policy(gtk::PolicyType::Never), set_vexpand(true));
            let scope_group = toggle_group(&[
                ("file", "This File", "Show snapshots for a single file"),
                ("all", "All Files", "Show chronological diff history across all project files"),
            ], "file", "History scope", true, false);
            let side_hdr = with!(adw::HeaderBar::new(); set_show_end_title_buttons(false), set_title_widget(Some(&scope_group)));
            let reason_group = toggle_group(&[
                ("all", "All", "Show all snapshots"),
                ("agent", "Agent & Reviews", "Show only agent turns and review actions"),
            ], "all", "Snapshot filter", true, true);
            let sidebar = with!(adw::ToolbarView::new(); add_top_bar(&side_hdr), add_top_bar(&revealer),
                add_top_bar(&bar_section(&reason_group)), set_content(Some(&list_scroll)));
            let title = adw::WindowTitle::new("Local History", "");
            let diff_group = toggle_group(&[
                ("current", "vs Current", "Compare each snapshot against the current file"),
                ("previous", "vs Previous", "Compare each snapshot against the previous snapshot"),
            ], "current", "Diff comparison", false, false);
            let (prev_btn, next_btn) = (icon_button("go-up-symbolic", "Previous Hunk", &[]), icon_button("go-down-symbolic", "Next Hunk", &[]));
            let hunk_nav = with!(gtk::Box::new(H, 0); append(&prev_btn), append(&next_btn),
                add_css_class("linked"), set_valign(gtk::Align::Center), set_sensitive(false));
            let restore_button = with!(gtk::Button::with_mnemonic("_Restore as Hunks");
                set_tooltip_text(Some("Select a snapshot that differs from the current file")),
                add_css_class("suggested-action"), set_sensitive(false));
            let chdr = with!(adw::HeaderBar::new(); set_show_start_title_buttons(false), set_title_widget(Some(&title)),
                pack_start(&diff_group), pack_start(&hunk_nav), pack_end(&restore_button));
            let banner = with!(adw::Banner::new("Lemma is not recording local history in this window");
                set_revealed(!state.config.history.enabled));
            let buf = with!(sourceview5::Buffer::new(None::<&gtk::TextTagTable>); set_highlight_matching_brackets(false));
            let preview = with!(sourceview5::View::with_buffer(&buf); set_editable(false), set_cursor_visible(false),
                set_monospace(true), set_wrap_mode(gtk::WrapMode::None), set_left_margin(12), set_right_margin(12),
                set_top_margin(8), set_bottom_margin(24), add_css_class("lemma-editor"), add_css_class("lemma-history-preview"));
            a11y(&preview, "Snapshot diff preview");
            let pscroll = with!(gtk::ScrolledWindow::new(); set_child(Some(&preview)), set_vexpand(true), set_hexpand(true));
            let spin = with!(adw::Spinner::new(); set_size_request(32, 32), set_halign(gtk::Align::Center), set_valign(gtk::Align::Center));
            let stack = with!(gtk::Stack::new(); add_named(&spin, Some("loading")), add_named(&pscroll, Some("preview")));
            for (n, icon, h) in [
                ("empty", "document-open-recent-symbolic", "No History Yet"),
                ("same", "object-select-symbolic", "Same as Now"),
                ("error", "dialog-warning-symbolic", "Cannot Show This Snapshot"),
                ("pick", "document-open-recent-symbolic", "No Snapshot Selected"),
            ] {
                stack.add_named(&with!(adw::StatusPage::new(); set_icon_name(Some(icon)), set_title(h), add_css_class("compact")), Some(n));
            }
            stack.set_visible_child_name("loading");
            let content = with!(adw::ToolbarView::new(); add_top_bar(&chdr), add_top_bar(&banner), set_content(Some(&stack)));
            let split = with!(adw::OverlaySplitView::new(); set_sidebar(Some(&sidebar)), set_content(Some(&content)),
                set_min_sidebar_width(250.0), set_max_sidebar_width(320.0), set_sidebar_width_fraction(0.3), set_collapsed(false));
            let dialog = with!(adw::Dialog::new(); set_title("Local History"), set_child(Some(&split)),
                set_content_width(920), set_content_height(600));
            let t = Rc::new(Self {
                state: Rc::downgrade(state), dialog, dropdown, revealer, scope_group, diff_group,
                hunk_nav, list, title, restore_button, banner, stack, preview,
                filling: Cell::new(false), st: RefCell::default(),
            });
            t.connect(&reason_group, &prev_btn, &next_btn);
            t.restyle();
            t
        }
        fn buffer(&self) -> sourceview5::Buffer { self.preview.buffer().downcast().expect("sourceview buffer") }
        fn status(&self, name: &str) -> adw::StatusPage { self.stack.child_by_name(name).and_downcast().expect("status page") }
        fn set_page_status(&self, name: &str, desc: &str, sub: &str) {
            self.clear_hunk_nav();
            self.status(name).set_description(Some(desc));
            self.title.set_subtitle(sub);
            self.stack.set_visible_child_name(name);
        }
        fn set_mode_silent(&self, project: bool, step: bool) {
            self.filling.set(true);
            { let f = &mut self.st.borrow_mut().flags; (f.0, f.2) = (project, step); }
            self.scope_group.set_active_name(Some(if project { "all" } else { "file" }));
            self.diff_group.set_active_name(Some(if step { "previous" } else { "current" }));
            self.revealer.set_reveal_child(!project);
            if project { self.dropdown.set_sensitive(false); }
            self.update_restore_button(false, false);
            self.filling.set(false);
        }
        fn spawn_load(self: &Rc<Self>, project: bool, wanted: Option<PathBuf>) {
            let t = self.clone();
            self.run(async move { if project { t.load_project().await; } else { t.load_files(wanted).await; } });
        }
        fn connect(self: &Rc<Self>, reason_group: &adw::ToggleGroup, prev_btn: &gtk::Button, next_btn: &gtk::Button) {
            let factory = gtk::SignalListItemFactory::new();
            factory.connect_setup(|_, item| {
                let item = item.downcast_ref::<gtk::ListItem>().expect("list item");
                let name = with!(lbl("", &[], 0.0); set_ellipsize(pango::EllipsizeMode::Start), set_max_width_chars(28));
                let del = with!(lbl("Deleted", &["caption", "dim-label"], 0.0); set_visible(false));
                item.set_child(Some(&with!(gtk::Box::new(H, 8); append(&name), append(&del))));
            });
            factory.connect_bind(weak_cb!(self, |t, _f, item| {
                let item = item.downcast_ref::<gtk::ListItem>().expect("list item");
                let (Some(row), Some(obj)) = (item.child(), item.item().and_downcast::<gtk::StringObject>()) else { return };
                let Some(name) = row.first_child().and_downcast::<gtk::Label>() else { return };
                let Some(del) = name.next_sibling() else { return };
                let s = obj.string();
                let is_del = t.st.borrow().deleted.contains(s.as_str());
                name.set_label(&s);
                del.set_visible(is_del);
            }));
            self.dropdown.set_factory(Some(&factory));
            self.scope_group.connect_active_name_notify(weak_cb!(self, |t, g| {
                if t.filling.get() { return; }
                let on = g.active_name().as_deref() == Some("all");
                let multi = { let mut st = t.st.borrow_mut(); st.flags.0 = on; st.files.len() > 1 };
                t.revealer.set_reveal_child(!on);
                t.dropdown.set_sensitive(!on && multi);
                t.update_restore_button(false, false);
                let wanted = (!on).then(|| t.selected_file().map(|f| f.path)
                    .or_else(|| Some(t.state.upgrade()?.active_editor()?.document().path().to_path_buf()))).flatten();
                t.spawn_load(on, wanted);
            }));
            reason_group.connect_active_name_notify(weak_cb!(self, |t, g| {
                if !t.filling.get() { t.st.borrow_mut().flags.1 = g.active_name().as_deref() == Some("agent"); t.populate_list(); }
            }));
            prev_btn.connect_clicked(weak_cb!(self, |t, _b| t.jump_hunk(false)));
            next_btn.connect_clicked(weak_cb!(self, |t, _b| t.jump_hunk(true)));
            self.diff_group.connect_active_name_notify(weak_cb!(self, |t, g| {
                if t.filling.get() { return; }
                let idx = { let mut st = t.st.borrow_mut(); st.flags.2 = g.active_name().as_deref() == Some("previous"); st.selected_index };
                if let Some(i) = idx { let t2 = t.clone(); t.run(async move { t2.load_preview(i).await }); }
            }));
            self.dropdown.connect_selected_notify(weak_cb!(self, |t, d| {
                let file = { let st = t.st.borrow(); (!t.filling.get() && !st.flags.0).then(|| st.files.get(d.selected() as usize).cloned()).flatten() };
                if let Some(f) = file { let t2 = t.clone(); t.run(async move { t2.load_entries(f).await }); }
            }));
            self.list.set_header_func(weak_cb!(self, |t, row, before| {
                let hdr = {
                    let st = t.st.borrow();
                    let ux = |r: &gtk::ListBoxRow| -> Option<u64> {
                        let i = usize::try_from(r.index()).ok()?;
                        if st.flags.0 { st.project_events.get(i).map(|e| e.0) } else { st.entries.get(i).map(|e| e.unix) }
                    };
                    let (cur, this) = (ux(row), ux(row).and_then(day_key));
                    (this.is_some() && before.and_then(|b| ux(b).and_then(day_key)) != this)
                        .then(|| cur.map_or_else(String::new, day_label))
                };
                match hdr {
                    Some(txt) => {
                        let l = with!(lbl(&txt, &["caption-heading", "dim-label"], 0.0);
                            set_margin_top(if row.index() == 0 { 6 } else { 14 }), set_margin_bottom(4), set_margin_start(12));
                        row.set_header(Some(&l));
                    }
                    None => row.set_header(None::<&gtk::Widget>),
                }
            }));
            self.list.connect_row_selected(weak_cb!(self, |t, _l, row| {
                if let Some(row) = row {
                    let i = usize::try_from(row.index()).unwrap_or(usize::MAX);
                    t.st.borrow_mut().selected_index = Some(i);
                    let t2 = t.clone();
                    t.run(async move { t2.load_preview(i).await });
                } else if !t.filling.get() {
                    t.bump_gen(false);
                    t.st.borrow_mut().selected_index = None;
                    t.clear_hunk_nav();
                    t.title.set_subtitle("");
                    t.stack.set_visible_child_name("pick");
                }
            }));
            self.restore_button.connect_clicked(weak_cb!(self, |t, _b| { glib::spawn_future_local(async move { let _ = t.restore().await; }); }));
            let id = adw::StyleManager::default().connect_dark_notify(weak_cb!(self, |t, _m| t.restyle()));
            self.st.borrow_mut().style_handler = Some(id);
            self.dialog.connect_closed(weak_cb!(self, |t, _d| {
                let handler = { let mut st = t.st.borrow_mut(); st.generation += 1; st.style_handler.take() };
                if let Some(id) = handler { adw::StyleManager::default().disconnect(id); }
                TIMELINES.with_borrow_mut(|l| l.retain(|x| !Rc::ptr_eq(x, &t)));
            }));
        }
        fn run(self: &Rc<Self>, load: impl std::future::Future<Output = ()> + 'static) {
            self.st.borrow_mut().busy += 1;
            let weak = Rc::downgrade(self);
            glib::spawn_future_local(async move {
                load.await;
                if let Some(t) = weak.upgrade() { let mut st = t.st.borrow_mut(); st.busy = st.busy.saturating_sub(1); }
            });
        }
        fn display_name(&self, path: &Path) -> String {
            self.state.upgrade().map_or_else(|| path.display().to_string(), |s| review_ui::relative_name(&s, path))
        }
        fn clear_hunk_nav(&self) {
            { let mut st = self.st.borrow_mut(); st.hunk_lines.clear(); st.current_hunk = None; }
            self.hunk_nav.set_sensitive(false);
        }
        fn jump_hunk(&self, forward: bool) {
            let line = {
                let mut st = self.st.borrow_mut();
                let n = st.hunk_lines.len();
                if n == 0 { return; }
                let next = match st.current_hunk {
                    Some(i) if forward => (i + 1) % n, Some(i) => (i + n - 1) % n, None if forward => 0, None => n - 1,
                };
                st.current_hunk = Some(next);
                st.hunk_lines[next]
            };
            let buf = self.buffer();
            if let Some(mut it) = buf.iter_at_line(line) { buf.place_cursor(&it); self.preview.scroll_to_iter(&mut it, 0.0, true, 0.0, 0.15); }
        }
        fn update_restore_button(&self, enabled: bool, same: bool) {
            let proj = self.st.borrow().flags.0;
            let tip = match (enabled, proj, same) {
                (true, true, _) => "Apply this event's snapshots as changes to review",
                (true, false, _) => "Apply this snapshot as changes to review",
                (false, true, true) => "This snapshot already matches the current files",
                (false, false, true) => "This snapshot already matches the current file",
                (false, true, false) => "Select a snapshot that differs from the current files",
                (false, false, false) => "Select a snapshot that differs from the current file",
            };
            set!(self.restore_button; set_sensitive(enabled), set_tooltip_text(Some(tip)));
        }
        fn bump_gen(&self, loading: bool) -> u64 {
            let g = { let mut st = self.st.borrow_mut(); (st.generation, st.selected) = (st.generation + 1, None); st.generation };
            if loading { self.stack.set_visible_child_name("loading"); self.clear_hunk_nav(); }
            self.update_restore_button(false, false);
            g
        }
        fn populate_list(&self) {
            let (project, agent_only, _) = self.st.borrow().flags;
            let keep = |r: HistoryReason| !agent_only || !matches!(r, HistoryReason::Save);
            self.filling.set(true);
            self.list.remove_all();
            self.filling.set(false);
            let (empty, had_any, path, select_idx) = if project {
                let (ev, had) = {
                    let mut st = self.st.borrow_mut();
                    let ev: Vec<_> = st.all_project_events.iter().filter(|e| keep(e.1)).cloned().collect();
                    let had = !st.all_project_events.is_empty();
                    st.project_events = ev.clone();
                    (ev, had)
                };
                for e in &ev {
                    let files = match e.2.as_slice() { [only] => self.display_name(&only.path), many => format!("{} files", many.len()) };
                    self.list.append(&timeline_row(e.0, e.1, &format!("{} · {files}", e.1.label())));
                }
                if ev.is_empty() { self.title.set_title("Project Diff History"); }
                (ev.is_empty(), had, None, 0usize)
            } else {
                let (en, had, path, now) = {
                    let mut st = self.st.borrow_mut();
                    let now = st.current.as_deref().map(|c| fnv1a64(&[c.as_bytes()]));
                    let en: Vec<_> = st.all_file_entries.iter().filter(|e| keep(e.reason)).cloned().collect();
                    let (had, path) = (!st.all_file_entries.is_empty(), st.file_path.clone());
                    st.entries = en.clone();
                    (en, had, path, now)
                };
                for e in &en {
                    let l = e.reason.label();
                    let cap = if now == Some(e.hash) { format!("{l} · same as now") } else { l };
                    self.list.append(&timeline_row(e.unix, e.reason, &cap));
                }
                (en.is_empty(), had, path, en.iter().position(|e| now != Some(e.hash)).unwrap_or(0))
            };
            if empty {
                if agent_only && had_any {
                    self.update_restore_button(false, false);
                    { let mut st = self.st.borrow_mut(); (st.selected, st.selected_index) = (None, None); }
                    self.set_page_status("empty", "No agent or review snapshots match this filter.", "");
                } else { self.show_empty(path.as_deref()); }
                return;
            }
            if let Some(row) = i32::try_from(select_idx).ok().and_then(|i| self.list.row_at_index(i)) {
                self.list.select_row(Some(&row));
                if project { row.grab_focus(); }
            }
        }
        fn show_empty(&self, path: Option<&Path>) {
            let desc = match path {
                Some(p) => {
                    let n = p.file_name().map_or_else(String::new, |s| s.to_string_lossy().into_owned());
                    self.title.set_title(&self.display_name(p));
                    format!("Lemma keeps a copy of {} each time it is saved and before every agent turn.", glib::markup_escape_text(&n))
                }
                None => "Lemma keeps a copy of each file of the project when it is saved and before every agent turn.".into(),
            };
            self.set_page_status("empty", &desc, "");
        }
        fn fill_preview(&self, p: &Preview) {
            let cap: usize = p.rows.iter().map(|(l, _)| l.len() + 1).sum();
            let (mut text, mut runs, mut hunks, mut off) = (String::with_capacity(cap), Vec::new(), Vec::new(), 0i32);
            let mut info = Vec::with_capacity(p.rows.len());
            for (i, (line, kind)) in p.rows.iter().enumerate() {
                info.push((off, line.as_str(), *kind == RowKind::Removed, *kind == RowKind::Added));
                if *kind == RowKind::Hunk && let Ok(li) = i32::try_from(i) { hunks.push(li); }
                let next = off.saturating_add(i32::try_from(line.chars().count() + 1).unwrap_or(0));
                text.push_str(line);
                text.push('\n');
                if let Some(tag) = kind.tag() { push_tag_run(&mut runs, tag, off, next); }
                off = next;
            }
            let buf = self.buffer();
            buf.set_text(&text);
            apply_runs(&buf, runs.into_iter().chain(collect_paired_word_runs(&info)));
            let has = !hunks.is_empty();
            { let mut st = self.st.borrow_mut(); (st.hunk_lines, st.current_hunk) = (hunks, None); }
            self.hunk_nav.set_sensitive(has);
            buf.place_cursor(&buf.start_iter());
            if let Some(adj) = self.preview.vadjustment() { adj.set_value(0.0); }
        }
        fn restyle(&self) {
            let Some(state) = self.state.upgrade() else { return };
            let scheme = crate::editor::style_scheme(&state.config.editor, adw::StyleManager::default().is_dark());
            let buf = self.buffer();
            buf.set_style_scheme(scheme.as_ref());
            style_diff_tags(&buf, scheme.as_ref(), 10);
        }
        pub fn files(&self) -> Vec<HistoryFile> { self.st.borrow().files.clone() }
        pub fn selected_file(&self) -> Option<HistoryFile> { self.st.borrow().files.get(self.dropdown.selected() as usize).cloned() }
        pub fn select_file(&self, path: &Path) -> bool {
            let p = normalize(path);
            let pos = self.st.borrow().files.iter().position(|f| f.path == p);
            pos.is_some_and(|i| { self.dropdown.set_selected(i as u32); true })
        }
        pub fn entries(&self) -> Vec<HistoryEntry> { self.st.borrow().entries.clone() }
        pub fn select_entry(&self, index: usize) -> bool {
            i32::try_from(index).ok().and_then(|i| self.list.row_at_index(i)).is_some_and(|r| { self.list.select_row(Some(&r)); true })
        }
        pub fn selected_entry(&self) -> Option<HistoryEntry> { self.st.borrow().selected.as_ref()?.0.first().cloned() }
        pub fn is_project_mode(&self) -> bool { self.st.borrow().flags.0 }
        pub fn set_project_mode(&self, on: bool) { self.scope_group.set_active_name(Some(if on { "all" } else { "file" })); }
        pub fn is_step_diff(&self) -> bool { self.st.borrow().flags.2 }
        pub fn set_step_diff(&self, on: bool) { self.diff_group.set_active_name(Some(if on { "previous" } else { "current" })); }
        pub fn project_events(&self) -> Vec<(HistoryReason, Vec<PathBuf>)> {
            self.st.borrow().project_events.iter().map(|e| (e.1, e.2.iter().map(|i| i.path.clone()).collect())).collect()
        }
        pub fn same_text(&self) -> String { self.status("same").description().map(Into::into).unwrap_or_default() }
        pub fn preview_text(&self) -> String { let buf = self.buffer(); let (a, b) = buf.bounds(); buf.text(&a, &b, false).into() }
        pub fn page(&self) -> String { self.stack.visible_child_name().map(Into::into).unwrap_or_default() }
        pub fn heading(&self) -> (String, String) { (self.title.title().into(), self.title.subtitle().into()) }
        pub fn is_busy(&self) -> bool { self.st.borrow().busy > 0 }
        pub fn can_restore(&self) -> bool { self.restore_button.is_sensitive() }
        pub fn banner_shown(&self) -> bool { self.banner.is_revealed() }
    }

    async_fns! {
        async fn load_files(self: &Rc<Self>, wanted: Option<PathBuf>) {
            let Some(state) = self.state.upgrade() else { return };
            let files = history_files(&state, wanted.as_deref()).await;
            let mut deleted = HashSet::new();
            let names: Vec<String> = files.iter().map(|f| {
                let n = self.display_name(&f.path);
                if !f.exists { deleted.insert(n.clone()); }
                n
            }).collect();
            let idx = wanted.as_ref().and_then(|w| files.iter().position(|f| &f.path == w)).unwrap_or(0);
            self.filling.set(true);
            { let mut st = self.st.borrow_mut(); (st.deleted, st.files) = (deleted, files.clone()); }
            if let Some(m) = self.dropdown.model().and_downcast::<gtk::StringList>() {
                let refs: Vec<&str> = names.iter().map(String::as_str).collect();
                m.splice(0, m.n_items(), &refs);
            }
            if !files.is_empty() { self.dropdown.set_selected(idx as u32); }
            self.filling.set(false);
            self.dropdown.set_sensitive(files.len() > 1);
            match files.get(idx).cloned() {
                Some(file) => { self.load_entries(file).await; if let Some(row) = self.list.selected_row() { row.grab_focus(); } }
                None => { self.show_empty(None); self.update_restore_button(false, false); }
            }
        }
        async fn load_entries(self: &Rc<Self>, file: HistoryFile) {
            let Some(state) = self.state.upgrade() else { return };
            let g = self.bump_gen(true);
            { let mut st = self.st.borrow_mut(); (st.current, st.file_path) = (None, Some(file.path.clone())); }
            let entries = history::entries(&state, &file.path).await;
            let cur = current_text(&state, &file.path).await;
            if self.st.borrow().generation != g { return; }
            { let mut st = self.st.borrow_mut(); (st.current, st.all_file_entries) = (Some(cur), entries); }
            self.populate_list();
        }
        async fn load_project(self: &Rc<Self>) {
            let Some(state) = self.state.upgrade() else { return };
            let g = self.bump_gen(true);
            self.st.borrow_mut().selected_index = None;
            history::flush(&state).await;
            let all = history::all_entries(&state).await;
            if self.st.borrow().generation != g { return; }
            let events = group_project_events(&all);
            { let mut st = self.st.borrow_mut(); (st.all_entries, st.all_project_events) = (Rc::new(all), events); }
            self.populate_list();
        }
        async fn load_preview(self: &Rc<Self>, index: usize) {
            let Some(state) = self.state.upgrade() else { return };
            let (project, step_diff, entries, cached_cur, all_entries, unix, sub) = {
                let st = self.st.borrow();
                let (proj, _, step) = st.flags;
                if proj {
                    let Some(ev) = st.project_events.get(index).cloned() else { return };
                    let note = match ev.2.as_slice() { [only] => self.display_name(&only.path), many => format!("{} files", many.len()) };
                    (proj, step, ev.2, None, st.all_entries.clone(), ev.0, format!("{} · {note}", ev.1.label()))
                } else {
                    let (Some(e), Some(cur)) = (st.entries.get(index).cloned(), st.current.clone()) else { return };
                    let (unix, sub) = (e.unix, e.reason.label());
                    (proj, step, vec![e], Some(cur), Rc::new(st.all_file_entries.clone()), unix, sub)
                }
            };
            let g = self.bump_gen(false);
            let spinner = SpinnerGuard::arm(self, g);
            let (mut pairs, mut any_differs, mut err) = (Vec::with_capacity(entries.len()), false, None);
            for entry in &entries {
                let snap = match history::load(&state, entry).await { Ok(t) => t, Err(e) => { err = Some(e); break; } };
                let cur = match &cached_cur { Some(c) => c.clone(), None => current_text(&state, &entry.path).await };
                any_differs |= texts_differ(&cur, &snap);
                let base = if step_diff {
                    match previous_distinct_entry(&all_entries, entry) {
                        Some(prev) => history::load(&state, prev).await.unwrap_or_default(),
                        None => String::new(),
                    }
                } else { cur };
                pairs.push((self.display_name(&entry.path), base, snap));
            }
            let diff = match err {
                Some(e) => Err(e),
                None => gio::spawn_blocking(move || compare_multi(&pairs)).await.map_err(|_| "computing the differences failed".to_owned()),
            };
            drop(spinner);
            if self.st.borrow().generation != g { return; }
            self.title.set_title(&time_label(unix));
            match diff {
                Err(e) => self.set_page_status("error", &glib::markup_escape_text(&e), &sub),
                Ok(p) => {
                    let can_restore = if step_diff || project { any_differs } else { p.lines > 0 };
                    if p.lines == 0 {
                        let noun = if project { "files" } else { "file" };
                        let desc = match p.line_breaks {
                            Some((then, now)) => format!(
                                "This snapshot differs from the file now only in its line breaks: \
                                 {then} in the snapshot, {now} now. Its text is the same, so there is nothing to restore."
                            ),
                            None if step_diff => "No text difference from the previous snapshot.".into(),
                            None => format!("This snapshot has the same text as the {noun} now; there is nothing to restore."),
                        };
                        self.set_page_status("same", &desc, &sub);
                    } else {
                        self.title.set_subtitle(&format!("{sub} · +{} −{}", p.added, p.removed));
                        self.fill_preview(&p);
                        self.stack.set_visible_child_name("preview");
                    }
                    self.update_restore_button(can_restore, !can_restore);
                    self.st.borrow_mut().selected = Some((entries, !can_restore));
                }
            }
        }
        pub async fn restore(self: &Rc<Self>) -> Result<usize, String> {
            let state = self.state.upgrade().ok_or("the window is gone")?;
            let Some((entries, same)) = self.st.borrow().selected.clone() else { return Err("no snapshot is selected".into()) };
            if same || entries.is_empty() { return Ok(0); }
            self.dialog.close();
            let (mut total, mut restored) = (0usize, 0usize);
            for entry in &entries {
                let n = restore_entry(&state, entry).await.inspect_err(|e| state.toast(e))?;
                restored += usize::from(n > 0);
                total += n;
            }
            let when = time_label(entries[0].unix);
            let msg = if entries.len() == 1 {
                let name = review_ui::relative_name(&state, &entries[0].path);
                if total == 0 { format!("{name} already has the text of {when}") }
                else { format!("Restored {name} from {when}: review the changes") }
            } else if restored == 0 {
                format!("All files already match {when}")
            } else {
                let w = if restored == 1 { "1 file".into() } else { format!("{restored} files") };
                format!("Restored {w} from {when}: review the changes")
            };
            state.toast(&msg);
            Ok(total)
        }
    }
}

impl SpinnerGuard {
    fn arm(t: &Rc<Timeline>, generation: u64) -> Self {
        let slot: Rc<Cell<Option<glib::SourceId>>> = Rc::default();
        let (weak, fired) = (Rc::downgrade(t), slot.clone());
        let id = glib::timeout_add_local_once(SPINNER_DELAY.with(Cell::get), move || {
            fired.take();
            if let Some(t) = weak.upgrade() {
                let same = t.st.borrow().generation == generation;
                if same {
                    t.stack.set_visible_child_name("loading");
                }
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

impl RowKind {
    one_liners! {
        fn tag(self) -> Option<&'static str> {
            match self {
                Self::Added => Some("added"), Self::Removed => Some("removed"), Self::Hunk => Some("hunk"),
                Self::FileHeader => Some("file_header"), Self::Note => Some("note"), Self::Context => None,
            }
        }
    }
}

one_liners! {
    pub(crate) fn removed_word_rgba(dark: bool) -> gtk::gdk::RGBA {
        let (r, g, b, a) = if dark { (0xf6u8, 0x61u8, 0x51u8, 0.34) } else { (0xe0, 0x1b, 0x24, 0.26) };
        gtk::gdk::RGBA::new(f32::from(r) / 255., f32::from(g) / 255., f32::from(b) / 255., a)
    }
    pub(crate) fn push_tag_run(runs: &mut Vec<(&'static str, i32, i32)>, tag: &'static str, s: i32, e: i32) {
        if let Some(l) = runs.last_mut() && l.0 == tag && l.2 == s { l.2 = e; } else { runs.push((tag, s, e)); }
    }
    pub(crate) fn style_diff_tags(buffer: &sourceview5::Buffer, scheme: Option<&sourceview5::StyleScheme>, header_above: i32) {
        let (pal, tbl) = (Palette::new(None, buffer), buffer.tag_table());
        let tag = |n: &str| tbl.lookup(n).unwrap_or_else(|| { let t = gtk::TextTag::new(Some(n)); tbl.add(&t); t });
        let fg = scheme.and_then(|s| s.style("text")).filter(|s| s.is_foreground_set())
            .and_then(|s| s.foreground()).and_then(|v| gtk::gdk::RGBA::parse(&v).ok())
            .unwrap_or(if pal.dark { gtk::gdk::RGBA::WHITE } else { gtk::gdk::RGBA::BLACK });
        let dim = gtk::gdk::RGBA::new(fg.red(), fg.green(), fg.blue(), 0.55);
        tag("added").set_paragraph_background_rgba(Some(&pal.added));
        tag("added_word").set_background_rgba(Some(&pal.added_word));
        set!(tag("removed"); set_paragraph_background_rgba(Some(&pal.deleted_bg)), set_foreground_rgba(Some(&pal.deleted_fg)));
        tag("removed_word").set_background_rgba(Some(&removed_word_rgba(pal.dark)));
        set!(tag("hunk"); set_foreground_rgba(Some(&dim)), set_paragraph_background_rgba(Some(&pal.band)), set_pixels_above_lines(6));
        set!(tag("file_header"); set_weight(700), set_paragraph_background_rgba(Some(&pal.band)), set_pixels_above_lines(header_above), set_pixels_below_lines(2));
        set!(tag("note"); set_foreground_rgba(Some(&dim)), set_style(pango::Style::Italic));
    }
    pub(crate) fn apply_runs(buffer: &sourceview5::Buffer, runs: impl IntoIterator<Item = (&'static str, i32, i32)>) {
        let tbl = buffer.tag_table();
        for (name, s, e) in runs {
            if let Some(tag) = tbl.lookup(name) { buffer.apply_tag(&tag, &buffer.iter_at_offset(s), &buffer.iter_at_offset(e)); }
        }
    }
    pub(crate) fn collect_paired_word_runs(lines: &[(i32, &str, bool, bool)]) -> Vec<(&'static str, i32, i32)> {
        let (mut out, mut i) = (Vec::new(), 0);
        while i < lines.len() {
            if !lines[i].2 { i += 1; continue; }
            let rs = i;
            while i < lines.len() && lines[i].2 { i += 1; }
            let (re, as_) = (i, i);
            while i < lines.len() && lines[i].3 { i += 1; }
            for k in 0..(re - rs).min(i - as_) {
                let ((ro, rl, _, _), (ao, al, _, _)) = (lines[rs + k], lines[as_ + k]);
                let ((ob, rp), (nb, ap)) = (strip_diff_prefix(rl), strip_diff_prefix(al));
                let (rsp, asp) = token_diff_spans(ob, nb);
                for (tag, base, body, spans) in [("removed_word", ro.saturating_add(rp), ob, rsp), ("added_word", ao.saturating_add(ap), nb, asp)] {
                    for sp in spans {
                        let (s, e) = (base.saturating_add(byte_to_chars(body, sp.start)), base.saturating_add(byte_to_chars(body, sp.end)));
                        if s < e { out.push((tag, s, e)); }
                    }
                }
            }
        }
        out
    }
    pub(crate) fn strip_diff_prefix(line: &str) -> (&str, i32) {
        match line.as_bytes().first() { Some(b'+' | b'-' | b' ') => (&line[1..], 1), _ => (line, 0) }
    }
    pub(crate) fn byte_to_chars(s: &str, byte: usize) -> i32 { i32::try_from(s[..byte.min(s.len())].chars().count()).unwrap_or(0) }
    fn tokenize_latex_line(s: &str) -> Vec<Range<usize>> {
        let (mut out, b, mut i) = (Vec::new(), s.as_bytes(), 0);
        while i < b.len() {
            let start = i;
            if b[i] == b'\\' {
                i += 1;
                if i < b.len() && b[i].is_ascii_alphabetic() { while i < b.len() && b[i].is_ascii_alphabetic() { i += 1; } }
                else if let Some(c) = s[i..].chars().next() { i += c.len_utf8(); }
            } else if b[i].is_ascii_whitespace() {
                while i < b.len() && b[i].is_ascii_whitespace() { i += 1; }
            } else if let Some(c) = s[i..].chars().next() {
                i += c.len_utf8();
                if c.is_alphanumeric() { while let Some(n) = s[i..].chars().next().filter(|n| n.is_alphanumeric()) { i += n.len_utf8(); } }
            } else { break; }
            out.push(start..i);
        }
        out
    }
    pub(crate) fn token_diff_spans(old: &str, new: &str) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
        if old == new || old.trim().is_empty() || new.trim().is_empty() { return (Vec::new(), Vec::new()); }
        let (a, b) = (tokenize_latex_line(old), tokenize_latex_line(new));
        let (at, bt): (Vec<&str>, Vec<&str>) = (a.iter().map(|r| &old[r.clone()]).collect(), b.iter().map(|r| &new[r.clone()]).collect());
        let (mut rem, mut add) = (Vec::new(), Vec::new());
        for op in similar::capture_diff_slices(similar::Algorithm::Myers, &at, &bt) {
            if !matches!(op, similar::DiffOp::Equal { .. }) {
                let (or, nr) = (op.old_range(), op.new_range());
                if !or.is_empty() { rem.push(a[or.start].start..a[or.end - 1].end); }
                if !nr.is_empty() { add.push(b[nr.start].start..b[nr.end - 1].end); }
            }
        }
        let nb = |s: &str| s.bytes().filter(|b| !b.is_ascii_whitespace()).count();
        let ch = |s: &str, sp: &[Range<usize>]| sp.iter().map(|r| nb(&s[r.clone()])).sum::<usize>();
        let (onb, nnb) = (nb(old), nb(new));
        if onb > 0 && ch(old, &rem) * 5 > onb * 4 && nnb > 0 && ch(new, &add) * 5 > nnb * 4 { return (Vec::new(), Vec::new()); }
        (rem, add)
    }
    fn normalized_bytes(s: &str) -> impl Iterator<Item = u8> + '_ {
        let (bytes, mut i) = (s.as_bytes(), 0);
        std::iter::from_fn(move || {
            let &b = bytes.get(i)?;
            i += if b == b'\r' { 1 + usize::from(bytes.get(i + 1) == Some(&b'\n')) } else { 1 };
            Some(if b == b'\r' { b'\n' } else { b })
        })
    }
    fn texts_differ(a: &str, b: &str) -> bool {
        a != b && ((!a.contains('\r') && !b.contains('\r')) || !normalized_bytes(a).eq(normalized_bytes(b)))
    }
    fn compare(rel: &str, current: &str, snapshot: &str) -> Preview {
        if current != snapshot && !texts_differ(current, snapshot) {
            return Preview { line_breaks: Some((line_breaks(snapshot), line_breaks(current))), ..Default::default() };
        }
        preview_of(&lemma_review::unified_diff(rel, current, snapshot))
    }
    fn line_breaks(text: &str) -> &'static str {
        let crlf = text.matches("\r\n").count();
        match (crlf > 0, text.matches('\n').count() > crlf, text.matches('\r').count() > crlf) {
            (true, false, false) => "Windows (CRLF)", (false, _, false) => "Unix (LF)",
            (false, false, true) => "old Mac (CR)", _ => "mixed",
        }
    }
    fn preview_of(diff: &str) -> Preview {
        let mut p = Preview::default();
        for line in diff.lines().skip_while(|l| l.starts_with("--- ") || l.starts_with("+++ ")) {
            p.lines += 1;
            let kind = match line.as_bytes().first() {
                Some(b'+') => { p.added += 1; RowKind::Added }
                Some(b'-') => { p.removed += 1; RowKind::Removed }
                Some(b'@') => RowKind::Hunk,
                Some(b'\\') => RowKind::Note,
                _ => RowKind::Context,
            };
            if p.rows.len() < MAX_PREVIEW_LINES { p.rows.push((line.to_owned(), kind)); }
        }
        if p.lines > p.rows.len() { p.rows.push((format!("… {} more lines", p.lines - p.rows.len()), RowKind::Note)); }
        p
    }
    fn group_project_events(all: &[HistoryEntry]) -> Vec<ProjectEvent> {
        let mut events: Vec<ProjectEvent> = Vec::new();
        for entry in all {
            let same = events.last().is_some_and(|p| {
                if let (Some(a), Some(b)) = (p.2.first().and_then(|e| e.group), entry.group) { return a == b && p.1 == entry.reason; }
                matches!(entry.reason, HistoryReason::Turn(_) | HistoryReason::TurnAfter(_)) && p.1 == entry.reason && p.0.abs_diff(entry.unix) <= 2
            });
            if same {
                let last = events.last_mut().expect("checked");
                if !last.2.iter().any(|e| e.path == entry.path) { last.2.push(entry.clone()); }
            } else { events.push(ProjectEvent(entry.unix, entry.reason, vec![entry.clone()])); }
        }
        events.iter_mut().for_each(|e| e.2.sort_by(|a, b| a.path.cmp(&b.path)));
        events
    }
    fn compare_multi(files: &[(String, String, String)]) -> Preview {
        if let [(rel, base, snap)] = files { return compare(rel, base, snap); }
        let mut p = Preview::default();
        for (rel, base, snap) in files {
            let sub = compare(rel, base, snap);
            if sub.lines == 0 { continue; }
            (p.added, p.removed, p.lines) = (p.added + sub.added, p.removed + sub.removed, p.lines + sub.lines);
            if p.rows.len() < MAX_PREVIEW_LINES { p.rows.push((format!("── {rel}  (+{} −{}) ──", sub.added, sub.removed), RowKind::FileHeader)); }
            p.rows.extend(sub.rows.into_iter().take(MAX_PREVIEW_LINES.saturating_sub(p.rows.len())));
        }
        if p.lines > p.rows.len() && p.rows.len() == MAX_PREVIEW_LINES {
            p.rows.push((format!("… {} more lines", p.lines.saturating_sub(p.rows.len())), RowKind::Note));
        }
        p
    }
    fn timeline_row(unix: u64, reason: HistoryReason, caption: &str) -> gtk::ListBoxRow {
        let icon = match reason {
            HistoryReason::Save => "document-save-symbolic",
            HistoryReason::Turn(_) | HistoryReason::TurnAfter(_) => "chat-message-new-symbolic",
            HistoryReason::Accept => "object-select-symbolic",
            HistoryReason::Reject => "edit-undo-symbolic",
        };
        let time = lbl(&clock_label(unix), &["numeric"], 0.0);
        let sub = with!(lbl(caption, &["caption", "dim-label"], 0.0); set_ellipsize(pango::EllipsizeMode::End));
        let text = with!(gtk::Box::new(V, 2); append(&time), append(&sub));
        let img = with!(gtk::Image::from_icon_name(icon); add_css_class("dim-label"));
        let bx = with!(gtk::Box::new(H, 10); append(&img), append(&text), set_margin_top(4), set_margin_bottom(4));
        let row = with!(gtk::ListBoxRow::new(); set_child(Some(&bx)));
        a11y(&row, &format!("{}, {caption}", time_label(unix)));
        row
    }
    fn local(unix: u64) -> Option<glib::DateTime> { glib::DateTime::from_unix_local(i64::try_from(unix).ok()?).ok() }
    fn clock_label(unix: u64) -> String { local(unix).and_then(|t| t.format("%H:%M:%S").ok()).map_or_else(|| unix.to_string(), Into::into) }
    fn day_key(unix: u64) -> Option<(i32, i32)> { local(unix).map(|t| (t.year(), t.day_of_year())) }
    fn day_label(unix: u64) -> String {
        let (Some(t), Ok(now)) = (local(unix), glib::DateTime::now_local()) else { return String::new() };
        let mid = |d: &glib::DateTime| glib::DateTime::from_local(d.year(), d.month(), d.day_of_month(), 0, 0, 0.0).ok();
        let days = match (mid(&now), mid(&t)) { (Some(a), Some(b)) => (a.difference(&b).as_seconds() + 43_200) / 86_400, _ => i64::MAX };
        let fmt = |f: &str| t.format(f).map_or_else(|_| String::new(), |s| s.trim().to_owned());
        match days { 0 => "Today".into(), 1 => "Yesterday".into(), 2..=6 => fmt("%A"), _ if t.year() == now.year() => fmt("%A %e %B"), _ => fmt("%e %B %Y") }
    }
    fn time_label(unix: u64) -> String {
        let (day, clock) = (day_label(unix), local(unix).and_then(|t| t.format("%H:%M").ok()).map_or_else(String::new, Into::into));
        if day.is_empty() { clock } else { format!("{day}, {clock}") }
    }
}

fn previous_distinct_entry<'a>(
    all: &'a [HistoryEntry],
    entry: &HistoryEntry,
) -> Option<&'a HistoryEntry> {
    let pos = all.iter().position(|e| e == entry)?;
    all[pos + 1..]
        .iter()
        .find(|e| e.path == entry.path && e.hash != entry.hash)
}

async_fns! {
    async fn history_files(state: &Rc<WindowState>, wanted: Option<&Path>) -> Vec<HistoryFile> {
        history::flush(state).await;
        let open: Vec<PathBuf> = state.editors().iter().map(|e| e.document().path().to_path_buf()).collect();
        let dir = {
            let root = state.workspace.root();
            state.paths.as_ref().map(|p| history::project_dir(&p.history_dir(), root.path()))
        };
        let wanted = wanted.map(Path::to_path_buf);
        gio::spawn_blocking(move || {
            let mut paths = HashSet::new();
            if let Some(dir) = dir && let Ok(txt) = std::fs::read_to_string(dir.join("index.jsonl")) {
                paths.extend(txt.lines().filter_map(|l| serde_json::from_str::<IndexLine>(l).ok()).map(|l| l.path));
            }
            paths.extend(wanted);
            let mut files: Vec<_> = paths.into_iter().map(|path| {
                let (exists, tab) = (path.is_file(), open.iter().position(|o| *o == path));
                let rank = match (tab.is_some(), exists) { (true, _) => 0u8, (false, true) => 1, (false, false) => 2 };
                (rank, tab.unwrap_or(usize::MAX), path, exists)
            }).collect();
            files.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
            files.into_iter().map(|(_, _, path, exists)| HistoryFile { path, exists }).collect()
        }).await.unwrap_or_default()
    }
    async fn current_text(state: &Rc<WindowState>, path: &Path) -> String {
        if let Some(doc) = state.workspace.get(path) { return doc.text(); }
        let path = path.to_path_buf();
        gio::spawn_blocking(move || Some(crate::saver::decode(&std::fs::read(&path).ok()?, None).ok()?.text))
            .await.ok().flatten().unwrap_or_default()
    }
    async fn restore_entry(state: &Rc<WindowState>, entry: &HistoryEntry) -> Result<usize, String> {
        let path = entry.path.clone();
        let deleted = state.workspace.get(&path).is_none() && !path.exists();
        let in_root = deleted && path.starts_with(state.workspace.root().path());
        if in_root && let Some(p) = path.parent() {
            std::fs::create_dir_all(p).map_err(|e| format!("Could not create {}: {e}", p.display()))?;
        }
        let doc = state.open_file(&path).await?.document().clone();
        if deleted { review_ui::start_review(&doc, true); }
        let count = history::restore(state, &doc, entry).await?;
        let first = doc.review.borrow().as_ref().and_then(|r| Some(r.hunks().first()?.cur_lines.start));
        if let Some(line) = first { review_ui::show_line(state, &doc, line); }
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_breaks_and_previews() {
        let (crlf, lf) = ("one\r\ntwo\r\n", "one\ntwo\n");
        let p = compare("a.tex", lf, crlf);
        assert_eq!(
            (p.lines, p.added, p.removed, p.line_breaks),
            (0, 0, 0, Some(("Windows (CRLF)", "Unix (LF)")))
        );
        assert_eq!(
            compare("a.tex", "one\rtwo\r\n", lf).line_breaks,
            Some(("Unix (LF)", "mixed"))
        );
        assert_eq!(
            (line_breaks("one\rtwo\r"), line_breaks("no break")),
            ("old Mac (CR)", "Unix (LF)")
        );
        assert_eq!(compare("a.tex", crlf, crlf).line_breaks, None);
        let ch = compare("a.tex", lf, "one\r\nTWO\r\n");
        assert_eq!((ch.line_breaks, ch.added, ch.removed), (None, 2, 2));
        let d = lemma_review::unified_diff("a.tex", "one\ntwo\nthree\n", "one\n2\nthree\nfour\n");
        let p = preview_of(&d);
        assert_eq!((p.added, p.removed, p.rows[0].1), (2, 1, RowKind::Hunk));
        assert!(p.rows.iter().all(|(l, _)| !l.starts_with("+++")));
        assert!(
            p.rows.contains(&("-two".into(), RowKind::Removed))
                && p.rows.contains(&("+four".into(), RowKind::Added))
        );
        assert_eq!(preview_of("").lines, 0);
        let long: String = (0..MAX_PREVIEW_LINES + 10)
            .map(|i| format!("{i}\n"))
            .collect();
        let p = preview_of(&lemma_review::unified_diff("a.tex", "", &long));
        assert_eq!(
            (p.rows.len(), p.added),
            (MAX_PREVIEW_LINES + 1, MAX_PREVIEW_LINES + 10)
        );
        assert!(
            p.rows
                .last()
                .is_some_and(|(n, k)| *k == RowKind::Note && n.contains("more lines"))
        );
    }

    #[test]
    fn reasons_days_events_and_tokens() {
        assert_eq!(
            (
                HistoryReason::Turn(3).label(),
                HistoryReason::TurnAfter(3).label(),
                HistoryReason::Accept.label()
            ),
            (
                "Before agent turn 3".into(),
                "After agent turn 3".into(),
                "Accepted changes".into()
            )
        );
        let now = glib::DateTime::now_local().unwrap().to_unix() as u64;
        assert_eq!(
            (day_label(now).as_str(), day_label(now - 86_400).as_str()),
            ("Today", "Yesterday")
        );
        assert!(time_label(now).starts_with("Today, ") && clock_label(now).len() == 8);
        assert_ne!(day_key(now), day_key(now - 86_400));
        let mk = |p: &str, unix, hash, reason, group| HistoryEntry {
            path: p.into(),
            unix,
            hash,
            reason,
            group,
        };
        let g = group_project_events(&[
            mk("/p/b.tex", 300, 3, HistoryReason::Accept, Some(99)),
            mk("/p/a.tex", 300, 4, HistoryReason::Accept, Some(99)),
            mk("/p/b.tex", 200, 2, HistoryReason::TurnAfter(1), None),
            mk("/p/a.tex", 200, 1, HistoryReason::TurnAfter(1), None),
            mk("/p/a.tex", 100, 0, HistoryReason::Save, None),
        ]);
        let gs: Vec<_> = g.iter().map(|e| (e.1, e.2.len())).collect();
        assert_eq!(
            gs,
            [
                (HistoryReason::Accept, 2),
                (HistoryReason::TurnAfter(1), 2),
                (HistoryReason::Save, 1)
            ]
        );
        let sh = [
            mk("/p/a.tex", 300, 4, HistoryReason::Accept, Some(99)),
            mk("/p/a.tex", 250, 4, HistoryReason::TurnAfter(1), None),
            mk("/p/a.tex", 100, 1, HistoryReason::Turn(1), None),
        ];
        assert_eq!(previous_distinct_entry(&sh, &sh[0]).unwrap().hash, 1);
        let m = compare_multi(&[
            ("a.tex".into(), "old a\n".into(), "new a\n".into()),
            ("b.tex".into(), "same\n".into(), "same\n".into()),
            ("c.tex".into(), "old c\n".into(), "new c\nline2\n".into()),
        ]);
        let hdrs: Vec<&str> = m
            .rows
            .iter()
            .filter(|(_, k)| *k == RowKind::FileHeader)
            .map(|(s, _)| s.as_str())
            .collect();
        assert_eq!((m.added, m.removed, hdrs.len()), (3, 2, 2));
        assert!(hdrs[0].contains("a.tex") && hdrs[1].contains("c.tex"));
        let (old, new) = (
            r"Let $\alpha_1 + \beta = \gamma$ be exact.",
            r"Let $\alpha_2 + \delta = \gamma$ be exact.",
        );
        let (rem, add) = token_diff_spans(old, new);
        let rs: Vec<&str> = rem.iter().map(|r| &old[r.clone()]).collect();
        let as_: Vec<&str> = add.iter().map(|r| &new[r.clone()]).collect();
        assert_eq!(
            (rs.as_slice(), as_.as_slice()),
            (&["1", r"\beta"][..], &["2", r"\delta"][..])
        );
        assert_eq!(
            token_diff_spans("Completely old sentence here.", "Totally unrelated text."),
            (vec![], vec![])
        );
    }
}
