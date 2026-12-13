//! Project folder navigation: Open Folder, Recent Projects, and Switch Project to Active File.
//!
//! - **Open Folder…** (`win.open-folder`, Ctrl+Shift+O): chooses a project directory. In an empty
//!   window (no open tabs or pending reviews) it switches this window's project root to that
//!   folder and restores its session (or opens its `main.tex` if present); otherwise it opens the
//!   folder in a new Lemma window.
//! - **Recent Projects…** (`win.recent-projects`): opens a fuzzy picker over the last
//!   [`MAX_RECENT_PROJECTS`] project folders stored in `Paths::recent_projects_file()`.
//! - **Switch Project to Active File** (`win.switch-project-to-file`): moves this window's project
//!   root to the active document's project directory when it lies outside the current root, so the
//!   agent, local history, search and outline all work on the file the user is editing.

use crate::app::{self, ShortcutGroup};
use crate::fsutil::{display_name, read_regular_prefix, write_atomic_private};
use crate::palette::{Picker, PickerRow, PickerSpec, char_positions, matcher};
use crate::session;
use crate::window::WindowState;
use crate::workspace::{self, normalize};
use adw::prelude::*;
use lemma_config::Paths;
use lemma_core::ProjectRoot;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

thread_local! {
    static REFRESH_GEN: RefCell<HashMap<usize, u64>> = RefCell::new(HashMap::new());
}

fn next_refresh_gen(state: &Rc<WindowState>) -> u64 {
    let key = Rc::as_ptr(state) as usize;
    REFRESH_GEN.with_borrow_mut(|map| {
        let entry = map.entry(key).or_insert(0);
        *entry = entry.wrapping_add(1);
        *entry
    })
}

fn is_current_refresh(state: &Rc<WindowState>, generation: u64) -> bool {
    let key = Rc::as_ptr(state) as usize;
    REFRESH_GEN.with_borrow(|map| map.get(&key).copied() == Some(generation))
}

/// Maximum number of recent project folders kept in `recent_projects.json`.
pub const MAX_RECENT_PROJECTS: usize = 15;
/// Maximum number of recent projects displayed on the welcome screen and Open dropdown.
const MAX_WELCOME_RECENT: usize = 5;

/// Installs the project actions, default shortcuts, menu entries and root-change tracking.
pub fn install(state: &Rc<WindowState>) {
    let add = |name: &str, label: &str, run: fn(&Rc<WindowState>)| {
        let action = gio::SimpleAction::new(name, None);
        let weak = Rc::downgrade(state);
        action.connect_activate(move |_, _| {
            if let Some(state) = weak.upgrade() {
                run(&state);
            }
        });
        state.window.add_action(&action);
        app::describe_action(&format!("win.{name}"), label, ShortcutGroup::General, None);
    };
    add("open-folder", "Open Folder…", open_folder_dialog);
    add("recent-projects", "Recent Projects…", show_recent);
    add(
        "switch-project-to-file",
        "Switch Project to Active File",
        switch_to_active_file,
    );
    let open_recent = gio::SimpleAction::new("open-recent-project", Some(glib::VariantTy::STRING));
    let weak = Rc::downgrade(state);
    open_recent.connect_activate(move |_, param| {
        let Some(path) = param.and_then(|v| v.get::<String>()) else {
            return;
        };
        if let Some(state) = weak.upgrade() {
            let path = PathBuf::from(path);
            glib::spawn_future_local(async move {
                open_folder(&state, &path).await;
            });
        }
    });
    state.window.add_action(&open_recent);
    app::set_default_accels(state, &[("win.open-folder", &["<Control><Shift>o"])]);

    state
        .header
        .menu_files
        .insert(1, Some("Open _Folder…"), Some("win.open-folder"));
    state
        .header
        .menu_files
        .insert(2, Some("Recent _Projects…"), Some("win.recent-projects"));

    // Record the initial root (once a tab opens or on root change) so empty no-project windows do
    // not pollute the recent list.
    state.connect_root_changed(|state| {
        record_recent_and_refresh(state);
    });
    let weak = Rc::downgrade(state);
    state.tab_view.connect_page_attached(move |_, _, _| {
        if let Some(state) = weak.upgrade() {
            record_recent_and_refresh(&state);
        }
    });
    let key = Rc::as_ptr(state) as usize;
    state.window.connect_destroy(move |_| {
        REFRESH_GEN.with_borrow_mut(|map| {
            map.remove(&key);
        });
    });
    refresh_recent_ui(state);
}

