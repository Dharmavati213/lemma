//! New File, Save As, and writing a copy (Vim `:w path`).

use crate::agent::{bridge, panel};
use crate::document::DocRef;
use crate::editor::Editor;
use crate::saver::{DiskState, SaveError};
use crate::window::WindowState;
use crate::workspace::{detect_project_root_async, normalize};
use adw::prelude::*;
use lemma_core::Origin;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

pub const NEW_FILE_NAME: &str = "untitled.tex";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveDialog {
    pub title: &'static str,
    pub folder: PathBuf,
    pub name: String,
}

pub type DialogHook = dyn Fn(&SaveDialog) -> Option<PathBuf>;

thread_local! {
    static DIALOG_HOOK: RefCell<Option<Rc<DialogHook>>> = const { RefCell::new(None) };
}

pub fn set_dialog_hook(hook: Option<Box<DialogHook>>) {
    DIALOG_HOOK.with_borrow_mut(|h| *h = hook.map(Rc::from));
}

async fn ask(state: &Rc<WindowState>, q: SaveDialog, accept: &str) -> Option<PathBuf> {
    if let Some(hook) = DIALOG_HOOK.with_borrow(Clone::clone) {
        return hook(&q);
    }
    if state.scripted {
        tracing::info!("no {} dialog in a scripted run", q.title);
        return None;
    }
    let d = gtk::FileDialog::builder()
        .title(q.title)
        .accept_label(accept)
        .modal(true)
        .initial_folder(&gio::File::for_path(&q.folder))
        .initial_name(q.name.as_str())
        .build();
    let path = d.save_future(Some(&state.window)).await.ok()?.path();
    if path.is_none() {
        state.toast("Only local files can be written");
    }
    path
}

fn active_folder(state: &WindowState) -> PathBuf {
    state
        .active_editor()
        .and_then(|e| e.document().path().parent().map(Path::to_path_buf))
        .unwrap_or_else(|| state.workspace.root().path().to_path_buf())
}

