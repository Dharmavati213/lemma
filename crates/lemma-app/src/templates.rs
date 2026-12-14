//! New documents from templates and project `CLAUDE.md` generation.

use crate::ui::add_action;
use crate::{weak_cb, window::WindowState, workspace::walk_project};
use adw::prelude::*;
use lemma_build::Engine;
use std::cell::{Cell, RefCell};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

macro_rules! set { ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let __w = $w; $(__w.$m($($a),*);)* __w }}; }
macro_rules! compact { ($($it:tt)*) => { $($it)* }; }

type Launcher = Box<dyn Fn(&Path) -> Result<(), String>>;
thread_local! {
    static LAUNCHER: RefCell<Option<Launcher>> = const { RefCell::new(None) };
    static DIALOGS: RefCell<Vec<Rc<TemplateDialog>>> = const { RefCell::new(Vec::new()) };
}

pub const MAIN_FILE: &str = "main.tex";
pub const TEMPLATE_ACTION: &str = "new-from-template";
pub const INSTRUCTIONS_ACTION: &str = "create-project-instructions";
pub const INSTRUCTIONS_FILE: &str = "CLAUDE.md";
const MAX_READ_FILES: usize = 200;
const MAX_READ_BYTES: u64 = 256 << 10;

#[derive(Debug)]
pub struct Template {
    pub id: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub files: &'static [(&'static str, &'static str)],
}

macro_rules! templates {
    ($($id:literal : $t:literal | $d:literal => [$($p:literal),+]);+ $(;)?) => {
        pub const TEMPLATES: &[Template] = &[$(Template {
            id: $id, title: $t, description: $d,
            files: &[$(($p, include_str!(concat!("../../../data/templates/", $id, "/", $p)))),+],
        }),+];
    };
}

templates! {
    "amsart" : "AMS Article" | "amsart with theorem environments and a BibTeX bibliography (amsalpha)" => ["main.tex", "references.bib"];
    "article" : "Article" | "article with amsthm, cleveref and a biblatex bibliography" => ["main.tex", "references.bib"];
    "beamer" : "Beamer Slides" | "A talk: title frame, overview and sections" => ["main.tex"];
    "thesis" : "Thesis" | "book with one file per chapter, a macros file and biblatex" => ["main.tex", "macros.tex", "chapters/introduction.tex", "chapters/preliminaries.tex", "references.bib"];
    "notes" : "Lecture Notes" | "article with lecture sections, theorem and exercise environments, and cleveref" => ["main.tex"];
    "minimal" : "Minimal" | "A bare article with amsmath and amssymb" => ["main.tex"];
}

compact! {
    pub fn set_launcher(launcher: Option<Launcher>) { LAUNCHER.with_borrow_mut(|l| *l = launcher); }
    pub fn template(id: &str) -> Option<&'static Template> { TEMPLATES.iter().find(|t| t.id == id) }
    pub fn dialog(state: &WindowState) -> Option<Rc<TemplateDialog>> { DIALOGS.with_borrow(|l| l.iter().find(|d| std::ptr::eq(d.state.as_ptr(), state)).cloned()) }
    fn files_preview_text(t: &Template) -> String { format!("Creates {}", t.files.iter().map(|(n, _)| *n).collect::<Vec<_>>().join(", ")) }
    fn lbl(text: &str, cls: &[&str]) -> gtk::Label { set! { gtk::Label::new(Some(text)); set_xalign(0.0), set_wrap(true), set_css_classes(cls) } }
}

pub(crate) fn launch(main: &Path) -> Result<(), String> {
    compact! {
        if let Some(res) = LAUNCHER.with_borrow(|l| l.as_ref().map(|f| f(main))) { return res; }
        let fail = |e: &dyn std::fmt::Display| format!("Lemma could not open a new window: {e}");
        let exe = std::env::current_exe().map_err(|e| fail(&e))?;
        gio::Subprocess::newv(&[exe.as_os_str(), main.as_os_str()], gio::SubprocessFlags::NONE).map(|_| ()).map_err(|e| fail(&e))
    }
}