/// Opens a folder chooser dialog and switches to (or opens a new window on) the chosen folder.
pub fn open_folder_dialog(state: &Rc<WindowState>) {
    if state.scripted {
        return;
    }
    let state = state.clone();
    glib::spawn_future_local(async move {
        let dialog = gtk::FileDialog::builder()
            .title("Open Project Folder")
            .modal(true)
            .initial_folder(&gio::File::for_path(state.workspace.root().path()))
            .build();
        let Ok(folder) = dialog.select_folder_future(Some(&state.window)).await else {
            return;
        };
        let Some(path) = folder.path() else {
            state.toast("Only local folders can be opened");
            return;
        };
        open_folder(&state, &path).await;
    });
}

/// Opens `folder` as a project: switches this window when it has no documents, otherwise launches
/// a new Lemma window rooted at `folder`.
pub async fn open_folder(state: &Rc<WindowState>, folder: &Path) {
    let dir = normalize(folder);
    let dir_check = dir.clone();
    let is_dir = gio::spawn_blocking(move || dir_check.is_dir())
        .await
        .unwrap_or(false);
    if !is_dir {
        state.toast(&format!("{} is not a folder", dir.display()));
        return;
    }
    if dir == state.workspace.root().path() {
        if state.workspace.is_empty() {
            open_empty_project(state, &dir).await;
            return;
        }
        state.toast("This folder is already the current project");
        return;
    }
    if state.workspace.is_empty() {
        match ProjectRoot::new(&dir) {
            Ok(root) => {
                state.pin_root();
                state.switch_project_root(root);
                open_empty_project(state, &dir).await;
                record_recent_and_refresh(state);
            }
            Err(e) => state.toast(&format!("Cannot open {}: {e}", dir.display())),
        }
        return;
    }
    match crate::templates::launch(&dir) {
        Ok(()) => {
            let name = display_name(&dir);
            state.toast(&format!("Opening “{name}” in a new window"));
        }
        Err(e) => state.toast(&e),
    }
}

/// Restores `dir`'s session if enabled, else opens its entry `.tex` file, else shows Go to File
/// so clicking a project in an empty window never ends in a dead end.
async fn open_empty_project(state: &Rc<WindowState>, dir: &Path) {
    if state.config.session.restore {
        let _ = session::restore(state).await;
    }
    if state.editors().is_empty() {
        let dir_for_scan = dir.to_path_buf();
        if let Some(main) = gio::spawn_blocking(move || find_entry_tex(&dir_for_scan))
            .await
            .ok()
            .flatten()
        {
            let _ = state.open_file(&main).await;
        }
    }
    if state.editors().is_empty() && !state.scripted {
        crate::quick_open::show(state);
    }
}

/// Moves the window's project root to the active document's project folder so the agent, local
/// history, search and outline all cover it.
pub fn switch_to_active_file(state: &Rc<WindowState>) {
    let Some(editor) = state.active_editor() else {
        state.toast("Open a document first");
        return;
    };
    let doc_path = editor.document().path().to_path_buf();
    let state = state.clone();
    glib::spawn_future_local(async move {
        let target = workspace::detect_project_root_async(doc_path.clone())
            .await
            .or_else(|| doc_path.parent().map(Path::to_path_buf));
        let Some(dir) = target else {
            state.toast("Cannot use this file's folder as a project root");
            return;
        };
        if dir == state.workspace.root().path() {
            state.toast("This file is already in the current project");
            return;
        }
        match ProjectRoot::new(&dir) {
            Ok(root) => {
                state.unpin_root();
                state.switch_project_root(root);
                state.toast(&format!(
                    "Switched project folder to {}",
                    crate::fsutil::tilde_path(&dir)
                ));
            }
            Err(e) => state.toast(&format!("Cannot switch project root: {e}")),
        }
    });
}

