//! Image paste and file drops.

use crate::document::DocRef;
use crate::editor::Editor;
use crate::window::WindowState;
use adw::prelude::*;
use std::cell::RefCell;
use std::path::{Component, Path, PathBuf};
use std::rc::{Rc, Weak};

pub const FIGURES_DIR: &str = "figures";
pub const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "pdf", "eps"];
const IMAGE_MIME_TYPES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/bmp",
    "image/tiff",
    "image/webp",
];
pub const RESPONSE_SAVE: &str = "save";
pub const RESPONSE_CANCEL: &str = "cancel";
const LATEX_SPECIAL: &[char] = &['%', '#', '{', '}', '\\', '\n', '\r'];

pub(crate) use lemma_core::strip_comment;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropKind {
    Image,
    Tex,
    Bib,
}

thread_local! {
    static PROMPTS: RefCell<Vec<(Weak<WindowState>, adw::AlertDialog, gtk::Entry)>> =
        const { RefCell::new(Vec::new()) };
}

pub fn attach(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    let view = editor.view();
    let (ws, we) = (Rc::downgrade(state), Rc::downgrade(editor));
    view.connect_paste_clipboard(move |v| {
        if !clipboard_has_image(&v.clipboard().formats()) {
            return;
        }
        v.stop_signal_emission_by_name("paste-clipboard");
        if let (Some(s), Some(e)) = (ws.upgrade(), we.upgrade()) {
            glib::spawn_future_local(async move {
                if let Err(err) = paste_image(&s, &e).await {
                    s.toast(&err);
                }
            });
        }
    });
    let target = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
    target.set_propagation_phase(gtk::PropagationPhase::Capture);
    let (ws, we) = (Rc::downgrade(state), Rc::downgrade(editor));
    target.connect_drop(move |_, value, x, y| {
        let (Some(s), Some(e)) = (ws.upgrade(), we.upgrade()) else {
            return false;
        };
        let Ok(list) = value.get::<gdk::FileList>() else {
            return false;
        };
        let files: Vec<PathBuf> = list.files().iter().filter_map(|f| f.path()).collect();
        if files.is_empty() {
            s.toast("Only local files can be dropped");
            return false;
        }
        let v = e.view();
        let (bx, by) = v.window_to_buffer_coords(gtk::TextWindowType::Widget, x as i32, y as i32);
        let off = v
            .iter_at_location(bx, by)
            .map_or_else(|| e.cursor_offset(), |it| e.document().byte_offset(&it));
        drop_files(&s, &e, &files, off)
    });
    view.add_controller(target);
}

pub fn clipboard_has_image(formats: &gdk::ContentFormats) -> bool {
    let img = formats.contains_type(gdk::Texture::static_type())
        || IMAGE_MIME_TYPES
            .iter()
            .any(|m| formats.contain_mime_type(m));
    let txt = formats.contains_type(glib::Type::STRING)
        || formats.mime_types().iter().any(|m| {
            m.starts_with("text/plain") || matches!(m.as_str(), "UTF8_STRING" | "STRING" | "TEXT")
        });
    img && !txt
}

pub fn default_name(figures: &Path) -> String {
    (1..)
        .map(|n| format!("fig-{n}"))
        .find(|n| !figures.join(format!("{n}.png")).exists())
        .unwrap_or_else(|| "fig".into())
}

pub fn clean_name(name: &str) -> Result<String, String> {
    let name = strip_ext(name.trim(), ".png");
    if name.is_empty() {
        return Err("Enter a name".into());
    }
    if name.starts_with('.') {
        return Err("The name cannot start with a dot".into());
    }
    if name.len() > 100 {
        return Err("The name is too long".into());
    }
    if let Some(c) = name
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
    {
        return Err(format!("“{c}” cannot be used in a figure name"));
    }
    Ok(name.to_owned())
}

fn strip_ext<'a>(s: &'a str, ext: &str) -> &'a str {
    s.len()
        .checked_sub(ext.len())
        .filter(|&c| s.is_char_boundary(c) && s[c..].eq_ignore_ascii_case(ext))
        .map_or(s, |c| &s[..c])
}

pub fn include_graphics(path: &str) -> String {
    format!("\\includegraphics[width=0.8\\textwidth]{{{path}}}")
}

pub async fn paste_image(
    state: &Rc<WindowState>,
    editor: &Rc<Editor>,
) -> Result<Option<PathBuf>, String> {
    let (doc, buf) = (editor.document().clone(), editor.buffer().clone());
    let mark = buf.create_mark(None, &buf.iter_at_mark(&buf.get_insert()), false);
    let res = paste_image_at(state, editor, &mark).await;
    buf.delete_mark(&mark);
    if let Ok(Some(path)) = &res {
        let base = doc.path().parent().unwrap_or(Path::new("/"));
        state.toast(&format!("Saved {}", relative_path(base, path).display()));
    }
    res
}