pub fn create(template: &Template, dir: &Path) -> Result<PathBuf, String> {
    compact! {
        if let Some((ex, _)) = template.files.iter().find(|(f, _)| dir.join(f).symlink_metadata().is_ok()) {
            return Err(format!("{ex} already exists in {}; choose an empty folder", dir.display()));
        }
        let (mut written, mut made) = (Vec::new(), Vec::new());
        for (file, text) in template.files {
            let path = dir.join(file);
            let res = path.parent().map_or(Ok(()), |p| create_dirs(p, &mut made)).and_then(|()| write_new(&path, text));
            if let Err(e) = res {
                written.into_iter().for_each(|p| { let _ = std::fs::remove_file(p); });
                made.iter().rev().for_each(|d| { let _ = std::fs::remove_dir(d); });
                return Err(format!("Cannot write {}: {e}", path.display()));
            }
            written.push(path);
        }
        Ok(dir.join(MAIN_FILE))
    }
}

fn create_dirs(dir: &Path, made: &mut Vec<PathBuf>) -> std::io::Result<()> {
    compact! {
        let missing: Vec<&Path> = dir.ancestors().take_while(|d| !d.as_os_str().is_empty() && d.symlink_metadata().is_err()).collect();
        let res = std::fs::create_dir_all(dir);
        made.extend(missing.into_iter().rev().filter(|d| d.is_dir()).map(Path::to_path_buf));
        res
    }
}

fn write_new(path: &Path, text: &str) -> std::io::Result<()> {
    compact! {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(path)?;
        let res = f.write_all(text.as_bytes()).and_then(|()| f.sync_all());
        if res.is_err() { drop(f); let _ = std::fs::remove_file(path); }
        res
    }
}

pub fn install(state: &Rc<WindowState>) {
    compact! {
        let run_inst = |s: &Rc<WindowState>| {
            let s = s.clone();
            glib::spawn_future_local(async move { if let Err(e) = create_project_instructions(&s).await { s.toast(&e); } });
        };
        for (name, label, menu, run) in [
            (TEMPLATE_ACTION, "New Document from Template", "New from _Template…", show as fn(&Rc<WindowState>)),
            (INSTRUCTIONS_ACTION, "Create Project Instructions (CLAUDE.md)", "Create Project _Instructions", run_inst),
        ] {
            add_action(&state.window, name, weak_cb!(state, |s| run(&s)));
            let det = format!("win.{name}");
            crate::app::describe_action(&det, label, crate::app::ShortcutGroup::General, None);
            state.header.menu_files.append(Some(menu), Some(&det));
        }
    }
}

pub struct TemplateDialog {
    state: Weak<WindowState>,
    pub dialog: adw::Dialog,
    checks: Vec<gtk::CheckButton>,
    selected: Cell<usize>,
    files_preview: gtk::Label,
    folder: RefCell<Option<PathBuf>>,
    folder_row: adw::ActionRow,
    pub create_button: gtk::Button,
    busy_spinner: adw::Spinner,
    error: gtk::Label,
    busy: Cell<bool>,
}

pub fn show(state: &Rc<WindowState>) {
    compact! {
        if let Some(open) = dialog(state) { open.dialog.present(Some(&state.window)); return; }
        let d = TemplateDialog::new(state);
        DIALOGS.with_borrow_mut(|l| l.push(d.clone()));
        d.dialog.connect_closed(|dlg| DIALOGS.with_borrow_mut(|l| l.retain(|x| &x.dialog != dlg)));
        d.dialog.present(Some(&state.window));
    }
}