/// Shows a fuzzy picker of recently opened project folders (loaded asynchronously).
pub fn show_recent(state: &Rc<WindowState>) {
    let file = state.paths.as_ref().map(Paths::recent_projects_file);
    let weak = Rc::downgrade(state);
    glib::spawn_future_local(async move {
        let projects = match file {
            Some(file) => gio::spawn_blocking(move || load_existing_recent(&file))
                .await
                .unwrap_or_default(),
            None => Vec::new(),
        };
        let Some(state) = weak.upgrade() else {
            return;
        };
        let current = state.workspace.root().path().to_path_buf();
        let items: Rc<Vec<(PathBuf, String, String)>> = Rc::new(
            projects
                .into_iter()
                .map(|p| {
                    let title = display_name(&p);
                    let subtitle = crate::fsutil::tilde_path(&p);
                    (p, title, subtitle)
                })
                .collect(),
        );
        let items_filter = items.clone();
        let current_filter = current.clone();
        Picker::open(
            &state,
            PickerSpec {
                kind: "recent-projects",
                placeholder: "Recent projects…",
                empty_title: "No Recent Projects",
                accessible_label: "Recent projects",
                filter: Box::new(move |query| filter_recent(&items_filter, &current_filter, query)),
                choose: Box::new(move |state, row| {
                    let path = PathBuf::from(&row.key);
                    let state = state.clone();
                    glib::spawn_future_local(async move {
                        open_folder(&state, &path).await;
                    });
                }),
            },
        );
    });
}

fn filter_recent(
    items: &[(PathBuf, String, String)],
    current: &Path,
    query: &str,
) -> Vec<PickerRow> {
    let query = query.trim();
    if query.is_empty() {
        return items
            .iter()
            .map(|(path, title, subtitle)| PickerRow {
                key: path.to_string_lossy().into_owned(),
                title: title.clone(),
                title_positions: Vec::new(),
                subtitle: subtitle.clone(),
                subtitle_positions: Vec::new(),
                accel: String::new(),
                badge: (path == current).then(|| "Current".to_owned()),
                checked: path == current,
                enabled: true,
            })
            .collect();
    }
    let Some(mut m) = matcher(query) else {
        return Vec::new();
    };
    let titles: Vec<&str> = items.iter().map(|(_, t, _)| t.as_str()).collect();
    let subtitles: Vec<&str> = items.iter().map(|(_, _, s)| s.as_str()).collect();
    struct MatchHit {
        score: u16,
        title_positions: Vec<usize>,
        subtitle_positions: Vec<usize>,
    }
    let mut best: Vec<Option<MatchHit>> = (0..items.len()).map(|_| None).collect();
    for hit in m.match_list_indices(&titles) {
        let idx = hit.index as usize;
        best[idx] = Some(MatchHit {
            score: hit.score.saturating_add(6),
            title_positions: char_positions(titles[idx], &hit.indices),
            subtitle_positions: Vec::new(),
        });
    }
    for hit in m.match_list_indices(&subtitles) {
        let idx = hit.index as usize;
        let pos = char_positions(subtitles[idx], &hit.indices);
        match &mut best[idx] {
            Some(entry) => {
                entry.score = entry.score.max(hit.score);
                entry.subtitle_positions = pos;
            }
            None => {
                best[idx] = Some(MatchHit {
                    score: hit.score,
                    title_positions: Vec::new(),
                    subtitle_positions: pos,
                });
            }
        }
    }
    let mut scored: Vec<(u16, usize, PickerRow)> = best
        .into_iter()
        .enumerate()
        .filter_map(|(idx, hit)| {
            let hit = hit?;
            let (path, title, subtitle) = &items[idx];
            Some((
                hit.score,
                idx,
                PickerRow {
                    key: path.to_string_lossy().into_owned(),
                    title: title.clone(),
                    title_positions: hit.title_positions,
                    subtitle: subtitle.clone(),
                    subtitle_positions: hit.subtitle_positions,
                    accel: String::new(),
                    badge: (path == current).then(|| "Current".to_owned()),
                    checked: path == current,
                    enabled: true,
                },
            ))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, _, row)| row).collect()
}

/// Refreshes the welcome screen's Recent Projects list and the header bar's Open split-button
/// dropdown menu from `recent_projects.json` asynchronously (offloading all filesystem checks).
pub(crate) fn refresh_recent_ui(state: &Rc<WindowState>) {
    let generation = next_refresh_gen(state);
    let Some(file) = state.paths.as_ref().map(Paths::recent_projects_file) else {
        apply_recent_ui(state, Vec::new());
        return;
    };
    let weak = Rc::downgrade(state);
    glib::spawn_future_local(async move {
        let all_recent = gio::spawn_blocking(move || load_existing_recent(&file))
            .await
            .unwrap_or_default();
        if let Some(state) = weak.upgrade()
            && is_current_refresh(&state, generation)
        {
            apply_recent_ui(&state, all_recent);
        }
    });
}