async fn paste_image_at(
    state: &Rc<WindowState>,
    editor: &Rc<Editor>,
    mark: &gtk::TextMark,
) -> Result<Option<PathBuf>, String> {
    let tex = editor
        .view()
        .clipboard()
        .read_texture_future()
        .await
        .map_err(|e| format!("Cannot read the image on the clipboard: {e}"))?
        .ok_or("The clipboard holds no image")?;
    let dir = editor
        .document()
        .path()
        .parent()
        .map(Path::to_path_buf)
        .ok_or("The document has no directory")?;
    let figures = dir.join(FIGURES_DIR);
    let rel = relative_path(
        &path_base(state, editor.document()),
        &resolved_dir(&figures),
    );
    let folder = latex_path(&rel)
        .filter(|f| !unsafe_in_latex(f))
        .ok_or("The figures folder's path holds characters LaTeX misreads (% # { } or \\)")?;
    let Some(name) = ask_name(state, &figures).await else {
        return Ok(None);
    };
    let path = figures.join(format!("{name}.png"));
    let p2 = path.clone();
    gio::spawn_blocking(move || -> Result<(), String> {
        use std::io::Write;
        let disp = p2.display().to_string();
        if let Some(d) = p2.parent() {
            std::fs::create_dir_all(d)
                .map_err(|e| format!("Cannot create {}: {e}", d.display()))?;
        }
        let png = tex.save_to_png_bytes();
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&p2)
            .map_err(|e| format!("Cannot save {disp}: {e}"))?;
        f.write_all(&png)
            .and_then(|()| f.sync_all())
            .map_err(|e| format!("Cannot save {disp}: {e}"))
    })
    .await
    .map_err(|_| "Saving the image failed".to_owned())??;
    if !editor.document().is_open() || mark.is_deleted() {
        return Err("The document was closed; the image was saved but not inserted".into());
    }
    let buf = editor.buffer();
    let mut at = buf.iter_at_mark(mark);
    buf.begin_user_action();
    buf.insert(&mut at, &include_graphics(&format!("{folder}/{name}")));
    buf.end_user_action();
    buf.place_cursor(&at);
    Ok(Some(path))
}

pub fn name_prompt(state: &WindowState) -> Option<(adw::AlertDialog, gtk::Entry)> {
    PROMPTS.with_borrow(|ps| {
        ps.iter()
            .find(|(s, _, _)| std::ptr::eq(s.as_ptr(), state))
            .map(|(_, d, e)| (d.clone(), e.clone()))
    })
}

async fn ask_name(state: &Rc<WindowState>, figures: &Path) -> Option<String> {
    let f2 = figures.to_path_buf();
    let default = gio::spawn_blocking(move || default_name(&f2))
        .await
        .unwrap_or_else(|_| "fig-1".into());
    let dialog = adw::AlertDialog::new(
        Some("Paste Image"),
        Some("The image is saved as a PNG file in the figures folder next to this document."),
    );
    dialog.add_responses(&[(RESPONSE_CANCEL, "_Cancel"), (RESPONSE_SAVE, "_Save")]);
    dialog.set_response_appearance(RESPONSE_SAVE, adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some(RESPONSE_SAVE));
    dialog.set_close_response(RESPONSE_CANCEL);
    let entry = gtk::Entry::new();
    entry.set_text(&default);
    entry.set_activates_default(true);
    entry.set_hexpand(true);
    entry.update_property(&[gtk::accessible::Property::Label("Figure file name")]);
    let error = gtk::Label::new(None);
    error.set_xalign(0.0);
    error.set_wrap(true);
    error.set_css_classes(&["error", "caption"]);
    error.set_visible(false);
    let suffix = gtk::Label::new(Some(".png"));
    suffix.add_css_class("dim-label");
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.append(&entry);
    row.append(&suffix);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
    content.append(&row);
    content.append(&error);
    dialog.set_extra_child(Some(&content));
    let (d2, e2, f2) = (dialog.clone(), error.clone(), figures.to_path_buf());
    let validate = move |ent: &gtk::Entry| {
        let err = match clean_name(&ent.text()) {
            Ok(n) if f2.join(format!("{n}.png")).exists() => {
                Some(format!("{FIGURES_DIR}/{n}.png already exists"))
            }
            Ok(_) => None,
            Err(e) => Some(e),
        };
        d2.set_response_enabled(RESPONSE_SAVE, err.is_none());
        e2.set_visible(err.is_some());
        e2.set_label(err.as_deref().unwrap_or(""));
    };
    validate(&entry);
    entry.connect_changed(validate);
    PROMPTS.with_borrow_mut(|p| p.push((Rc::downgrade(state), dialog.clone(), entry.clone())));
    dialog.set_focus(Some(&entry));
    let resp = dialog.clone().choose_future(Some(&state.window)).await;
    PROMPTS.with_borrow_mut(|p| p.retain(|(_, d, _)| d != &dialog));
    (resp == RESPONSE_SAVE)
        .then(|| clean_name(&entry.text()).ok())
        .flatten()
}