impl TemplateDialog {
    fn new(state: &Rc<WindowState>) -> Rc<Self> {
        compact! {
            let group = set! { adw::PreferencesGroup::new(); set_title("Template") };
            let mut checks: Vec<gtk::CheckButton> = Vec::new();
            for t in TEMPLATES {
                let chk = gtk::CheckButton::new();
                if let Some(f) = checks.first() { chk.set_group(Some(f)); } else { chk.set_active(true); }
                let row = set! { adw::ActionRow::new(); set_title(t.title), set_subtitle(t.description), set_activatable_widget(Some(&chk)), add_prefix(&chk) };
                group.add(&row);
                checks.push(chk);
            }
            let files_preview = set! { lbl(&files_preview_text(&TEMPLATES[0]), &["caption", "dim-label"]); set_margin_start(6), set_margin_end(6) };
            let tpl_sec = set! { gtk::Box::new(gtk::Orientation::Vertical, 8); append(&group), append(&files_preview) };
            let choose = set! { gtk::Button::with_mnemonic("_Choose…"); set_valign(gtk::Align::Center) };
            let icon = set! { gtk::Image::from_icon_name("folder-symbolic"); add_css_class("dim-label") };
            let folder_row = set! { adw::ActionRow::new(); set_use_markup(false), set_title("Folder"), set_subtitle("None chosen"), set_activatable_widget(Some(&choose)), add_prefix(&icon), add_suffix(&choose) };
            let loc = set! { adw::PreferencesGroup::new(); set_title("Location"), set_description(Some("The files are created in this folder, which should be empty.")), add(&folder_row) };
            let error = set! { lbl("", &["error"]); set_visible(false) };
            let page = set! { gtk::Box::new(gtk::Orientation::Vertical, 18); set_margin_top(12), set_margin_bottom(24), set_margin_start(18), set_margin_end(18), append(&tpl_sec), append(&loc), append(&error) };
            let sc = set! { gtk::ScrolledWindow::new(); set_hscrollbar_policy(gtk::PolicyType::Never), set_propagate_natural_height(true), set_child(Some(&page)) };
            let create_button = set! { gtk::Button::with_mnemonic("C_reate"); set_sensitive(false), add_css_class("suggested-action") };
            let busy_spinner = set! { adw::Spinner::new(); set_visible(false), set_valign(gtk::Align::Center) };
            let header = set! { adw::HeaderBar::new(); pack_end(&create_button), pack_end(&busy_spinner) };
            let tb = set! { adw::ToolbarView::new(); add_top_bar(&header), set_content(Some(&sc)) };
            let dialog = set! { adw::Dialog::new(); set_title("New Document from Template"), set_content_width(480), set_content_height(660), set_child(Some(&tb)), set_default_widget(Some(&create_button)) };
            let this = Rc::new(Self { state: Rc::downgrade(state), dialog, checks, selected: Cell::new(0), files_preview, folder: RefCell::new(None), folder_row, create_button, busy_spinner, error, busy: Cell::new(false) });
            for (i, chk) in this.checks.iter().enumerate() {
                chk.connect_toggled(weak_cb!(&this, |d, c| if c.is_active() { d.selected.set(i); d.files_preview.set_label(&files_preview_text(&TEMPLATES[i])); d.show_error(None); }));
            }
            choose.connect_clicked(weak_cb!(&this, |d, _b| { glib::spawn_future_local(async move { d.choose_folder().await }); }));
            this.create_button.connect_clicked(weak_cb!(&this, |d, _b| d.create()));
            this
        }
    }

    compact! {
        pub fn selected(&self) -> &'static Template { &TEMPLATES[self.selected.get()] }
        pub fn select(&self, id: &str) -> bool { TEMPLATES.iter().position(|t| t.id == id).is_some_and(|i| { self.checks[i].set_active(true); true }) }
        pub fn folder(&self) -> Option<PathBuf> { self.folder.borrow().clone() }
        pub fn set_folder(&self, dir: &Path) { self.folder.replace(Some(dir.to_path_buf())); self.folder_row.set_subtitle(&dir.display().to_string()); self.create_button.set_sensitive(!self.busy.get()); self.show_error(None); }
        pub fn error_text(&self) -> Option<String> { self.error.is_visible().then(|| self.error.label().to_string()) }
        fn show_error(&self, msg: Option<&str>) { self.error.set_visible(msg.is_some()); self.error.set_label(msg.unwrap_or("")); }
    }