fn apply_recent_ui(state: &Rc<WindowState>, all_recent: Vec<PathBuf>) {
    let has_more_recent = all_recent.len() > MAX_WELCOME_RECENT;
    let recent: Vec<PathBuf> = all_recent.into_iter().take(MAX_WELCOME_RECENT).collect();
    let current_root = state.workspace.root().path().to_path_buf();

    let list = &state.welcome_recent.list;
    list.remove_all();
    for path in &recent {
        let name = display_name(path);
        let subtitle = crate::fsutil::tilde_path(path);
        let row = adw::ActionRow::builder()
            .title(&name)
            .subtitle(&subtitle)
            .use_markup(false)
            .title_lines(1)
            .subtitle_lines(1)
            .activatable(true)
            .build();
        row.add_prefix(&gtk::Image::from_icon_name("folder-symbolic"));
        if path == &current_root {
            let badge = gtk::Label::builder()
                .label("Current")
                .css_classes(["caption", "dim-label"])
                .valign(gtk::Align::Center)
                .build();
            row.add_suffix(&badge);
        }
        let remove = gtk::Button::builder()
            .icon_name("window-close-symbolic")
            .tooltip_text("Remove from Recent Projects")
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .build();
        remove.update_property(&[gtk::accessible::Property::Label(
            "Remove from Recent Projects",
        )]);
        let weak_remove = Rc::downgrade(state);
        let path_remove = path.clone();
        remove.connect_clicked(move |_| {
            let Some(state) = weak_remove.upgrade() else {
                return;
            };
            let Some(file) = state.paths.as_ref().map(Paths::recent_projects_file) else {
                return;
            };
            let target = path_remove.clone();
            let weak = Rc::downgrade(&state);
            glib::spawn_future_local(async move {
                let _ = gio::spawn_blocking(move || remove_recent_file(&file, &target)).await;
                if let Some(state) = weak.upgrade() {
                    refresh_recent_ui(&state);
                }
            });
        });
        row.add_suffix(&remove);
        let arrow = gtk::Image::builder()
            .icon_name("go-next-symbolic")
            .css_classes(["dim-label"])
            .build();
        row.add_suffix(&arrow);
        let weak = Rc::downgrade(state);
        let target = path.clone();
        row.connect_activated(move |_| {
            if let Some(state) = weak.upgrade() {
                let target = target.clone();
                glib::spawn_future_local(async move {
                    open_folder(&state, &target).await;
                });
            }
        });
        list.append(&row);
    }
    if has_more_recent {
        let all_btn = gtk::Button::builder()
            .label("All Recent…")
            .action_name("win.recent-projects")
            .css_classes(["flat"])
            .valign(gtk::Align::Center)
            .build();
        state.welcome_recent.group.set_header_suffix(Some(&all_btn));
    } else {
        state
            .welcome_recent
            .group
            .set_header_suffix(None::<&gtk::Widget>);
    }
    state.welcome_recent.group.set_visible(!recent.is_empty());

    let fresh = gio::Menu::new();
    if !recent.is_empty() {
        let projects_section = gio::Menu::new();
        for path in &recent {
            let name = display_name(path);
            // Escape underscores so folder names like `my_paper` are not parsed as mnemonics.
            let label = name.replace('_', "__");
            let item = gio::MenuItem::new(Some(&label), None);
            item.set_action_and_target_value(
                Some("win.open-recent-project"),
                Some(&path.to_string_lossy().as_ref().to_variant()),
            );
            projects_section.append_item(&item);
        }
        if has_more_recent {
            projects_section.append(Some("All Recent _Projects…"), Some("win.recent-projects"));
        }
        fresh.append_section(Some("Recent Projects"), &projects_section);
    }
    let actions = gio::Menu::new();
    actions.append(Some("_New File…"), Some("win.new-file"));
    actions.append(Some("Open _Folder…"), Some("win.open-folder"));
    actions.append(Some("New from _Template…"), Some("win.new-from-template"));
    fresh.append_section(None, &actions);
    state.header.open_button.set_menu_model(Some(&fresh));

    // If the welcome screen is currently active with focus still on the fallback Open button (or
    // nowhere), move focus onto the first recent project row once rows arrive.
    if !recent.is_empty() && state.editor_page().as_deref() == Some("empty") {
        let focus = gtk::prelude::GtkWindowExt::focus(&state.window);
        let on_fallback = focus.is_none()
            || focus.as_ref() == Some(state.welcome_recent.open_button.upcast_ref::<gtk::Widget>());
        if on_fallback {
            state.focus_welcome();
        }
    }
}