pub fn drop_kind(path: &Path) -> Option<DropKind> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "tex" => Some(DropKind::Tex),
        "bib" => Some(DropKind::Bib),
        e if IMAGE_EXTENSIONS.contains(&e) => Some(DropKind::Image),
        _ => None,
    }
}

pub fn relative_path(from_dir: &Path, to: &Path) -> PathBuf {
    let (from, to_c): (Vec<Component>, Vec<Component>) =
        (from_dir.components().collect(), to.components().collect());
    if let (Some(Component::Prefix(a)), Some(Component::Prefix(b))) = (from.first(), to_c.first())
        && a != b
    {
        return to.to_path_buf();
    }
    let common = from.iter().zip(&to_c).take_while(|(a, b)| a == b).count();
    let mut out = PathBuf::new();
    for _ in common..from.len() {
        out.push("..");
    }
    for c in &to_c[common..] {
        out.push(c.as_os_str());
    }
    out
}

fn latex_path(path: &Path) -> Option<String> {
    let s = path.to_str()?;
    #[cfg(windows)]
    return Some(s.replace('\\', "/"));
    #[cfg(not(windows))]
    Some(s.to_owned())
}

pub fn path_base(state: &WindowState, doc: &DocRef) -> PathBuf {
    known_path_base(state, doc).unwrap_or_else(|| own_dir(&crate::workspace::normalize(doc.path())))
}

pub fn known_path_base(state: &WindowState, doc: &DocRef) -> Option<PathBuf> {
    let path = crate::workspace::normalize(doc.path());
    let own = own_dir(&path);
    let subfile = {
        let idx = state.workspace.index.borrow();
        match idx.files.get(&path) {
            Some(f) => f.magic.subfiles_parent.is_some(),
            None => crate::editor::math_preview::parse_doc_magic(doc)
                .subfiles_parent
                .is_some(),
        }
    };
    if subfile {
        return Some(own);
    }
    let root = crate::editor::math_preview::root_for(state, doc)?;
    if root == path {
        return Some(own);
    }
    let idx = state.workspace.index.borrow();
    Some(
        idx.project_files_with_dirs(&root)
            .into_iter()
            .find(|(f, _)| *f == path)
            .map(|(_, d)| d)
            .or_else(|| root.parent().map(Path::to_path_buf))
            .unwrap_or(own),
    )
}

fn own_dir(path: &Path) -> PathBuf {
    path.parent()
        .map_or_else(|| PathBuf::from("/"), Path::to_path_buf)
}

fn resolved_dir(file: &Path) -> PathBuf {
    match (file.parent(), file.file_name()) {
        (Some(d), Some(n)) if !d.as_os_str().is_empty() => crate::workspace::normalize(d).join(n),
        _ => file.to_path_buf(),
    }
}

pub fn drop_command(dir: &Path, file: &Path, biblatex: bool) -> Option<String> {
    let kind = drop_kind(file)?;
    let rel = latex_path(&relative_path(dir, file))?;
    if unsafe_in_latex(&rel) {
        return None;
    }
    Some(match kind {
        DropKind::Image => include_graphics(&rel),
        DropKind::Tex => format!("\\input{{{}}}", strip_ext(&rel, ".tex")),
        DropKind::Bib if biblatex => format!("\\addbibresource{{{rel}}}"),
        DropKind::Bib => format!("\\bibliography{{{}}}", strip_ext(&rel, ".bib")),
    })
}

pub fn unsafe_in_latex(name: &str) -> bool {
    name.contains(LATEX_SPECIAL)
}

pub fn uses_biblatex(text: &str) -> bool {
    text.lines().any(|line| {
        let l = lemma_core::strip_comment(line);
        l.contains("\\addbibresource")
            || (l.contains("\\usepackage")
                && l.split(['{', '}', ',']).any(|p| p.trim() == "biblatex"))
    })
}