    async fn choose_folder(self: Rc<Self>) {
        compact! {
            let Some(state) = self.state.upgrade() else { return };
            let init = self.folder().unwrap_or_else(|| state.workspace.root().path().to_path_buf());
            let fd = set! { gtk::FileDialog::new(); set_title("Folder for the New Document"), set_modal(true), set_initial_folder(Some(&gio::File::for_path(init))) };
            let Ok(folder) = fd.select_folder_future(Some(&state.window)).await else { return };
            match folder.path() { Some(p) => self.set_folder(&p), None => self.show_error(Some("Choose a local folder")) }
        }
    }

    pub fn create(self: &Rc<Self>) {
        compact! {
            let Some(dir) = self.folder() else { self.show_error(Some("Choose a folder first")); return; };
            if self.busy.replace(true) { return; }
            self.create_button.set_sensitive(false);
            self.busy_spinner.set_visible(true);
            let (this, tpl) = (self.clone(), self.selected());
            glib::spawn_future_local(async move {
                let res = gio::spawn_blocking(move || create(tpl, &dir)).await.unwrap_or_else(|_| Err("Creating the files failed".into()));
                this.busy.set(false);
                this.busy_spinner.set_visible(false);
                this.create_button.set_sensitive(this.folder.borrow().is_some());
                let Some(state) = this.state.upgrade() else { return };
                match res {
                    Ok(main) => {
                        this.dialog.close();
                        if !state.opens_inside_root(&main) {
                            match launch(&main) {
                                Ok(()) => { state.toast(&format!("{} opens in a new window", main.display())); return; }
                                Err(e) => state.toast(&e),
                            }
                        }
                        if state.workspace.is_empty() && !state.is_root_pinned() && let Some(d) = main.parent() && let Ok(root) = lemma_core::ProjectRoot::new(d) {
                            state.switch_project_root(root);
                        }
                        if let Err(e) = state.open_file(&main).await { state.toast(&e); }
                    }
                    Err(e) => this.show_error(Some(&e)),
                }
            });
        }
    }
}