fn record_recent_and_refresh(state: &Rc<WindowState>) {
    let Some(paths) = state.paths.as_ref() else {
        return;
    };
    let file = paths.recent_projects_file();
    let root = state.workspace.root().path().to_path_buf();
    let should_record = !state.scripted && !is_ephemeral_root(&root);
    let generation = next_refresh_gen(state);
    let weak = Rc::downgrade(state);
    glib::spawn_future_local(async move {
        let all_recent = gio::spawn_blocking(move || {
            if should_record {
                let _ = update_recent_file(&file, &root);
            }
            load_existing_recent(&file)
        })
        .await
        .unwrap_or_default();
        if let Some(state) = weak.upgrade()
            && is_current_refresh(&state, generation)
        {
            apply_recent_ui(&state, all_recent);
        }
    });
}

fn load_existing_recent(file: &Path) -> Vec<PathBuf> {
    read_recent_file(file)
        .into_iter()
        .filter(|p| p.is_dir())
        .collect()
}

fn is_ephemeral_root(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("lemma-") && n.ends_with("-no-project"))
}

/// Reads the recent project list from `paths.recent_projects_file()`.
pub fn load_recent(paths: &Paths) -> Vec<PathBuf> {
    read_recent_file(&paths.recent_projects_file())
}

fn read_recent_file(file: &Path) -> Vec<PathBuf> {
    let Ok(bytes) = std::fs::read(file) else {
        return Vec::new();
    };
    serde_json::from_slice::<Vec<PathBuf>>(&bytes).unwrap_or_default()
}

/// Inserts `root` at the front of `file`, deduplicating and capping at [`MAX_RECENT_PROJECTS`].
pub(crate) fn update_recent_file(file: &Path, root: &Path) -> std::io::Result<()> {
    let mut list = read_recent_file(file);
    list.retain(|p| p != root);
    list.insert(0, root.to_path_buf());
    list.truncate(MAX_RECENT_PROJECTS);
    let json = serde_json::to_vec_pretty(&list).map_err(std::io::Error::other)?;
    write_atomic_private(file, &json)
}

fn remove_recent_file(file: &Path, root: &Path) -> std::io::Result<()> {
    let mut list = read_recent_file(file);
    let before = list.len();
    list.retain(|p| p != root);
    if list.len() == before {
        return Ok(());
    }
    let json = serde_json::to_vec_pretty(&list).map_err(std::io::Error::other)?;
    write_atomic_private(file, &json)
}

fn find_entry_tex(dir: &Path) -> Option<PathBuf> {
    let main = dir.join("main.tex");
    if main.is_file() {
        return Some(main);
    }
    let mut tex: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "tex") && p.is_file())
        .collect();
    tex.sort();
    tex.into_iter()
        .find(|p| read_regular_prefix(p, 8192).is_some_and(|t| t.contains("\\documentclass")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_projects_deduplicates_and_caps() {
        let dir = crate::fsutil::private_temp_dir("lemma-recent-").unwrap();
        let file = dir.join("recent_projects.json");
        for i in 0..(MAX_RECENT_PROJECTS + 5) {
            update_recent_file(&file, &PathBuf::from(format!("/proj/{i}"))).unwrap();
        }
        let list = read_recent_file(&file);
        assert_eq!(list.len(), MAX_RECENT_PROJECTS);
        assert_eq!(
            list[0],
            PathBuf::from(format!("/proj/{}", MAX_RECENT_PROJECTS + 4))
        );
        // Re-opening an older entry moves it to the front without duplicating it.
        update_recent_file(&file, Path::new("/proj/10")).unwrap();
        let list = read_recent_file(&file);
        assert_eq!(list.len(), MAX_RECENT_PROJECTS);
        assert_eq!(list[0], PathBuf::from("/proj/10"));
        assert_eq!(
            list.iter().filter(|p| *p == Path::new("/proj/10")).count(),
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