fn display(state: &WindowState, path: &Path) -> String {
    let root = state.workspace.root();
    root.relative(path)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

async fn detected_root(path: &Path) -> Option<PathBuf> {
    let det = detect_project_root_async(path.to_path_buf()).await;
    det.or_else(|| path.parent().map(Path::to_path_buf))
}

fn release_if_same(state: &WindowState, target: &Path, doc: &DocRef) {
    if state
        .workspace
        .get(target)
        .is_some_and(|d| Rc::ptr_eq(&d, doc))
    {
        state.workspace.release(doc);
    }
}

pub fn new_file_dialog(state: &Rc<WindowState>) {
    new_file_in_folder(state, active_folder(state));
}

pub fn new_file_in_folder(state: &Rc<WindowState>, folder: PathBuf) {
    let state = state.clone();
    glib::spawn_future_local(async move {
        let q = SaveDialog {
            title: "New File",
            folder,
            name: NEW_FILE_NAME.into(),
        };
        let Some(path) = ask(&state, q, "_Create").await else {
            return;
        };
        if !state.opens_inside_root(&path) {
            let norm = normalize(&path);
            let cur = state.workspace.root().path().to_path_buf();
            let anc = detected_root(&norm)
                .await
                .is_some_and(|d| cur.starts_with(d));
            if !anc && !state.scripted && crate::templates::launch(&norm).is_ok() {
                let name = crate::fsutil::display_name(&norm);
                state.toast(&format!("Creating “{name}” in a new window"));
                return;
            }
        }
        if let Err(e) = new_file(&state, &path).await {
            state.toast(&e);
        }
    });
}

pub async fn new_file(state: &Rc<WindowState>, path: &Path) -> Result<Rc<Editor>, String> {
    let f = gio::File::for_path(path);
    let attr = gio::FILE_ATTRIBUTE_STANDARD_TYPE;
    let exists = f
        .query_info_future(attr, gio::FileQueryInfoFlags::NONE, glib::Priority::DEFAULT)
        .await
        .is_ok();
    let editor = state.open_file(path).await?;
    if exists {
        let name = display(state, editor.document().path());
        state.toast(&format!("“{name}” exists already; it is opened as it is"));
    }
    Ok(editor)
}

fn agent_refusal(state: &WindowState, copy: bool) -> Option<String> {
    let c = state.agent_controller()?;
    let who = bridge::agent_label(state.config.agent.backend, &state.config.agent);
    if panel::is_busy(c) {
        return Some(format!(
            "{who} is still working; wait for it or stop it first"
        ));
    }
    (copy && bridge::in_agent_window(c)).then(|| {
        format!("{who}'s turn has just ended, and a new file would count as its change; write it again in a few seconds")
    })
}

fn save_as_refusal(state: &WindowState, doc: &DocRef) -> Option<String> {
    agent_refusal(state, false).or_else(|| {
        doc.review
            .borrow()
            .as_ref()
            .is_some_and(|r| !r.is_clean())
            .then(|| {
                let name = doc.display_name();
                format!(
                    "“{name}” has agent changes that are not decided; accept or reject them first"
                )
            })
    })
}

fn target_refusal(state: &WindowState, target: &Path) -> Option<String> {
    let held = state.workspace.get(target)?;
    let name = display(state, target);
    let msg = if held.is_open() {
        format!("“{name}” is open in another tab; save it there, or close it first")
    } else if held.review.borrow().is_some() {
        format!("“{name}” has agent changes to review; decide them first")
    } else if held.is_dirty() {
        format!("“{name}” has changes that are not saved yet; Save All writes them")
    } else {
        state.workspace.release(&held);
        return None;
    };
    Some(msg)
}

async fn write_new(
    state: &WindowState,
    doc: &DocRef,
    target: &Path,
    overwrite: bool,
) -> Result<DocRef, String> {
    if let Some(why) = target_refusal(state, target) {
        return Err(why);
    }
    let copy = state.workspace.insert_closed(target, doc.text());
    copy.saver.set_loaded(doc.charset(), DiskState::Absent);
    let res = if overwrite {
        copy.save_overwriting().await
    } else {
        copy.save().await
    };
    let Err(e) = res else { return Ok(copy) };
    release_if_same(state, target, &copy);
    let name = display(state, target);
    Err(match e {
        SaveError::ExternallyModified => format!("“{name}” exists; add ! to write over it"),
        SaveError::Io(e) => format!("Could not write “{name}”: {e}"),
    })
}

pub fn save_as_dialog(state: &Rc<WindowState>) {
    let Some(editor) = state.active_editor() else {
        return;
    };
    if let Some(why) = save_as_refusal(state, editor.document()) {
        return state.toast(&why);
    }
    let state = state.clone();
    glib::spawn_future_local(async move {
        let doc = editor.document();
        let folder = doc
            .path()
            .parent()
            .map_or_else(|| active_folder(&state), Path::to_path_buf);
        let q = SaveDialog {
            title: "Save As",
            folder,
            name: doc.display_name(),
        };
        if let Some(path) = ask(&state, q, "_Save").await
            && let Err(e) = save_as(&state, &editor, &path, true).await
        {
            state.toast(&e);
        }
    });
}

pub async fn save_as(
    state: &Rc<WindowState>,
    editor: &Rc<Editor>,
    path: &Path,
    overwrite: bool,
) -> Result<(), String> {
    let (doc, target) = (editor.document().clone(), normalize(path));
    if target == doc.path() {
        state.save_document(&doc);
        return Ok(());
    }
    if let Some(why) = save_as_refusal(state, &doc) {
        return Err(why);
    }
    let version = doc.version();
    write_new(state, &doc, &target, overwrite).await?;
    let new = state.open_file(&target).await?;
    if doc.version() != version {
        let edits = new
            .document()
            .with_text(|w| doc.with_text(|n| lemma_review::minimal_edits(w, n)));
        new.document()
            .apply_edits(&edits, Origin::User)
            .map_err(|e| format!("Could not change the text: {e}"))?;
    }
    new.place_cursor_at(editor.cursor_offset());
    new.after_first_frame(|ed| {
        ed.view()
            .scroll_to_mark(&ed.buffer().get_insert(), 0.0, true, 0.0, 0.5);
    });
    state.replace_tab(editor, &new);
    if !target.starts_with(state.workspace.root().path()) {
        let cur = state.workspace.root().path().to_path_buf();
        let docs = state.workspace.documents();
        if let Some(dir) = detected_root(&target).await
            && (cur.starts_with(&dir) || docs.iter().all(|d| d.path().starts_with(&dir)))
            && let Ok(root) = lemma_core::ProjectRoot::new(&dir)
        {
            state.unpin_root();
            state.switch_project_root(root);
        } else {
            state.offer_switch_project_for_file(&target);
        }
    }
    Ok(())
}

pub async fn write_copy(
    state: &Rc<WindowState>,
    doc: &DocRef,
    path: &Path,
    overwrite: bool,
) -> Result<(), String> {
    let target = normalize(path);
    if target == doc.path() {
        state.save_document(doc);
        return Ok(());
    }
    if let Some(why) = agent_refusal(state, true) {
        return Err(why);
    }
    let copy = write_new(state, doc, &target, overwrite).await?;
    release_if_same(state, &target, &copy);
    state.toast(&format!("Wrote “{}”", display(state, &target)));
    Ok(())
}