pub async fn run_demo(state: Rc<WindowState>) -> Result<(), String> {
    compact! {
        show(&state);
        let d = dialog(&state).ok_or("the template dialog did not open")?;
        d.select("thesis");
        let folder = state.active_editor().and_then(|e| e.document().path().parent().map(|p| p.join("thesis"))).unwrap_or_else(|| state.workspace.root().path().join("thesis"));
        d.set_folder(&folder);
        crate::testmode::wait_for_frames(&state.window, 2).await;
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectFacts {
    pub main: Option<PathBuf>,
    pub class: Option<String>,
    pub engine: Option<Engine>,
    pub bibliography: Option<String>,
    pub bibliography_style: Option<String>,
    pub bib_files: Vec<PathBuf>,
    pub macros: Vec<PathBuf>,
    pub preamble_macros: bool,
    pub theorems: Vec<String>,
    pub cleveref: bool,
    pub language: Option<String>,
}

pub fn infer(root: &Path) -> ProjectFacts {
    compact! {
        let walked = walk_project(root, &[root.join(".build")], 5000, 500);
        let (mut texts, mut facts) = (Vec::new(), ProjectFacts::default());
        for p in &walked.files {
            let ext = p.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
            let rel = p.strip_prefix(root).unwrap_or(p).to_path_buf();
            match ext.as_deref() {
                Some("bib") => facts.bib_files.push(rel),
                Some("tex" | "sty") if texts.len() < MAX_READ_FILES => {
                    if std::fs::metadata(p).is_ok_and(|m| m.len() <= MAX_READ_BYTES) && let Ok(t) = std::fs::read_to_string(p) { texts.push((rel, t)); }
                }
                _ => {}
            }
        }
        infer_from(root, &texts, facts)
    }
}

pub fn infer_from(
    root: &Path,
    texts: &[(PathBuf, String)],
    mut facts: ProjectFacts,
) -> ProjectFacts {
    compact! {
        let all: Vec<String> = texts.iter().map(|(_, t)| t.lines().map(lemma_core::strip_comment).collect::<Vec<_>>().join("\n")).collect();
        let main = texts.iter().zip(&all)
            .filter(|((p, _), b)| p.extension().is_some_and(|e| e == "tex") && b.contains("\\documentclass") && b.contains("\\begin{document}"))
            .min_by_key(|((p, _), _)| (p.file_name().is_none_or(|n| n != MAIN_FILE), p.components().count(), p.clone()));
        if let Some(((path, text), body)) = main {
            facts.main = Some(path.clone());
            facts.class = argument_of(body, "\\documentclass");
            let dir = root.join(path).parent().map(Path::to_path_buf);
            facts.engine = Some(lemma_build::detect_engine(text, dir.as_deref().unwrap_or(root)));
            facts.preamble_macros = macro_defs(body.split("\\begin{document}").next().unwrap_or("")) >= 3;
            facts.language = language(body);
        }
        let joined = all.join("\n");
        if crate::paste::uses_biblatex(&joined) {
            let bibtex = package_calls(&joined, "biblatex", false).into_iter().flatten().any(|o| matches!(o.replace(' ', "").as_str(), "backend=bibtex" | "backend=bibtex8"));
            facts.bibliography = Some(if bibtex { "biblatex with BibTeX" } else { "biblatex with Biber" }.into());
        } else if joined.contains("\\bibliography{") {
            facts.bibliography = Some("BibTeX".into());
            facts.bibliography_style = argument_of(&joined, "\\bibliographystyle");
        }
        facts.theorems = newtheorem_names(&joined);
        facts.cleveref = !package_calls(&joined, "cleveref", true).is_empty();
        facts.macros = texts.iter().zip(&all)
            .filter(|((p, _), b)| Some(p) != facts.main.as_ref() && macro_defs(b) >= 3 && !b.contains("\\section") && !b.contains("\\chapter"))
            .map(|((p, _), _)| p.clone()).collect();
        facts
    }
}

fn scan_cmd<'a>(mut text: &'a str, cmd: &str) -> impl Iterator<Item = &'a str> {
    let len = cmd.len();
    std::iter::from_fn(move || {
        while let Some(at) = text.find(cmd) {
            text = &text[at + len..];
            if !text.starts_with(|c: char| c.is_ascii_alphabetic()) {
                return Some(text.trim_start());
            }
        }
        None
    })
}

fn argument_of(text: &str, cmd: &str) -> Option<String> {
    let mut s = scan_cmd(text, cmd).next()?;
    if s.starts_with('[') {
        s = s[s.find(']')? + 1..].trim_start();
    }
    let s = s.strip_prefix('{')?;
    Some(s[..s.find('}')?].trim().to_owned())
}

fn package_calls(text: &str, pkg: &str, include_require: bool) -> Vec<Vec<String>> {
    compact! {
        let cmds: &[&str] = if include_require { &["\\usepackage", "\\RequirePackage"] } else { &["\\usepackage"] };
        let mut out = Vec::new();
        for cmd in cmds {
            for s in scan_cmd(text, cmd) {
                let (opts, after) = match s.strip_prefix('[') { Some(x) => match x.find(']') { Some(e) => (&x[..e], &x[e + 1..]), None => continue }, None => ("", s) };
                let Some(after) = after.trim_start().strip_prefix('{') else { continue };
                let Some(end) = after.find('}') else { continue };
                if after[..end].split(',').any(|p| p.trim() == pkg) {
                    out.push(opts.split(',').map(|o| o.trim().to_owned()).filter(|o| !o.is_empty()).collect());
                }
            }
        }
        out
    }
}

