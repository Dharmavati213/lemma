//! Changes sidebar page (`window::PAGE_CHANGES`): lazy-built review list and unified diff view.

use crate::document::DocRef;
use crate::history_ui::{apply_runs, collect_paired_word_runs, push_tag_run, style_diff_tags};
use crate::review_ui::{self, Decision, GroupKind, ReviewSummary};
use crate::ui::icon_button;
use crate::weak_cb;
use crate::window::{PAGE_CHANGES, WindowState};
use adw::prelude::*;
use gtk::Align::Center;
use gtk::Orientation::{Horizontal as H, Vertical as V};
use gtk::{Box as GBox, Button, Label, ListBox};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::{Rc, Weak};

type DiffFp = Vec<(PathBuf, u64, usize)>;
type DiffInput = (String, String, String);
type DiffInputs = (Vec<DiffInput>, HashMap<String, PathBuf>);
type DiffTarget = Option<(PathBuf, u32)>;

macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),+ $(,)?) => {{ let __w = $w; $(__w.$m($($a),*);)+ __w }};
}
macro_rules! structs {
    ($($(#[$m:meta])* $vis:vis struct $n:ident { $($f:ident: $t:ty),* $(,)? })*) => {
        $($(#[$m])* $vis struct $n { $($f: $t),* })*
    };
}
macro_rules! one_liners {
    ($($vis:vis fn $name:ident($($arg:tt)*) $(-> $ret:ty)? { $($body:tt)* })*) => {
        $($vis fn $name($($arg)*) $(-> $ret)? { $($body)* })*
    };
}
macro_rules! body {
    ($($t:tt)*) => {{ $($t)* }};
}

#[derive(Clone, PartialEq, Eq)]
struct Row(PathBuf, String, String, u32, u32, Option<GroupKind>);
#[derive(Clone, PartialEq, Eq)]
struct Group(GroupKind, String, bool, bool, Vec<Row>);
#[derive(Clone, PartialEq, Eq)]
struct Model(bool, Vec<Group>, Option<(u32, String, bool)>);
struct FileRow(adw::ActionRow, Label, Label, Button, Button);
struct GroupUi(Group, GBox, Option<(GBox, Label)>, ListBox, Vec<FileRow>);
struct PanelUi(Label, gtk::Stack, GBox, GBox, GBox, adw::ToggleGroup);
struct Scanned<'a>(
    Vec<DiffTarget>,
    Vec<(&'static str, i32, i32)>,
    Vec<(i32, &'a str, bool, bool)>,
);

structs! {
    #[derive(Default)]
    struct State { has: (bool, bool, bool), diff: (bool, u64, DiffFp, Vec<DiffTarget>), shown: Option<Model>, pending: Option<Model>, groups: Vec<GroupUi> }
    pub struct ChangesPanel { me: Weak<Self>, state: Weak<WindowState>, root: GBox, undo_turn: Button, diff_toggle: gtk::ToggleButton, ui: OnceCell<PanelUi>, diff_buf: OnceCell<sourceview5::Buffer>, syncing_view: Cell<bool>, st: RefCell<State> }
}

one_liners! {
    fn a11y(w: &impl IsA<gtk::Widget>, l: &str) { w.as_ref().update_property(&[gtk::accessible::Property::Label(l)]); }
    fn bx(o: gtk::Orientation, sp: i32, [t, b, s, e]: [i32; 4]) -> GBox { set!(GBox::new(o, sp); set_margin_top(t), set_margin_bottom(b), set_margin_start(s), set_margin_end(e)) }
    fn lbl(text: Option<&str>, cls: &[&str]) -> Label { let l = Label::new(text); cls.iter().for_each(|c| l.add_css_class(c)); l }
    fn act_btn(label: &str, act: &str, tip: Option<&str>, cls: Option<&str>) -> Button { let b = set!(Button::with_label(label); set_action_name(Some(act)), set_tooltip_text(tip)); if let Some(c) = cls { b.add_css_class(c); } b }
    fn diff_for(inputs: &[DiffInput]) -> String { inputs.iter().map(|(n, b, c)| lemma_review::unified_diff(n, b, c)).collect() }
    fn row_pairs(rows: &[Row]) -> Vec<(String, String)> { rows.iter().map(|r| (r.1.clone(), r.2.clone())).collect() }
}

impl ChangesPanel {
    one_liners! {
        pub fn widget(&self) -> &GBox { &self.root }
        pub fn diff_toggle(&self) -> &gtk::ToggleButton { &self.diff_toggle }
        pub fn undo_turn_button(&self) -> &Button { &self.undo_turn }
        pub fn rows(&self) -> Vec<(String, String)> { self.with_shown(|m| m.1.iter().flat_map(|g| row_pairs(&g.4)).collect()) }
        pub fn groups(&self) -> Vec<(String, Vec<(String, String)>)> { self.with_shown(|m| if m.0 { m.1.iter().map(|g| (g.1.clone(), row_pairs(&g.4))).collect() } else { Vec::new() }) }
        pub fn page(&self) -> Option<String> { self.ui.get().map_or_else(|| Some(self.desired_page().into()), |u| u.1.visible_child_name().map(String::from)) }
        fn desired_page(&self) -> &'static str { match (self.st.borrow().has.0, self.diff_toggle.is_active()) { (false, _) => "empty", (true, true) => "diff", (true, false) => "list" } }
        fn show_pending(&self, state: &Rc<WindowState>) { let Some(m) = self.st.borrow_mut().pending.take() else { return }; self.update(state, &m); self.st.borrow_mut().shown = Some(m); }
    }
    fn with_shown<T: Default>(&self, f: impl FnOnce(&Model) -> T) -> T {
        if let Some(s) = self.state.upgrade() {
            self.show_pending(&s);
        }
        self.st.borrow().shown.as_ref().map(f).unwrap_or_default()
    }

    fn new(state: &Rc<WindowState>) -> Rc<Self> {
        body! {
            let root = GBox::new(V, 0);
            let undo_turn = set!(icon_button("document-revert-symbolic", "Undo Last Turn", &["flat"]); set_action_name(Some("win.review-undo-turn")), set_visible(false));
            root.append(&undo_turn);
            let p = Rc::new_cyclic(|me| Self { me: me.clone(), state: Rc::downgrade(state), root, undo_turn, diff_toggle: gtk::ToggleButton::new(), ui: OnceCell::new(), diff_buf: OnceCell::new(), syncing_view: Cell::new(false), st: RefCell::default() });
            p.diff_toggle.connect_toggled(weak_cb!(&p, |p, t| p.on_view_mode(t.is_active(), true)));
            p.root.connect_map(weak_cb!(&p, |p, _w| {
                let Some(s) = p.state.upgrade() else { return };
                p.ensure_ui(&s);
                p.show_pending(&s);
                let stale = p.st.borrow().diff.0;
                if p.diff_toggle.is_active() && stale { p.schedule_diff(&s, &review_ui::reviewed_documents(&s.workspace)); }
            }));
            p.root.connect_unmap(weak_cb!(&p, |p, _w| p.clear_diff(p.diff_toggle.is_active())));
            p
        }
    }

    fn on_view_mode(&self, diff: bool, from_toggle: bool) {
        if self.syncing_view.replace(true) {
            return;
        }
        if !from_toggle {
            self.diff_toggle.set_active(diff);
        } else if let Some(ui) = self.ui.get() {
            ui.5.set_active_name(Some(if diff { "diff" } else { "list" }));
        }
        self.syncing_view.set(false);
        if let Some(s) = self.state.upgrade() {
            self.refresh(&s, &review_ui::review_summary(&s));
        }
    }

    fn ensure_ui(&self, state: &Rc<WindowState>) -> &PanelUi {
        let ui = self.ui.get_or_init(|| {
            if self.undo_turn.parent().is_some() { self.root.remove(&self.undo_turn); }
            let title = set!(lbl(Some("Pending Changes"), &["heading"]); set_xalign(0.0), set_hexpand(true), set_ellipsize(pango::EllipsizeMode::End));
            let hist = set!(icon_button("document-open-recent-symbolic", "Project Diff History (Ctrl+Alt+H)", &["flat"]); set_action_name(Some("win.project-history")));
            a11y(&hist, "Project Diff History");
            let vm = set!(adw::ToggleGroup::new(); set_valign(Center), set_sensitive(false));
            for (n, i, tip) in [("list", "view-list-symbolic", "File List"), ("diff", "document-edit-symbolic", "Unified Diff")] {
                vm.add(set!(adw::Toggle::new(); set_name(Some(n)), set_icon_name(Some(i)), set_tooltip(tip)));
            }
            vm.set_active_name(Some(if self.diff_toggle.is_active() { "diff" } else { "list" }));
            if let Some(me) = self.me.upgrade() {
                vm.connect_active_name_notify(weak_cb!(&me, |p, g| p.on_view_mode(g.active_name().as_deref() == Some("diff"), false)));
            }
            let header = set!(bx(H, 6, [6, 6, 12, 6]); append(&title), append(&hist), append(&vm));

            let tip = |l: &str, a: &str| review_ui::shortcut_label(&state.app, a).map_or_else(|| l.into(), |k| format!("{l} ({k})"));
            let nav = set!(bx(H, 0, [0; 4]); add_css_class("linked"), set_valign(Center));
            for (i, l, a) in [("go-up-symbolic", "Previous Change", "win.review-prev"), ("go-down-symbolic", "Next Change", "win.review-next")] {
                let b = set!(icon_button(i, &tip(l, a), &[]); set_action_name(Some(a)));
                a11y(&b, l);
                nav.append(&b);
            }
            let rt = tip("Reading Mode", "win.review-reading-mode");
            let rd = set!(gtk::ToggleButton::new(); set_icon_name("view-reveal-symbolic"), set_action_name(Some("win.review-reading-mode")), set_tooltip_text(Some(&rt)), add_css_class("flat"), set_valign(Center));
            a11y(&rd, "Reading Mode");
            let rbar = set!(bx(H, 6, [0, 6, 8, 6]); set_visible(false), append(&nav), append(&rd), append(&set!(GBox::new(H, 0); set_hexpand(true))), append(&self.undo_turn));

            let lists = GBox::new(V, 18);
            let content = set!(bx(V, 12, [4, 8, 8, 8]); append(&lists));
            let list_page = set!(gtk::ScrolledWindow::new(); set_child(Some(&content)), set_vexpand(true), set_hscrollbar_policy(gtk::PolicyType::Never));

            let btns = set!(bx(H, 6, [8; 4]); set_homogeneous(true));
            for (v, a, c) in [("Accept", "win.review-accept-all", None), ("Reject", "win.review-reject-all", Some("destructive-action"))] {
                btns.append(&set!(act_btn(&format!("{v} All"), a, Some(&tip(&format!("{v} every change in every file"), a)), c); set_hexpand(true)));
            }
            let bottom = set!(bx(V, 0, [0; 4]); set_visible(false), append(&gtk::Separator::new(H)), append(&btns));

            let eh = set!(act_btn("Diff History", "win.project-history", None, Some("pill")); set_halign(Center));
            let empty = set!(adw::StatusPage::new(); set_icon_name(Some("document-edit-symbolic")), set_title("No Changes"), set_description(Some("Edits made by the agent appear here for review.")), set_child(Some(&eh)), add_css_class("compact"));
            let stack = set!(gtk::Stack::new(); set_vexpand(true), add_named(&empty, Some("empty")), add_named(&list_page, Some("list")));
            set!(&self.root; append(&header), append(&rbar), append(&stack), append(&bottom));
            PanelUi(title, stack, bottom, rbar, lists, vm)
        });
        self.sync_chrome(ui, state);
        ui
    }

    fn ensure_diff_in(&self, ui: &PanelUi, state: &Rc<WindowState>) -> &sourceview5::Buffer {
        self.diff_buf.get_or_init(|| {
            let diff = sourceview5::Buffer::new(None::<&gtk::TextTagTable>);
            let v = set!(gtk::TextView::with_buffer(&diff); set_editable(false), set_cursor_visible(false), set_monospace(true), set_wrap_mode(gtk::WrapMode::None), set_left_margin(8), set_right_margin(8), set_top_margin(6), set_bottom_margin(6));
            a11y(&v, "Unified diff of the agent's changes");
            let click = set!(gtk::GestureClick::new(); set_button(1));
            let (weak, vref) = (self.me.clone(), v.clone());
            click.connect_released(move |_, n, x, y| {
                let (Some(p), true) = (weak.upgrade(), n == 1) else { return };
                if p.diff_buf.get().is_none_or(|b| b.has_selection()) { return; }
                let (_, by) = vref.window_to_buffer_coords(gtk::TextWindowType::Widget, x as i32, y as i32);
                let Ok(i) = usize::try_from(vref.line_at_y(by).0.line()) else { return };
                let hit = p.st.borrow().diff.3.get(i).cloned().flatten();
                if let Some((path, line)) = hit && let Some(s) = p.state.upgrade() && let Some(doc) = s.workspace.get(&path) {
                    s.sidebar.dismiss_overlay();
                    review_ui::show_line(&s, &doc, line);
                }
            });
            v.add_controller(click);
            style_diff_tags(&diff, None, 8);
            ui.1.add_named(&set!(gtk::ScrolledWindow::new(); set_child(Some(&v)), set_vexpand(true)), Some("diff"));
            let weak = self.me.clone();
            let id = RefCell::new(Some(adw::StyleManager::default().connect_dark_notify(move |_| {
                if let Some(b) = weak.upgrade().and_then(|p| p.diff_buf.get().cloned()) { style_diff_tags(&b, None, 8); }
            })));
            state.window.connect_destroy(move |_| { if let Some(id) = id.take() { adw::StyleManager::default().disconnect(id); } });
            diff
        })
    }

    fn sync_chrome(&self, ui: &PanelUi, state: &Rc<WindowState>) {
        body! {
            let (has, named, undo_run) = self.st.borrow().has;
            ui.0.set_label(if has && !named { "Agent Changes" } else { "Pending Changes" });
            ui.2.set_visible(has);
            ui.3.set_visible(has);
            ui.5.set_sensitive(has);
            self.undo_turn.set_sensitive(!undo_run);
            let page = self.desired_page();
            if page == "diff" { self.ensure_diff_in(ui, state); }
            ui.1.set_visible_child_name(page);
        }
    }

    pub fn diff_text(&self) -> String {
        body! {
            let stale = self.st.borrow().diff.0;
            if stale && let Some(s) = self.state.upgrade() {
                self.st.borrow_mut().diff.1 += 1;
                let docs = review_ui::reviewed_documents(&s.workspace);
                let (fp, (inputs, map)) = (diff_fingerprint(&docs), collect_diff_inputs(&s, &docs));
                self.set_diff_text(&s, &diff_for(&inputs), &map);
                let d = &mut self.st.borrow_mut().diff;
                (d.2, d.0) = (fp, false);
            }
            self.diff_buf.get().map_or_else(String::new, |b| { let (a, z) = b.bounds(); b.text(&a, &z, false).into() })
        }
    }

    pub fn refresh(&self, state: &Rc<WindowState>, summary: &ReviewSummary) {
        body! {
            let total = u32::try_from(summary.hunks).unwrap_or(u32::MAX);
            state.set_sidebar_badge(PAGE_CHANGES, total, total > 0);
            let (m, has, mapped) = (build_model(state, summary), !summary.docs.is_empty(), self.root.is_mapped());
            let apply = {
                let mut st = self.st.borrow_mut();
                st.has = (has, m.1.iter().any(|g| g.3), m.2.as_ref().is_some_and(|x| x.2));
                let same = st.shown.as_ref() == Some(&m);
                st.pending = (!same && !mapped).then(|| m.clone());
                !same && mapped
            };
            match &m.2 {
                Some((_, l, run)) => {
                    let what = if *run { format!("{l} is still running") } else { format!("reject every change of {l}") };
                    set!(&self.undo_turn; set_visible(true), set_sensitive(!run), set_tooltip_text(Some(&format!("Undo Last Turn: {what}"))));
                }
                None => self.undo_turn.set_visible(false),
            }
            if apply {
                self.update(state, &m);
                self.st.borrow_mut().shown = Some(m);
            }
            match (self.diff_toggle.is_active() && has, mapped) {
                (true, true) => self.schedule_diff(state, &summary.docs),
                (true, false) => self.st.borrow_mut().diff.0 = true,
                (false, _) => self.clear_diff(false),
            }
            if let Some(ui) = self.ui.get() { self.sync_chrome(ui, state); }
        }
    }

    fn update(&self, state: &Rc<WindowState>, model: &Model) {
        body! {
            let (ui, lost) = (self.ensure_ui(state), Cell::new(false));
            let unfocus = |w: &gtk::Widget| {
                if GtkWindowExt::focus(&state.window).is_some_and(|f| &f == w || f.is_ancestor(w)) {
                    GtkWindowExt::set_focus(&state.window, None::<&gtk::Widget>);
                    lost.set(true);
                }
            };
            let (reg, mut old) = {
                let mut st = self.st.borrow_mut();
                (st.shown.as_ref().is_none_or(|s| s.0 != model.0), std::mem::take(&mut st.groups))
            };
            let mut groups = Vec::with_capacity(model.1.len());
            for g in &model.1 {
                let pos = (!reg).then(|| old.iter().position(|x| x.0.0 == g.0)).flatten();
                let mut w = pos.map(|i| old.remove(i)).unwrap_or_else(|| {
                    let list = set!(ListBox::new(); set_selection_mode(gtk::SelectionMode::None), add_css_class("boxed-list"));
                    let wrap = set!(GBox::new(V, 6); append(&list));
                    ui.4.append(&wrap);
                    GroupUi(Group(g.0, String::new(), !g.2, !g.3, Vec::new()), wrap, None, list, Vec::new())
                });
                let prev = &w.0;
                if prev.2 == g.2 && prev.3 == g.3 && w.2.is_some() == model.0 {
                    if prev.1 != g.1 && let Some((_, l)) = &w.2 { l.set_label(&g.1); a11y(&w.3, &g.1); }
                } else {
                    if let Some((h, _)) = w.2.take() { unfocus(h.upcast_ref()); w.1.remove(&h); }
                    if model.0 {
                        let h = group_header(g);
                        w.1.prepend(&h.0);
                        a11y(&w.3, &g.1);
                        w.2 = Some(h);
                    }
                }
                let (keep, mut kept, mut at) = (prev.2 == g.2, HashMap::new(), 0);
                for (r, fw) in prev.4.iter().zip(w.4.drain(..)) {
                    if let Some(d) = keep.then(|| g.4[at..].iter().position(|x| x.0 == r.0)).flatten() {
                        kept.insert(at + d, (r, fw));
                        at += d + 1;
                    } else {
                        unfocus(fw.0.upcast_ref());
                        w.3.remove(&fw.0);
                    }
                }
                w.4 = g.4.iter().enumerate().map(|(i, n)| match kept.remove(&i) {
                    Some((r, fw)) => { sync_row(&fw, g, r, n); fw }
                    None => {
                        let fw = file_row(state, g, n);
                        w.3.insert(&fw.0, i32::try_from(i).unwrap_or(-1));
                        fw
                    }
                }).collect();
                w.0 = g.clone();
                groups.push(w);
            }
            for gone in old { unfocus(gone.1.upcast_ref()); ui.4.remove(&gone.1); }
            let mut prev: Option<&GBox> = None;
            for w in &groups { ui.4.reorder_child_after(&w.1, prev); prev = Some(&w.1); }
            let first = groups.iter().find_map(|g| g.4.first().map(|r| r.0.clone()));
            self.st.borrow_mut().groups = groups;
            if lost.get() && !first.is_some_and(|r| r.grab_focus()) && let Some(ed) = state.active_editor() {
                ed.view().grab_focus();
            }
        }
    }

    fn clear_diff(&self, mark_stale: bool) {
        body! {
            { let d = &mut self.st.borrow_mut().diff; (d.0, d.1) = (mark_stale, d.1 + 1); d.2.clear(); d.3.clear(); }
            if let Some(b) = self.diff_buf.get() { b.set_text(""); }
        }
    }

    fn schedule_diff(&self, state: &Rc<WindowState>, docs: &[DocRef]) {
        body! {
            let fp = diff_fingerprint(docs);
            let g = {
                let d = &mut self.st.borrow_mut().diff;
                if !d.0 && d.2 == fp { return; }
                (d.0, d.1) = (true, d.1 + 1);
                d.1
            };
            let (inputs, map) = collect_diff_inputs(state, docs);
            let weak = self.me.clone();
            glib::spawn_future_local(async move {
                let Ok(text) = gio::spawn_blocking(move || diff_for(&inputs)).await else { return };
                let Some(p) = weak.upgrade() else { return };
                let same = p.st.borrow().diff.1 == g;
                if !same || !p.diff_toggle.is_active() || !p.root.is_mapped() { return; }
                if let Some(s) = p.state.upgrade() {
                    p.set_diff_text(&s, &text, &map);
                    let d = &mut p.st.borrow_mut().diff;
                    (d.2, d.0) = (fp, false);
                }
            });
        }
    }

    fn set_diff_text(&self, state: &Rc<WindowState>, text: &str, map: &HashMap<String, PathBuf>) {
        body! {
            let ui = self.ensure_ui(state);
            let diff = self.ensure_diff_in(ui, state);
            diff.set_text(text);
            let Scanned(targets, runs, lines) = scan_diff(text, map, !text.is_empty());
            self.st.borrow_mut().diff.3 = targets;
            if !text.is_empty() { apply_runs(diff, runs.into_iter().chain(collect_paired_word_runs(&lines))); }
        }
    }
}

fn sync_row(fw: &FileRow, g: &Group, r: &Row, n: &Row) {
    body! {
        if n.1 != r.1 {
            let ((a, b), tip) = (row_tips(n.5, g.3), format!("{} — Show the first change", n.1));
            set!(&fw.0; set_title(&n.1), set_tooltip_text(Some(&tip)));
            a11y(&fw.3, &format!("{a}: {}", n.1));
            a11y(&fw.4, &format!("{b}: {}", n.1));
        }
        if n.2 != r.2 { fw.0.set_subtitle(&n.2); }
        if (n.3, n.4) != (r.3, r.4) {
            set!(&fw.1; set_label(&format!("+{}", n.3)), set_visible(n.3 > 0));
            set!(&fw.2; set_label(&format!("−{}", n.4)), set_visible(n.4 > 0));
        }
    }
}

fn row_tips(group: Option<GroupKind>, named: bool) -> (&'static str, &'static str) {
    match group {
        None => (
            "Accept all changes in this file",
            "Reject all changes in this file",
        ),
        Some(GroupKind::Turn(_)) if !named => (
            "Keep this turn's changes in this file",
            "Reject this turn's changes in this file",
        ),
        _ => (
            "Accept these changes in this file",
            "Reject these changes in this file",
        ),
    }
}

fn build_model(state: &WindowState, summary: &ReviewSummary) -> Model {
    body! {
        let (grouped, turns) = (summary.has_turns(), review_ui::turn_infos(state));
        let groups = summary.groups.iter().map(|g| {
            let t = match (grouped, g.running) {
                (false, _) => String::new(),
                (true, true) => format!("{} · running", g.title()),
                (true, false) => g.title(),
            };
            let named = grouped && matches!(g.kind, GroupKind::Turn(id) if turns.get(&id).is_some_and(|i| i.name.is_some()));
            let rows = g.files.iter().map(|f| {
                let (n, p) = (f.hunks.len(), f.doc.path());
                let sub = if n == 1 { "1 change".into() } else { format!("{n} changes") };
                Row(p.to_path_buf(), review_ui::relative_name(state, p), sub, f.added, f.removed, grouped.then_some(g.kind))
            }).collect();
            Group(g.kind, t, grouped && g.running, named, rows)
        }).collect();
        let latest = summary.latest_turn.map(|t| {
            let run = summary.groups.iter().any(|g| g.kind == GroupKind::Turn(t) && g.running);
            (t, review_ui::turn_label(state, t), run)
        });
        Model(grouped, groups, latest)
    }
}

fn group_header(g: &Group) -> (GBox, Label) {
    body! {
        let title = set!(lbl(Some(&g.1), &["heading"]); set_xalign(0.0), set_wrap(true));
        let root = set!(bx(V, 6, [0, 0, 4, 4]); append(&title));
        match g.0 {
            GroupKind::Turn(turn) => {
                let what = |v: &str| match (g.2, g.3) {
                    (true, _) => "The turn is still running".to_owned(),
                    (false, true) => format!("{v} every change of this group, in every file"),
                    (false, false) => format!("{v} every change this turn alone made, in every file"),
                };
                let (keep, rej) = if g.3 { ("Keep", "Reject") } else { ("Keep Turn", "Reject Turn") };
                let btns = set!(bx(H, 6, [0; 4]); set_homogeneous(true));
                for (l, a, v, c) in [(keep, "win.review-keep-turn", "Accept", None), (rej, "win.review-reject-turn", "Reject", Some("destructive-action"))] {
                    btns.append(&set!(act_btn(l, a, Some(&what(v)), c); set_sensitive(!g.2), set_action_target_value(Some(&turn.to_variant()))));
                }
                root.append(&btns);
            }
            GroupKind::Mixed => {
                let msg = "Several turns edited these lines: decide them one by one or per file.";
                root.append(&set!(lbl(Some(msg), &["dim-label", "caption"]); set_xalign(0.0), set_wrap(true)));
            }
            GroupKind::Other => {}
        }
        (root, title)
    }
}

fn file_row(state: &Rc<WindowState>, g: &Group, r: &Row) -> FileRow {
    body! {
        let tip = format!("{} — Show the first change", r.1);
        let w = set!(adw::ActionRow::new(); set_title(&r.1), set_subtitle(&r.2), set_use_markup(false), set_activatable(true), set_tooltip_text(Some(&tip)));
        let added = set!(lbl(Some(&format!("+{}", r.3)), &["success", "numeric", "caption"]); set_valign(Center), set_visible(r.3 > 0));
        let removed = set!(lbl(Some(&format!("−{}", r.4)), &["error", "numeric", "caption"]); set_valign(Center), set_visible(r.4 > 0));
        let ds = set!(bx(H, 4, [0, 0, 0, 2]); set_valign(Center), append(&added), append(&removed));
        let (running, (atip, rtip)) = (matches!(r.5, Some(GroupKind::Turn(_))) && g.2, row_tips(r.5, g.3));
        let mk_btn = |icon, tip: &str, dec| {
            let b = set!(icon_button(icon, tip, &["flat"]); set_valign(Center), set_sensitive(!running));
            a11y(&b, &format!("{tip}: {}", r.1));
            let (st, path, kind) = (Rc::downgrade(state), r.0.clone(), r.5);
            b.connect_clicked(move |_| {
                let Some(s) = st.upgrade() else { return };
                let Some(doc) = s.workspace.get(&path) else { return };
                match kind {
                    Some(GroupKind::Turn(t)) if review_ui::is_turn_running(&s, t) => {
                        s.toast(&format!("{} is still running; stop it first", review_ui::turn_label(&s, t)));
                    }
                    Some(k) => review_ui::decide_hunks(&s, &doc, &review_ui::group_hunks(&doc, k), dec),
                    None => review_ui::decide_document(&s, &doc, dec),
                }
            });
            b
        };
        let (accept, reject) = (mk_btn("object-select-symbolic", atip, Decision::Accept), mk_btn("edit-undo-symbolic", rtip, Decision::Reject));
        set!(&w; add_suffix(&ds), add_suffix(&accept), add_suffix(&reject));
        let (st, path, kind) = (Rc::downgrade(state), r.0.clone(), r.5);
        w.connect_activated(move |_| {
            let Some(s) = st.upgrade() else { return };
            let Some(doc) = s.workspace.get(&path) else { return };
            let ids = kind.map(|k| review_ui::group_hunks(&doc, k));
            let first = doc.review.borrow().as_ref().and_then(|rv| {
                ids.as_ref().and_then(|v| v.iter().find_map(|id| rv.hunk(*id))).or_else(|| rv.hunks().first()).map(|h| h.cur_lines.start)
            });
            if let Some(line) = first { s.sidebar.dismiss_overlay(); review_ui::show_line(&s, &doc, line); }
        });
        FileRow(w, added, removed, accept, reject)
    }
}

one_liners! {
    fn diff_fingerprint(docs: &[DocRef]) -> DiffFp { docs.iter().filter_map(|d| Some((d.path().to_path_buf(), d.version(), d.review.borrow().as_ref()?.baseline().len()))).collect() }
    pub fn install(state: &Rc<WindowState>) { let p = ChangesPanel::new(state); state.sidebar.changes.set_child(Some(p.widget())); if let Some(r) = state.review.get() { r.set_changes_panel(p); } }
}

fn collect_diff_inputs(state: &WindowState, docs: &[DocRef]) -> DiffInputs {
    body! {
        let (mut inputs, mut map) = (Vec::with_capacity(docs.len()), HashMap::with_capacity(docs.len()));
        for doc in docs {
            if let Some(r) = doc.review.borrow().as_ref() {
                let name = review_ui::relative_name(state, doc.path());
                map.insert(name.clone(), doc.path().to_path_buf());
                inputs.push((name, r.baseline().to_owned(), doc.text()));
            }
        }
        (inputs, map)
    }
}

fn scan_diff<'a>(text: &'a str, map: &HashMap<String, PathBuf>, tag: bool) -> Scanned<'a> {
    body! {
        let (mut out, mut runs, mut lines) = (Vec::new(), Vec::new(), Vec::new());
        let (mut path, mut cur, mut off) = (None::<PathBuf>, 0u32, 0i32);
        for raw in text.split_inclusive('\n') {
            let l = raw.trim_end_matches(['\r', '\n']);
            let (ha, hb) = (l.starts_with("--- "), l.starts_with("+++ "));
            let (rem, add) = (l.starts_with('-') && !ha, l.starts_with('+') && !hb);
            if tag {
                lines.push((off, raw, rem, add));
                let next = off.saturating_add(i32::try_from(raw.chars().count()).unwrap_or(0));
                let t = match (ha || hb, l.starts_with("@@"), add, rem) {
                    (true, _, _, _) => Some("file_header"),
                    (_, true, _, _) => Some("hunk"),
                    (_, _, true, _) => Some("added"),
                    (_, _, _, true) => Some("removed"),
                    _ => None,
                };
                if let Some(t) = t { push_tag_run(&mut runs, t, off, next); }
                off = next;
            }
            if let Some(r) = l.strip_prefix("--- ") {
                (path, cur) = (map.get(r.strip_prefix("a/").unwrap_or(r)).cloned(), 0);
            } else if let Some(r) = l.strip_prefix("+++ ") {
                (path, cur) = (map.get(r.strip_prefix("b/").unwrap_or(r)).cloned().or(path), 0);
            } else if l.starts_with("@@") {
                let n = l.split('+').nth(1).and_then(|a| a.split(|c: char| !c.is_ascii_digit()).next());
                if let Some(n) = n.and_then(|s| s.parse::<u32>().ok()) { cur = n.saturating_sub(1); }
            } else if !matches!(l.as_bytes().first(), Some(b'+' | b' ' | b'-')) {
                out.push(None);
                continue;
            }
            out.push(path.clone().map(|p| (p, cur)));
            if add || l.starts_with(' ') { cur = cur.saturating_add(1); }
        }
        Scanned(out, runs, lines)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_diff_targets_tracks_files_hunks_and_lines() {
        body! {
            let diff = "--- a/sec/proof.tex\n+++ b/sec/proof.tex\n@@ -10,3 +12,4 @@\n context\n-old\n+new1\n+new2\n";
            let path = PathBuf::from("/proj/sec/proof.tex");
            let map = HashMap::from([("sec/proof.tex".to_owned(), path.clone())]);
            let exp: Vec<_> = [0, 0, 11, 11, 12, 12, 13].into_iter().map(|l| Some((path.clone(), l))).collect();
            assert_eq!(scan_diff(diff, &map, false).0, exp);
        }
    }
}
