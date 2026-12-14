//! Project folder navigation: Open Folder, Recent Projects, and Switch Project to Active File.

use crate::app::{self, ShortcutGroup};
use crate::fsutil::{display_name, read_regular_prefix, tilde_path, write_atomic_private};
use crate::palette::{Picker, PickerRow, PickerSpec, char_positions, matcher};
use crate::ui::{add_action, icon_button};
use crate::weak_cb;
use crate::window::WindowState;
use crate::workspace::{self, normalize};
use adw::prelude::*;
use lemma_config::Paths;
use lemma_core::ProjectRoot;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

pub const MAX_RECENT_PROJECTS: usize = 15;
const MAX_WELCOME_RECENT: usize = 5;

thread_local! { static REFRESH_GEN: RefCell<HashMap<usize, u64>> = RefCell::new(HashMap::new()); }

macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let w = $w; $(w.$m($($a),*);)* w }};
}
macro_rules! run_all { ($($s:tt)*) => { $($s)* }; }
macro_rules! one_liners {
    ($($it:tt)*) => { $($it)* };
}

one_liners! {
    fn key(s: &Rc<WindowState>) -> usize { Rc::as_ptr(s) as usize }
    pub(crate) fn refresh_recent_ui(state: &Rc<WindowState>) { sync_recent(state, false); }
    fn load_existing_recent(file: &Path) -> Vec<PathBuf> { read_recent_file(file).into_iter().filter(|p| p.is_dir()).collect() }
    fn read_recent_file(file: &Path) -> Vec<PathBuf> { std::fs::read(file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default() }
    pub(crate) fn update_recent_file(file: &Path, root: &Path) -> std::io::Result<()> { edit_recent_file(file, root, true) }
}

/// Installs project actions, default shortcuts, menu entries, and deferred recent-UI loading.
pub fn install(state: &Rc<WindowState>) {
    run_all! {
        for &(name, label, run) in &[("open-folder", "Open Folder…", open_folder_dialog as fn(&Rc<WindowState>)), ("recent-projects", "Recent Projects…", show_recent), ("switch-project-to-file", "Switch Project to Active File", switch_to_active_file)] {
            add_action(&state.window, name, weak_cb!(state, |s| run(&s)));
            app::describe_action(&format!("win.{name}"), label, ShortcutGroup::General, None);
        };
        let open_recent = gio::SimpleAction::new("open-recent-project", Some(glib::VariantTy::STRING));
        open_recent.connect_activate(weak_cb!(state, |s, _a, p| if let Some(path) = p.and_then(|v| v.get::<String>()) { glib::spawn_future_local(async move { open_folder(&s, Path::new(&path)).await }); }));
        state.window.add_action(&open_recent);
        app::set_default_accels(state, &[("win.open-folder", &["<Control><Shift>o"])]);
        state.header.menu_files.insert(1, Some("Open _Folder…"), Some("win.open-folder"));
        state.header.menu_files.insert(2, Some("Recent _Projects…"), Some("win.recent-projects"));
        state.connect_root_changed(|s| sync_recent(s, true));
        state.tab_view.connect_page_attached(weak_cb!(state, |s, v, _p, _i| if v.n_pages() == 1 { sync_recent(&s, true); }));
        let k = key(state);
        state.window.connect_destroy(move |_| { REFRESH_GEN.with_borrow_mut(|m| m.remove(&k)); });
        // Defer initial recent-projects I/O past window.present(); skip if a tab already triggered it.
        glib::idle_add_local_once(weak_cb!(state, |s| if !REFRESH_GEN.with_borrow(|m| m.contains_key(&key(&s))) { refresh_recent_ui(&s); }));
    }
}

pub fn open_folder_dialog(state: &Rc<WindowState>) {
    run_all! {
        if state.scripted { return; };
        let state = state.clone();
        glib::spawn_future_local(async move {
            let d = set! { gtk::FileDialog::new(); set_title("Open Project Folder"), set_modal(true), set_initial_folder(Some(&gio::File::for_path(state.workspace.root().path()))) };
            if let Ok(folder) = d.select_folder_future(Some(&state.window)).await {
                match folder.path() { Some(p) => open_folder(&state, &p).await, None => state.toast("Only local folders can be opened") }
            }
        });
    }
}

pub async fn open_folder(state: &Rc<WindowState>, folder: &Path) {
    run_all! {
        let (dir, check) = (normalize(folder), normalize(folder));
        if !gio::spawn_blocking(move || check.is_dir()).await.unwrap_or(false) { state.toast(&format!("{} is not a folder", dir.display())); return; };
        if dir == state.workspace.root().path() {
            if state.workspace.is_empty() { open_empty_project(state, &dir).await; } else { state.toast("This folder is already the current project"); }
        } else if state.workspace.is_empty() {
            match ProjectRoot::new(&dir) {
                Ok(root) => { state.pin_root(); state.switch_project_root(root); open_empty_project(state, &dir).await; sync_recent(state, true); }
                Err(e) => state.toast(&format!("Cannot open {}: {e}", dir.display())),
            }
        } else {
            match crate::templates::launch(&dir) {
                Ok(()) => state.toast(&format!("Opening “{}” in a new window", display_name(&dir))),
                Err(e) => state.toast(&e),
            }
        };
    }
}

async fn open_empty_project(state: &Rc<WindowState>, dir: &Path) {
    run_all! {
        if state.config.session.restore { let _ = crate::session::restore(state).await; };
        if state.editors().is_empty() {
            let scan = dir.to_path_buf();
            if let Some(main) = gio::spawn_blocking(move || find_entry_tex(&scan)).await.ok().flatten() { let _ = state.open_file(&main).await; }
        };
        if state.editors().is_empty() && !state.scripted { crate::quick_open::show(state); };
    }
}

pub fn switch_to_active_file(state: &Rc<WindowState>) {
    run_all! {
        let Some(ed) = state.active_editor() else { state.toast("Open a document first"); return; };
        let (state, doc_path) = (state.clone(), ed.document().path().to_path_buf());
        glib::spawn_future_local(async move {
            let Some(dir) = workspace::detect_project_root_async(doc_path.clone()).await.or_else(|| doc_path.parent().map(Path::to_path_buf)) else { state.toast("Cannot use this file's folder as a project root"); return; };
            if dir == state.workspace.root().path() { state.toast("This file is already in the current project"); return; }
            match ProjectRoot::new(&dir) {
                Ok(root) => { state.unpin_root(); state.switch_project_root(root); state.toast(&format!("Switched project folder to {}", tilde_path(&dir))); }
                Err(e) => state.toast(&format!("Cannot switch project root: {e}")),
            }
        });
    }
}

pub fn show_recent(state: &Rc<WindowState>) {
    run_all! {
        let (file, weak) = (state.paths.as_ref().map(Paths::recent_projects_file), Rc::downgrade(state));
        glib::spawn_future_local(async move {
            let projects = match file { Some(f) => gio::spawn_blocking(move || load_existing_recent(&f)).await.unwrap_or_default(), None => Vec::new() };
            let Some(state) = weak.upgrade() else { return };
            let current = state.workspace.root().path().to_path_buf();
            let items: Rc<Vec<_>> = Rc::new(projects.into_iter().map(|p| (display_name(&p), tilde_path(&p), p)).collect());
            Picker::open(&state, PickerSpec {
                kind: "recent-projects", placeholder: "Recent projects…", empty_title: "No Recent Projects", accessible_label: "Recent projects",
                filter: Box::new(move |q| filter_recent(&items, &current, q)),
                choose: Box::new(|s, r| { let (s, p) = (s.clone(), PathBuf::from(&r.key)); glib::spawn_future_local(async move { open_folder(&s, &p).await }); }),
            });
        });
    }
}

fn filter_recent(
    items: &[(String, String, PathBuf)],
    current: &Path,
    query: &str,
) -> Vec<PickerRow> {
    run_all! {
        let row = |(t, s, p): &(String, String, PathBuf), tp, sp| PickerRow {
            key: p.to_string_lossy().into_owned(), title: t.clone(), title_positions: tp, subtitle: s.clone(), subtitle_positions: sp,
            accel: String::new(), badge: (p == current).then(|| "Current".into()), checked: p == current, enabled: true,
        };
        let q = query.trim();
        if q.is_empty() { return items.iter().map(|it| row(it, Vec::new(), Vec::new())).collect(); };
        let Some(mut m) = matcher(q) else { return Vec::new(); };
        let (titles, subs): (Vec<&str>, Vec<&str>) = (items.iter().map(|(t, _, _)| t.as_str()).collect(), items.iter().map(|(_, s, _)| s.as_str()).collect());
        type MatchHit = (u16, Vec<usize>, Vec<usize>);
        let mut best: Vec<Option<MatchHit>> = vec![None; items.len()];
        for h in m.match_list_indices(&titles) { let i = h.index as usize; best[i] = Some((h.score.saturating_add(6), char_positions(titles[i], &h.indices), Vec::new())); };
        for h in m.match_list_indices(&subs) {
            let (i, sp) = (h.index as usize, char_positions(subs[h.index as usize], &h.indices));
            match &mut best[i] { Some((sc, _, s)) => { *sc = (*sc).max(h.score); *s = sp; } slot => *slot = Some((h.score, Vec::new(), sp)) }
        };
        let mut out: Vec<_> = best.into_iter().enumerate().filter_map(|(i, h)| h.map(|(sc, tp, sp)| (sc, i, row(&items[i], tp, sp)))).collect();
        out.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        out.into_iter().map(|(_, _, r)| r).collect()
    }
}

fn sync_recent(state: &Rc<WindowState>, record: bool) {
    run_all! {
        let gen_id = REFRESH_GEN.with_borrow_mut(|m| { let e = m.entry(key(state)).or_insert(0); *e = e.wrapping_add(1); *e });
        let Some(file) = state.paths.as_ref().map(Paths::recent_projects_file) else { if !record { apply_recent_ui(state, Vec::new()); } return; };
        let root = state.workspace.root().path().to_path_buf();
        let do_record = record && !state.scripted && !root.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("lemma-") && n.ends_with("-no-project"));
        let weak = Rc::downgrade(state);
        glib::spawn_future_local(async move {
            let all = gio::spawn_blocking(move || { if do_record { let _ = update_recent_file(&file, &root); } load_existing_recent(&file) }).await.unwrap_or_default();
            if let Some(s) = weak.upgrade() && REFRESH_GEN.with_borrow(|m| m.get(&key(&s)).copied() == Some(gen_id)) { apply_recent_ui(&s, all); }
        });
    }
}