fn newtheorem_names(text: &str) -> Vec<String> {
    compact! {
        let mut out = Vec::new();
        for s in scan_cmd(text, "\\newtheorem") {
            let s = s.strip_prefix('*').map(str::trim_start).unwrap_or(s);
            let Some(after) = s.strip_prefix('{') else { continue };
            let Some(end) = after.find('}') else { continue };
            let n = after[..end].trim();
            if !n.is_empty() && !n.contains('\\') && !out.iter().any(|x: &String| x == n) { out.push(n.to_owned()); }
        }
        out
    }
}

fn macro_defs(text: &str) -> usize {
    [
        "\\newcommand",
        "\\renewcommand",
        "\\providecommand",
        "\\DeclareMathOperator",
        "\\NewDocumentCommand",
        "\\DeclarePairedDelimiter",
        "\\def\\",
    ]
    .iter()
    .map(|c| text.matches(c).count())
    .sum()
}

fn language(text: &str) -> Option<String> {
    compact! {
        const LANGS: &str = "english=English|british,UKenglish,en-GB=British English|\
    american,USenglish,en-US=American English|canadian=Canadian English|australian=Australian English|\
    german,ngerman,naustrian,austrian=German|nswissgerman,swissgerman=Swiss German|\
    french,francais,frenchb=French|italian=Italian|spanish=Spanish|\
    portuguese,portuges,brazil,brazilian=Portuguese|dutch=Dutch|russian=Russian|polish=Polish|\
    czech=Czech|swedish=Swedish|danish=Danish|norsk,norwegian,nynorsk=Norwegian|finnish=Finnish|\
    greek=Greek|japanese=Japanese|chinese=Chinese";
        let raw = argument_of(text, "\\setdefaultlanguage").or_else(|| argument_of(text, "\\setmainlanguage")).or_else(|| {
            let opts: Vec<String> = package_calls(text, "babel", false).into_iter().flatten().collect();
            opts.iter().find_map(|o| o.strip_prefix("main=").map(str::to_owned)).or_else(|| opts.iter().rev().find(|o| !o.contains('=')).cloned())
        })?;
        let k = raw.trim();
        if let Some(found) = LANGS.split('|').find_map(|e| { let (ks, n) = e.split_once('=')?; ks.split(',').any(|x| x == k).then(|| n.to_owned()) }) { return Some(found); }
        let mut cs = k.chars();
        Some(cs.next().map(|c| c.to_uppercase().chain(cs).collect()).unwrap_or_default())
    }
}