pub fn drop_files(
    state: &Rc<WindowState>,
    editor: &Rc<Editor>,
    files: &[PathBuf],
    offset: usize,
) -> bool {
    let biblatex = state
        .workspace
        .documents()
        .iter()
        .any(|d| d.with_text(uses_biblatex));
    let base = path_base(state, editor.document());
    let (mut lines, mut skipped, mut refused) = (Vec::new(), Vec::new(), Vec::new());
    for f in files {
        let name = crate::fsutil::display_name(f);
        match drop_command(&base, &resolved_dir(f), biblatex) {
            Some(line) => lines.push(line),
            None if drop_kind(f).is_some() => refused.push(name),
            None => skipped.push(name),
        }
    }
    if !skipped.is_empty() {
        state.toast(&format!(
            "Not inserted (only images, .tex and .bib files): {}",
            skipped.join(", ")
        ));
    }
    if !refused.is_empty() {
        state.toast(&format!(
            "Not inserted (rename it without % # {{ }} or \\ first): {}",
            refused.join(", ")
        ));
    }
    if lines.is_empty() {
        return false;
    }
    let Some(mut at) = editor.iter_near(offset) else {
        return false;
    };
    let buf = editor.buffer();
    let nl = crate::editor::snippets::line_break_at(buf.upcast_ref(), &at);
    let mut text = lines.join(nl);
    if !at.starts_line() {
        at.forward_line();
        if !at.starts_line() {
            text.insert_str(0, nl);
        }
    }
    if !at.is_end() {
        text.push_str(nl);
    }
    buf.begin_user_action();
    buf.insert(&mut at, &text);
    buf.end_user_action();
    buf.place_cursor(&at);
    editor.view().grab_focus();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_paths_and_commands() {
        for (a, b) in [
            (" fig-3 ", "fig-3"),
            ("plot.PNG", "plot"),
            ("a_b.v2", "a_b.v2"),
        ] {
            assert_eq!(clean_name(a).unwrap(), b);
        }
        for bad in ["", ".png", ".hidden", "a b", "../x", "é", &"x".repeat(101)] {
            assert!(clean_name(bad).is_err(), "{bad}");
        }
        for (a, b, exp) in [
            ("/a/b", "/a/b/c.png", "c.png"),
            ("/a/b", "/a/b/f/c.png", "f/c.png"),
            ("/a/b/ch", "/a/b/f/c.png", "../f/c.png"),
            ("/a/b", "/x/y.tex", "../../x/y.tex"),
        ] {
            assert_eq!(
                relative_path(Path::new(a), Path::new(b)),
                PathBuf::from(exp)
            );
        }
        let (cur, root) = (Path::new("/p/chapters"), Path::new("/p"));
        for (base, f, bib, exp) in [
            (
                cur,
                "/p/chapters/img/plot.PNG",
                false,
                Some("\\includegraphics[width=0.8\\textwidth]{img/plot.PNG}"),
            ),
            (
                cur,
                "/p/fig.pdf",
                false,
                Some("\\includegraphics[width=0.8\\textwidth]{../fig.pdf}"),
            ),
            (
                cur,
                "/p/chapters/proofs.tex",
                false,
                Some("\\input{proofs}"),
            ),
            (cur, "/p/refs.bib", false, Some("\\bibliography{../refs}")),
            (
                cur,
                "/p/refs.bib",
                true,
                Some("\\addbibresource{../refs.bib}"),
            ),
            (cur, "/p/notes.txt", false, None),
            (cur, "/p/Makefile", false, None),
            (
                root,
                "/p/fig.pdf",
                false,
                Some("\\includegraphics[width=0.8\\textwidth]{fig.pdf}"),
            ),
            (
                root,
                "/p/chapters/proofs.tex",
                false,
                Some("\\input{chapters/proofs}"),
            ),
            (root, "/p/refs.bib", false, Some("\\bibliography{refs}")),
        ] {
            assert_eq!(drop_command(base, Path::new(f), bib).as_deref(), exp);
        }
        assert_eq!(
            include_graphics("figures/fig-1"),
            "\\includegraphics[width=0.8\\textwidth]{figures/fig-1}"
        );
        for s in [
            "\\usepackage[style=alphabetic]{biblatex}\n",
            "\\usepackage{amsmath, biblatex}\n",
            "\\addbibresource{refs.bib}\n",
        ] {
            assert!(uses_biblatex(s));
        }
        for s in [
            "% \\usepackage{biblatex}\n\\bibliography{refs}\n",
            "\\usepackage{biblatex-chicago-notes}\n",
            "50\\% \\usepackage{amsmath}",
        ] {
            assert!(!uses_biblatex(s));
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_drop_commands_use_slashes() {
        let cur = Path::new(r"C:\Users\u\thesis\chapters");
        assert_eq!(
            drop_command(cur, Path::new(r"C:\Users\u\thesis\figures\plot.png"), false).as_deref(),
            Some("\\includegraphics[width=0.8\\textwidth]{../figures/plot.png}")
        );
        assert_eq!(
            drop_command(cur, Path::new(r"D:\shared\refs.bib"), true).as_deref(),
            Some("\\addbibresource{D:/shared/refs.bib}")
        );
    }
}