fn apply_recent_ui(state: &Rc<WindowState>, all: Vec<PathBuf>) {
    run_all! {
        let (has_more, current) = (all.len() > MAX_WELCOME_RECENT, state.workspace.root().path().to_path_buf());
        let recent: Vec<_> = all.into_iter().take(MAX_WELCOME_RECENT).collect();
        state.welcome_recent.list.remove_all();
        for path in &recent {
            let row = set! { adw::ActionRow::new(); set_title(&display_name(path)), set_subtitle(&tilde_path(path)), set_use_markup(false), set_title_lines(1), set_subtitle_lines(1), set_activatable(true), add_prefix(&gtk::Image::from_icon_name("folder-symbolic")) };
            if path == &current { row.add_suffix(&set! { gtk::Label::new(Some("Current")); add_css_class("caption"), add_css_class("dim-label"), set_valign(gtk::Align::Center) }); }
            let (rm, p_rm) = (set! { icon_button("window-close-symbolic", "Remove from Recent Projects", &["flat", "circular"]); set_valign(gtk::Align::Center) }, path.clone());
            rm.connect_clicked(weak_cb!(state, |s, _b| {
                let Some(file) = s.paths.as_ref().map(Paths::recent_projects_file) else { return; };
                let (target, weak) = (p_rm.clone(), Rc::downgrade(&s));
                glib::spawn_future_local(async move { let _ = gio::spawn_blocking(move || edit_recent_file(&file, &target, false)).await; if let Some(s) = weak.upgrade() { refresh_recent_ui(&s); } });
            }));
            set! { &row; add_suffix(&rm), add_suffix(&set! { gtk::Image::from_icon_name("go-next-symbolic"); add_css_class("dim-label") }) };
            let target = path.clone();
            row.connect_activated(weak_cb!(state, |s, _r| { let target = target.clone(); glib::spawn_future_local(async move { open_folder(&s, &target).await }); }));
            state.welcome_recent.list.append(&row);
        };
        let suffix = has_more.then(|| set! { gtk::Button::with_label("All Recent…"); set_action_name(Some("win.recent-projects")), add_css_class("flat"), set_valign(gtk::Align::Center) });
        set! { &state.welcome_recent.group; set_header_suffix(suffix.as_ref()), set_visible(!recent.is_empty()) };
        let fresh = gio::Menu::new();
        if !recent.is_empty() {
            let sec = gio::Menu::new();
            for path in &recent {
                let item = gio::MenuItem::new(Some(&display_name(path).replace('_', "__")), None);
                item.set_action_and_target_value(Some("win.open-recent-project"), Some(&path.to_string_lossy().as_ref().to_variant()));
                sec.append_item(&item);
            }
            if has_more { sec.append(Some("All Recent _Projects…"), Some("win.recent-projects")); }
            fresh.append_section(Some("Recent Projects"), &sec);
        };
        let actions = gio::Menu::new();
        for (l, a) in [("_New File…", "win.new-file"), ("Open _Folder…", "win.open-folder"), ("New from _Template…", "win.new-from-template")] { actions.append(Some(l), Some(a)); };
        fresh.append_section(None, &actions);
        state.header.open_button.set_menu_model(Some(&fresh));
        if !recent.is_empty() && state.editor_page().as_deref() == Some("empty") {
            let focus = gtk::prelude::GtkWindowExt::focus(&state.window);
            if focus.is_none() || focus.as_ref() == Some(state.welcome_recent.open_button.upcast_ref()) { state.focus_welcome(); }
        };
    }
}