pub fn instructions_text(facts: &ProjectFacts) -> String {
    compact! {
        let code = |p: &Path| format!("`{}`", lemma_core::agent_path(p));
        let mut out = String::from(
            "# Project instructions\n\n\
             This is a LaTeX project edited in Lemma. The user reviews every change you make as \
             red/green hunks and accepts or rejects each one.\n\n## Editing\n\n\
             - Edit files only through Lemma's tools (`mcp__lemma__edit`, `mcp__lemma__write`), \
             never with Bash or other tools.\n\
             - `mcp__lemma__read_file` returns the live editor buffer, including unsaved changes.\n\
             - Keep each change focused; do not reformat or reflow text you are not changing.\n\
             - Do not re-apply changes the user rejected unless asked.\n\n## Build\n\n",
        );
        match (&facts.main, &facts.class) {
            (Some(m), Some(c)) => { let _ = writeln!(out, "- Main document: {} (class `{c}`).", code(m)); }
            (Some(m), None) => { let _ = writeln!(out, "- Main document: {}.", code(m)); }
            _ => out.push_str("- No main document was found yet.\n"),
        }
        if let Some(e) = facts.engine.map(|e| match e {
            Engine::PdfLatex => "- Engine: pdfLaTeX, run through latexmk.\n",
            Engine::LuaLatex => "- Engine: LuaLaTeX, run through latexmk.\n",
            Engine::XeLatex => "- Engine: XeLaTeX, run through latexmk.\n",
            Engine::Latexmkrc => "- Engine: as the project's latexmkrc sets it.\n",
        }) { out.push_str(e); }
        out.push_str("- Build with `mcp__lemma__compile` and read errors with `mcp__lemma__get_diagnostics`; do not run latexmk yourself.\n");
        if facts.bibliography.is_some() || !facts.bib_files.is_empty() {
            out.push_str("\n## Bibliography\n\n");
            if let Some(t) = &facts.bibliography {
                match &facts.bibliography_style {
                    Some(s) => { let _ = writeln!(out, "- {t}, style `{s}`."); }
                    None => { let _ = writeln!(out, "- {t}."); }
                }
            }
            if !facts.bib_files.is_empty() {
                let list = facts.bib_files.iter().map(|p| code(p)).collect::<Vec<_>>().join(", ");
                let _ = writeln!(out, "- Entries: {list}.");
            }
            out.push_str("- Cite only entries that exist there; never invent bibliographic data. Ask before adding an entry.\n");
        }
        if !facts.macros.is_empty() || facts.preamble_macros {
            out.push_str("\n## Macros\n\n");
            let mut places: Vec<String> = facts.macros.iter().map(|p| code(p)).collect();
            if facts.preamble_macros && let Some(m) = &facts.main { places.push(format!("the preamble of {}", code(m))); }
            let _ = writeln!(out, "- Macros are defined in {}. Use them instead of their expansion, and define new notation there rather than inline.", places.join(" and "));
        }
        if !facts.theorems.is_empty() || facts.cleveref {
            out.push_str("\n## Theorems and references\n\n");
            if !facts.theorems.is_empty() {
                let envs = facts.theorems.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ");
                let _ = writeln!(out, "- Theorem environments: {envs}. Use these environments rather than defining ad-hoc ones.");
            }
            if facts.cleveref { out.push_str("- Cross-references use `cleveref`: prefer `\\cref{...}` (and `\\Cref{...}` at the start of a sentence) over manual prefixes like `Theorem~\\ref{...}`.\n"); }
        }
        out.push_str("\n## Language\n\n");
        match &facts.language {
            Some(l) => { let _ = writeln!(out, "- The document is written in {l}. Keep its spelling and the terminology already used in the text."); }
            None => out.push_str("- Keep the spelling and the terminology already used in the text.\n"),
        }
        out
    }
}

