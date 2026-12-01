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
use crate::palette::{Picker, PickerRow, PickerSpec, char_positions, matcher};
use crate::session;
use crate::window::WindowState;
use crate::workspace::{self, normalize};
use adw::prelude::*;
use lemma_config::Paths;
use lemma_core::ProjectRoot;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// Maximum number of recent project folders kept in `recent_projects.json`.
pub const MAX_RECENT_PROJECTS: usize = 15;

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
    app::set_default_accels(state, &[("win.open-folder", &["<Control><Shift>o"])]);

    state
        .header
        .menu_files
        .insert(0, Some("Open _Folder…"), Some("win.open-folder"));
    state
        .header
        .menu_files
        .insert(1, Some("Recent _Projects…"), Some("win.recent-projects"));

    // Record the initial root (once a tab opens or on root change) so empty no-project windows do
    // not pollute the recent list.
    state.connect_root_changed(|state| record_recent(state));
    let weak = Rc::downgrade(state);
    state.tab_view.connect_page_attached(move |_, _, _| {
        if let Some(state) = weak.upgrade() {
            record_recent(&state);
        }
    });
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
    if !dir.is_dir() {
        state.toast(&format!("{} is not a folder", dir.display()));
        return;
    }
    if dir == state.workspace.root().path() {
        state.toast("This folder is already the current project");
        return;
    }
    if state.workspace.is_empty() {
        match ProjectRoot::new(&dir) {
            Ok(root) => {
                state.pin_root();
                state.switch_project_root(root);
                // Restore the new project's session if enabled, or open its main.tex when empty.
                if state.config.session.restore {
                    let _ = session::restore(state).await;
                }
                if state.editors().is_empty()
                    && let Some(main) = find_entry_tex(&dir)
                {
                    let _ = state.open_file(&main).await;
                }
                record_recent(state);
            }
            Err(e) => state.toast(&format!("Cannot open {}: {e}", dir.display())),
        }
        return;
    }
    match crate::templates::launch(&dir) {
        Ok(()) => {
            let name = dir
                .file_name()
                .map_or_else(|| dir.display().to_string(), |n| n.to_string_lossy().into_owned());
            state.toast(&format!("Opening “{name}” in a new window"));
        }
        Err(e) => state.toast(&e),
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
    let target = workspace::detect_project_root(&doc_path)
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
            state.toast(&format!("Switched project folder to {}", display_dir(state, &dir)));
        }
        Err(e) => state.toast(&format!("Cannot switch project root: {e}")),
    }
}

/// Shows a fuzzy picker of recently opened project folders.
pub fn show_recent(state: &Rc<WindowState>) {
    let projects = state
        .paths
        .as_ref()
        .map(load_recent)
        .unwrap_or_default();
    let current = state.workspace.root().path().to_path_buf();
    let home = state.paths.as_ref().map(|p| p.home.clone());
    let items: Rc<Vec<(PathBuf, String, String)>> = Rc::new(
        projects
            .into_iter()
            .filter(|p| p.is_dir())
            .map(|p| {
                let title = p
                    .file_name()
                    .map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned());
                let subtitle = abbreviate(&p, home.as_deref());
                (p, title, subtitle)
            })
            .collect(),
    );
    let items_filter = items.clone();
    let current_filter = current.clone();
    Picker::open(
        state,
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

/// Records `state`'s current project root at the front of `recent_projects.json` (on the jobs
/// thread). Skipped in scripted runs and for the temporary `no-project` stand-in directory.
pub fn record_recent(state: &WindowState) {
    if state.scripted {
        return;
    }
    let Some(paths) = state.paths.as_ref() else {
        return;
    };
    let root = state.workspace.root().path().to_path_buf();
    if is_ephemeral_root(&root) {
        return;
    }
    let file = paths.recent_projects_file();
    glib::spawn_future_local(async move {
        let _ = gio::spawn_blocking(move || update_recent_file(&file, &root)).await;
    });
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
    use std::io::Write as _;
    let mut list = read_recent_file(file);
    list.retain(|p| p != root);
    list.insert(0, root.to_path_buf());
    list.truncate(MAX_RECENT_PROJECTS);
    if let Some(parent) = file.parent() {
        crate::fsutil::private_dir_builder().create(parent)?;
    }
    let json = serde_json::to_vec_pretty(&list).map_err(std::io::Error::other)?;
    let tmp = file.with_extension(format!("json.{}.tmp", std::process::id()));
    let written = crate::fsutil::private_file_options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp)
        .and_then(|mut f| {
            f.write_all(&json)?;
            f.sync_data()
        })
        .and_then(|()| std::fs::rename(&tmp, file));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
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
    tex.into_iter().find(|p| {
        std::fs::read_to_string(p)
            .ok()
            .is_some_and(|t| t.contains("\\documentclass"))
    })
}

fn display_dir(state: &WindowState, path: &Path) -> String {
    let home = state.paths.as_ref().map(|p| p.home.as_path());
    abbreviate(path, home)
}

fn abbreviate(path: &Path, home: Option<&Path>) -> String {
    match home.and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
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
        assert_eq!(list[0], PathBuf::from(format!("/proj/{}", MAX_RECENT_PROJECTS + 4)));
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