fn edit_recent_file(file: &Path, root: &Path, insert: bool) -> std::io::Result<()> {
    run_all! {
        let mut list = read_recent_file(file);
        let before = list.len();
        list.retain(|p| p != root);
        if insert { list.insert(0, root.to_path_buf()); list.truncate(MAX_RECENT_PROJECTS); } else if list.len() == before { return Ok(()); };
        write_atomic_private(file, &serde_json::to_vec_pretty(&list).map_err(std::io::Error::other)?)
    }
}

fn find_entry_tex(dir: &Path) -> Option<PathBuf> {
    run_all! {
        let main = dir.join("main.tex");
        if main.is_file() { return Some(main); };
        let mut tex: Vec<PathBuf> = std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "tex") && p.is_file()).collect();
        tex.sort();
        tex.into_iter().find(|p| read_regular_prefix(p, 8192).is_some_and(|t| t.contains("\\documentclass")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_projects_deduplicates_and_caps() {
        run_all! {
            let dir = crate::fsutil::private_temp_dir("lemma-recent-").unwrap();
            let file = dir.join("recent_projects.json");
            for i in 0..(MAX_RECENT_PROJECTS + 5) { update_recent_file(&file, &PathBuf::from(format!("/proj/{i}"))).unwrap(); };
            let list = read_recent_file(&file);
            assert_eq!((list.len(), &list[0]), (MAX_RECENT_PROJECTS, &PathBuf::from(format!("/proj/{}", MAX_RECENT_PROJECTS + 4))));
            update_recent_file(&file, Path::new("/proj/10")).unwrap();
            let list = read_recent_file(&file);
            assert_eq!((list.len(), &list[0], list.iter().filter(|p| *p == Path::new("/proj/10")).count()), (MAX_RECENT_PROJECTS, &PathBuf::from("/proj/10"), 1));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