pub async fn create_project_instructions(state: &Rc<WindowState>) -> Result<bool, String> {
    compact! {
        let root = state.workspace.root().path().to_path_buf();
        let path = root.join(INSTRUCTIONS_FILE);
        let target = path.clone();
        let created = gio::spawn_blocking(move || -> Result<bool, String> {
            if target.symlink_metadata().is_ok() { return Ok(false); }
            match write_new(&target, &instructions_text(&infer(&root))) {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
                Err(e) => Err(format!("Cannot write {}: {e}", target.display())),
            }
        }).await.unwrap_or_else(|_| Err("Creating CLAUDE.md failed".into()))?;
        state.open_file(&path).await?;
        if !created { state.toast("CLAUDE.md already exists; it was opened, not replaced"); }
        Ok(created)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            }
            out.push(p);
        }
        out
    }

    #[test]
    fn templates_and_atomic_create() {
        compact! {
            for t in TEMPLATES {
                let (_, m) = t.files.iter().find(|(f, _)| *f == MAIN_FILE).unwrap();
                assert!(m.contains("\\documentclass") && m.contains("\\begin{document}") && m.contains("\\end{document}"));
            }
            assert_eq!(TEMPLATES.iter().map(|t| t.id).collect::<Vec<_>>(), ["amsart", "article", "beamer", "thesis", "notes", "minimal"]);
            let ams = template("amsart").unwrap().files[0].1;
            assert!(ams.find("{hyperref}").unwrap() < ams.find("{cleveref}").unwrap());
            assert!(template("thesis").unwrap().files.iter().any(|(f, _)| f.starts_with("chapters/")) && template("thesis").unwrap().files[0].1.contains("{book}"));
            let notes = template("notes").unwrap().files[0].1;
            assert!(notes.contains("\\lecture") && notes.find("{hyperref}").unwrap() < notes.find("{cleveref}").unwrap());
            const BROKEN: Template = Template { id: "broken", title: "Broken", description: "", files: &[("main.tex", "main"), ("sub/a.tex", "a"), ("sub/a.tex/b.tex", "b")] };
            let base = tempfile::tempdir().unwrap();
            let list = |d: &Path| { let mut v: Vec<_> = walk(d).iter().map(|p| p.strip_prefix(d).unwrap().display().to_string()).collect(); v.sort(); v };
            assert!(create(&BROKEN, &base.path().join("new/project")).unwrap_err().starts_with("Cannot write ") && list(base.path()).is_empty());
            let dir = base.path().join("kept");
            std::fs::create_dir_all(dir.join("empty")).unwrap();
            std::fs::write(dir.join("notes.txt"), "mine").unwrap();
            let before = list(base.path());
            assert!(create(&BROKEN, &dir).is_err() && list(base.path()) == before && std::fs::read_to_string(dir.join("notes.txt")).unwrap() == "mine");
            let main = create(template("thesis").unwrap(), &dir).unwrap();
            assert!(main.is_file() && dir.join("chapters/introduction.tex").is_file());
        }
    }

    #[test]
    fn preamble_inference_and_instructions() {
        compact! {
            let text = "\\documentclass[11pt]{amsart}\n\\usepackage[british, main=ngerman]{babel}\n\\usepackage[backend=bibtex,style=alphabetic]{biblatex}\n\\bibliographystyle{amsalpha}\n";
            assert_eq!(argument_of(text, "\\documentclass").as_deref(), Some("amsart"));
            assert_eq!(argument_of(text, "\\bibliographystyle").as_deref(), Some("amsalpha"));
            assert_eq!(argument_of(text, "\\bibliography"), None);
            assert_eq!(package_calls(text, "biblatex", false).into_iter().flatten().collect::<Vec<_>>(), ["backend=bibtex", "style=alphabetic"]);
            for (src, exp) in [(text, Some("German")), ("\\usepackage[french,english]{babel}", Some("English")), ("\\usepackage{polyglossia}\\setdefaultlanguage{british}", Some("British English")), ("\\usepackage[klingon]{babel}", Some("Klingon")), ("\\usepackage{amsmath}", None)] {
                assert_eq!(language(src).as_deref(), exp);
            }
            let facts = ProjectFacts { main: Some(Path::new("src").join("paper.tex")), bib_files: vec![Path::new("lit").join("refs.bib")], macros: vec![Path::new("tex").join("macros").join("notation.tex")], ..ProjectFacts::default() };
            let txt = instructions_text(&facts);
            assert!(["`src/paper.tex`", "`lit/refs.bib`", "`tex/macros/notation.tex`"].iter().all(|n| txt.contains(n)) && !txt.contains('\\'));
            let tex = "\\documentclass[11pt]{amsart}\n\\usepackage[hidelinks]{hyperref}\n\\usepackage[capitalize]{cleveref}\n\
                       \\newtheoremstyle{plain}{3pt}{3pt}{}{}{\\bfseries}{.}{.5em}{}\n\\newtheorem{theorem}{Theorem}[section]\n\
                       \\newtheorem{lemma}[theorem]{Lemma}\n\\newtheorem*{claim}{Claim}\n\\newtheorem{theorem}{Duplicate}\n\
                       % \\newtheorem{commented}{Commented}\n\\begin{document}\n\\end{document}\n";
            let facts = infer_from(Path::new("/tmp"), &[(PathBuf::from("main.tex"), tex.into())], ProjectFacts::default());
            assert_eq!(facts.theorems, ["theorem", "lemma", "claim"]);
            assert!(facts.cleveref && !package_calls("\\RequirePackage{amsmath, cleveref}", "cleveref", true).is_empty() && package_calls("\\usepackage{amsmath}", "cleveref", true).is_empty());
            let txt = instructions_text(&facts);
            assert!(txt.contains("## Theorems and references") && txt.contains("`theorem`, `lemma`, `claim`") && txt.contains("`\\cref{...}`"));
        }
    }
}
