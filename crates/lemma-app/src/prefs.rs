//! The Preferences dialog (`win.preferences`, Ctrl+,).

use crate::{hooks::HookId, settings::ConfigFile, weak_cb, window::WindowState};
use adw::prelude::*;
use lemma_config::{Config, ConfigValue};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::Path;
use std::rc::{Rc, Weak};
use std::time::Duration;

pub const NUMBER_DEBOUNCE: Duration = Duration::from_millis(400);

#[derive(Clone, Copy)]
pub enum Kind {
    Bool(fn(&Config) -> bool),
    Number {
        get: fn(&Config) -> i64,
        min: i64,
        max: i64,
        step: i64,
    },
    Choice {
        get: fn(&Config) -> &'static str,
        options: &'static [(&'static str, &'static str)],
    },
    Font,
    Language,
}

#[derive(Clone, Copy)]
pub struct Setting {
    pub section: &'static str,
    pub key: &'static str,
    pub title: &'static str,
    pub subtitle: &'static str,
    pub kind: Kind,
}
pub struct Group {
    pub title: &'static str,
    pub settings: &'static [Setting],
}
pub struct Page {
    pub title: &'static str,
    pub icon: &'static str,
    pub groups: &'static [Group],
}

macro_rules! set { ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let __w = $w; $(__w.$m($($a),*);)* __w }}; }
macro_rules! pairs { ($($k:literal => $v:literal),* $(,)?) => { &[$(($k, $v)),*] }; }
macro_rules! compact { ($($it:tt)*) => { $($it)* }; }

const BUILD_COMPILERS: &[(&str, &str)] = pairs! { "auto" => "Automatic (rsT if installed)", "rstex" => "rsT (rstex)", "latexmk" => "latexmk" };
const AUTOSAVE: &[(&str, &str)] = pairs! { "off" => "Off", "focus" => "When the Window Loses Focus", "idle" => "Two Seconds After a Change" };
const AGENT_BACKENDS: &[(&str, &str)] = pairs! {
    "claude" => "Claude Code", "api" => "Anthropic API", "pi" => "Pi", "codex" => "Codex",
    "grok" => "Grok Build", "gemini" => "Gemini CLI", "opencode" => "OpenCode",
    "copilot" => "GitHub Copilot", "custom" => "Custom Agent",
};

macro_rules! pages {
    (@i font $s:ident.$k:ident : $t:literal) => { Setting { section: stringify!($s), key: stringify!($k), title: $t, subtitle: "", kind: Kind::Font } };
    (@i lang $s:ident.$k:ident : $t:literal) => { Setting { section: stringify!($s), key: stringify!($k), title: $t, subtitle: "", kind: Kind::Language } };
    (@i sw $s:ident.$k:ident : $t:literal, $u:literal) => { Setting { section: stringify!($s), key: stringify!($k), title: $t, subtitle: $u, kind: Kind::Bool(|c| c.$s.$k) } };
    (@i num $s:ident.$k:ident ($a:expr, $b:expr, $d:expr) : $t:literal, $u:literal) => { Setting { section: stringify!($s), key: stringify!($k), title: $t, subtitle: $u, kind: Kind::Number { get: |c| i64::from(c.$s.$k), min: $a, max: $b, step: $d } } };
    (@i ch $s:ident.$k:ident ($o:ident) : $t:literal, $u:literal) => { Setting { section: stringify!($s), key: stringify!($k), title: $t, subtitle: $u, kind: Kind::Choice { get: |c| c.$s.$k.as_str(), options: $o } } };
    (@grp $out:tt;) => { $out };
    (@grp [$($acc:expr,)*]; $kind:ident $s:ident.$k:ident $(($($arg:tt)*))? : $t:literal $(, $u:literal)?; $($rest:tt)*) => {
        pages!(@grp [$($acc,)* pages!(@i $kind $s.$k $(($($arg)*))? : $t $(, $u)?),]; $($rest)*)
    };
    ($(page $pt:literal, $ic:literal { $(group $gt:literal { $($items:tt)* })* })*) => {
        pub const PAGES: &[Page] = &[$(Page { title: $pt, icon: $ic, groups: &[$(Group { title: $gt, settings: &pages!(@grp []; $($items)*) }),*] }),*];
    };
}

pages! {
    page "Editor", "document-edit-symbolic" {
        group "Text" {
            font editor.font : "Font";
            sw editor.wrap : "Wrap Long Lines", "Soft-wrap lines at the edge of the editor";
            num editor.line_spacing (0, 12, 1) : "Line Spacing", "Extra pixels between wrapped and paragraph lines";
            sw editor.show_right_margin : "Show Right Margin", "Draw a vertical guide line at the margin column";
            num editor.right_margin_position (40, 160, 5) : "Right Margin Column", "Column for the right-margin guide";
            num editor.math_tint (0, 30, 2) : "Math Highlight Tint", "Subtle background tint strength for math regions";
            sw editor.equation_numbers : "Equation Numbers", "Show (3.2) after each label, from the last build";
            sw git.gutter : "Git Changes", "Mark the lines changed since the last commit";
            sw status.word_count : "Word Count", "The document's words in the status bar (texcount)";
        }
        group "Saving" {
            ch editor.autosave (AUTOSAVE) : "Save Automatically", "Save modified documents without pressing Ctrl+S";
            sw editor.recovery : "Recover Unsaved Changes", "Keep a copy of unsaved text, offered again after a crash";
            sw session.restore : "Restore Sessions", "Reopen a project's tabs, and the last file when started without one";
        }
        group "Keyboard" { sw editor.vim : "Vim Mode", "Vim keys in the editor; Ctrl+Alt+V switches them for one window"; }
        group "Typing" {
            sw typing.autopair : "Close Brackets", "Type braces, brackets and parentheses in pairs";
            sw typing.smart_dollar : "Smart Dollar Signs", "$ pairs in text and steps over a closing $";
            sw typing.auto_end : "Close Environments", "Add \\end{…} when a \\begin{…} is complete";
            sw typing.item_on_enter : "Continue Lists", "Enter in a list starts the next \\item";
            sw typing.autosnippets : "Automatic Snippets", "Expand snippets such as ff → \\frac{}{} while typing";
            sw typing.replacements : "Typing Replacements", "... typed in text becomes \\dots";
            sw completion.auto : "Complete Words While Typing", "Commands, references and citations always complete";
        }
        group "Spelling" {
            sw spell.enabled : "Check Spelling", "Underline misspelled words in LaTeX text";
            lang spell.language : "Language";
        }
    }
    page "Preview", "x-office-document-symbolic" {
        group "Build" {
            ch build.compiler (BUILD_COMPILERS) : "Compiler", "pdfLaTeX compiler driver (LuaLaTeX, XeLaTeX and latexmkrc always use latexmk)";
            sw build.on_save : "Build on Save", "Compile the document automatically whenever you save";
            sw build.on_agent_turn_end : "Build After Agent Turns", "When a turn of the agent changed files";
            sw build.fast_preamble : "Precompile the Preamble", "Faster builds: packages load once, until the preamble changes";
            sw build.copy_pdf : "PDF Next to the Main Document", "Copy each new PDF out of the hidden .build folder";
            sw lint.chktex : "Check with chktex", "Its warnings in the Problems page after each save";
        }
        group "PDF" {
            sw pdf.dark_invert : "Dark Pages", "Invert the pages while the style is dark";
            sw pdf.follow_cursor : "Follow the Cursor", "Show the cursor's line in the PDF while typing";
            sw pdf.thumbnails : "Thumbnails and Bookmarks", "The strip at the left of the preview";
        }
        group "Hovers" {
            sw editor.hover : "Hover Popovers", "References, citations and macros under the pointer";
            sw preview.math_hover : "Math Preview", "Render the formula under the pointer";
            sw preview.live : "Live Math Preview", "While typing inside math, show the rendered formula below it";
            num preview.delay_ms (0, 2000, 50) : "Hover Delay", "Milliseconds before a popover appears";
        }
        group "Outline" { sw outline.follow_cursor : "Follow the Cursor", "Select the section the cursor is in"; }
    }
    page "Agent & History", "document-open-recent-symbolic" {
        group "Agent" {
            ch agent.backend (AGENT_BACKENDS) : "Default Backend", "Agent backend used when opening the agent pane";
            num agent.idle_stop_min (0, 240, 5) : "Stop Idle Agent After", "Minutes before stopping an idle ACP agent (0 to keep running)";
            sw agent.notify_on_turn_end : "Notify When a Turn Ends", "A desktop notification while Lemma is in the background";
        }
        group "Local History" {
            sw history.enabled : "Keep Local History", "Snapshots of your files on save and before every agent turn";
            num history.max_mib (10, 100_000, 10) : "Size Limit", "MiB per project; the oldest snapshots go first";
            num history.max_days (1, 3650, 1) : "Keep Snapshots For", "Days";
            num history.min_interval_s (0, 86_400, 10) : "Snapshot Interval", "Seconds between two snapshots of a file on save";
        }
    }
}

type IdList = Rc<RefCell<Vec<String>>>;
type PendingKey = (&'static str, &'static str);
pub type OpenHookFn = dyn Fn(&Path);

#[derive(Clone)]
enum Control {
    Switch(adw::SwitchRow),
    Spin(adw::SpinRow),
    Choice(adw::ComboRow),
    Font(gtk::FontDialogButton),
    Language(adw::ComboRow, IdList),
}

#[derive(Default)]
struct Inner {
    controls: Vec<(&'static Setting, Control)>,
    color_style: Option<adw::ComboRow>,
    schemes: Vec<(&'static str, adw::ComboRow, IdList)>,
    pending: HashMap<PendingKey, (glib::SourceId, i64)>,
    hook: Option<HookId>,
    style_handler: Option<glib::SignalHandlerId>,
}

struct Prefs {
    dialog: adw::PreferencesDialog,
    state: Weak<WindowState>,
    syncing: Cell<bool>,
    inner: RefCell<Inner>,
}

thread_local! {
    static OPEN: RefCell<Vec<(glib::WeakRef<adw::ApplicationWindow>, Rc<Prefs>)>> = const { RefCell::new(Vec::new()) };
    static OPEN_HOOK: RefCell<Option<Rc<OpenHookFn>>> = const { RefCell::new(None) };
}

compact! {
    pub fn settings() -> impl Iterator<Item = &'static Setting> { PAGES.iter().flat_map(|p| p.groups).flat_map(|g| g.settings) }
    pub fn is_writable(state: &WindowState) -> bool { state.config_file().is_some_and(|p| crate::window::writable_config_target(&p).is_ok()) }
    pub fn set_open_hook(hook: Option<Box<OpenHookFn>>) { OPEN_HOOK.with_borrow_mut(|h| *h = hook.map(Rc::from)); }
    pub fn dialog(state: &WindowState) -> Option<adw::PreferencesDialog> { current(state).map(|p| p.dialog.clone()) }
    pub fn flush(state: &WindowState) { if let Some(p) = current(state) { p.flush(); } }
    pub fn open_file(state: &Rc<WindowState>) { open_config_file(state); }
    fn current(state: &WindowState) -> Option<Rc<Prefs>> { OPEN.with_borrow_mut(|o| { o.retain(|(w, _)| w.upgrade().is_some()); o.iter().find(|(w, _)| w.upgrade().as_ref() == Some(&state.window)).map(|(_, p)| p.clone()) }) }
    fn titled<R: ActionRowExt + PreferencesRowExt>(row: R, t: &str, s: &str) -> R { row.set_title(t); row.set_use_underline(false); if !s.is_empty() { row.set_subtitle(s); } row }
    fn scheme_idx(s: adw::ColorScheme) -> u32 { match s { adw::ColorScheme::ForceLight | adw::ColorScheme::PreferLight => 1, adw::ColorScheme::ForceDark | adw::ColorScheme::PreferDark => 2, _ => 0 } }
    fn ctrl(s: &WindowState, sec: &str, key: &str) -> Option<Control> { current(s)?.inner.borrow().controls.iter().find(|(x, _)| (x.section, x.key) == (sec, key)).map(|(_, c)| c.clone()) }
    fn choice_opts(sec: &str, key: &str) -> Option<&'static [(&'static str, &'static str)]> { settings().find_map(|s| match s.kind { Kind::Choice { options, .. } if (s.section, s.key) == (sec, key) => Some(options), _ => None }) }
}

fn trailing_comment(line: &str) -> Option<&str> {
    let (mut q, mut esc) = (None, false);
    for (i, c) in line.char_indices() {
        match q {
            Some('"') if esc => esc = false,
            Some('"') if c == '\\' => esc = true,
            Some(k) if c == k => q = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => q = Some(c),
            None if c == '#' => return Some(&line[line[..i].trim_end().len()..]),
            None => {}
        }
    }
    None
}

pub fn set_keeping_comments(
    text: &str,
    section: &str,
    key: &str,
    value: ConfigValue<'_>,
) -> Result<String, String> {
    compact! {
        let new = lemma_config::set_value(text, section, key, value)?;
        let (ol, nl): (Vec<_>, Vec<_>) = (text.lines().collect(), new.lines().collect());
        if ol.len() != nl.len() { return Ok(new); }
        let chg: Vec<usize> = (0..ol.len()).filter(|&i| ol[i] != nl[i]).collect();
        let [i] = chg[..] else { return Ok(new) };
        let ind = &ol[i][..ol[i].len() - ol[i].trim_start().len()];
        let cmt = trailing_comment(ol[i]).unwrap_or("");
        if ind.is_empty() && cmt.is_empty() { return Ok(new); }
        let mut lines: Vec<String> = nl.iter().map(|&l| l.to_owned()).collect();
        lines[i] = format!("{ind}{}{cmt}", nl[i]);
        let eol = if new.contains("\r\n") { "\r\n" } else { "\n" };
        let kept = format!("{}{eol}", lines.join(eol));
        match (lemma_config::parse(&kept), lemma_config::parse(&new)) { (Ok(a), Ok(b)) if a == b => Ok(kept), _ => Ok(new) }
    }
}

pub fn show(state: &Rc<WindowState>) {
    compact! {
        if current(state).is_some() { return; }
        let dialog = set! { adw::PreferencesDialog::new(); set_title("Preferences"), set_search_enabled(true) };
        let prefs = Rc::new(Prefs { dialog, state: Rc::downgrade(state), syncing: Cell::new(false), inner: RefCell::default() });
        prefs.build(state);
        OPEN.with_borrow_mut(|o| o.push((state.window.downgrade(), prefs.clone())));
        let weak = Rc::downgrade(&prefs);
        let hk = state.connect_config_changed(move |_, f| {
            if f == ConfigFile::Config && let Some(p) = weak.upgrade() { p.sync(); }
        });
        prefs.inner.borrow_mut().hook = Some(hk);
        prefs.dialog.connect_closed(weak_cb!(&prefs, |p, _d| p.closed()));
        prefs.dialog.present(Some(&state.window));
    }
}

fn sync_list(
    row: &adw::ComboRow,
    ids: &IdList,
    wanted: &str,
    fetch: fn() -> Vec<(String, String)>,
) {
    compact! {
        let pos = ids.borrow().iter().position(|id| id == wanted);
        if let Some(i) = pos {
            if row.selected() as usize != i { row.set_selected(i as u32); }
            return;
        }
        let mut entries = fetch();
        entries.dedup_by(|a, b| a.1 == b.1);
        if !wanted.is_empty() && !entries.iter().any(|(_, id)| id == wanted) {
            entries.push((format!("{wanted} (not installed)"), wanted.to_owned()));
        }
        let refs: Vec<&str> = entries.iter().map(|(l, _)| l.as_str()).collect();
        row.set_model(Some(&gtk::StringList::new(&refs)));
        ids.replace(entries.into_iter().map(|(_, id)| id).collect());
        let pos = ids.borrow().iter().position(|id| id == wanted);
        if let Some(i) = pos { row.set_selected(i as u32); }
    }
}

fn fetch_schemes() -> Vec<(String, String)> {
    compact! {
        let mgr = sourceview5::StyleSchemeManager::default();
        let mut v: Vec<_> = mgr.scheme_ids().into_iter().map(|id| {
            let id = id.to_string();
            let n = mgr.scheme(&id).map(|s| s.name().to_string()).filter(|n| !n.is_empty()).unwrap_or_else(|| id.clone());
            let l = if n.eq_ignore_ascii_case(&id) { n.clone() } else { format!("{n} ({id})") };
            (n.to_lowercase(), l, id)
        }).collect();
        v.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
        v.into_iter().map(|(_, l, id)| (l, id)).collect()
    }
}

fn fetch_languages() -> Vec<(String, String)> {
    compact! {
        let m = libspelling::Provider::default().list_languages();
        let mut v: Vec<_> = (0..m.n_items())
            .filter_map(|i| m.item(i).and_downcast::<libspelling::Language>())
            .filter_map(|l| {
                let c = l.code()?.to_string();
                let n = l.name().map_or_else(|| c.clone(), |x| x.to_string());
                let lbl = if n.contains(&c) { n.clone() } else { format!("{n} ({c})") };
                Some((n, lbl, c))
            }).collect();
        v.sort();
        v.into_iter().map(|(_, l, c)| (l, c)).collect()
    }
}

impl Prefs {
    fn dyn_combo(
        self: &Rc<Self>,
        sec: &'static str,
        key: &'static str,
        title: &'static str,
        sens: bool,
        wanted: &str,
        fetch: fn() -> Vec<(String, String)>,
    ) -> (adw::ComboRow, IdList) {
        compact! {
            let ids: IdList = Rc::default();
            let expr = gtk::PropertyExpression::new(gtk::StringObject::static_type(), None::<&gtk::Expression>, "string");
            let row = set! { adw::ComboRow::new(); set_title(title), set_enable_search(true), set_expression(Some(expr)), set_use_subtitle(true), set_sensitive(sens) };
            sync_list(&row, &ids, wanted, fetch);
            let list = ids.clone();
            row.connect_selected_notify(weak_cb!(self, |p, r| {
                let id = list.borrow().get(r.selected() as usize).cloned();
                if let Some(id) = id { p.write_key(sec, key, title, ConfigValue::Str(&id)); }
            }));
            (row, ids)
        }
    }

    fn build(self: &Rc<Self>, state: &Rc<WindowState>) {
        compact! {
            let wr = is_writable(state);
            for (n, page) in PAGES.iter().enumerate() {
                let p = set! { adw::PreferencesPage::new(); set_title(page.title), set_icon_name(Some(page.icon)) };
                if n == 0 { p.add(&self.appearance_group(state, wr)); }
                for group in page.groups {
                    let g = set! { adw::PreferencesGroup::new(); set_title(group.title), set_sensitive(wr) };
                    for s in group.settings {
                        let (row, ctrl) = self.control(state, s);
                        g.add(&row);
                        self.inner.borrow_mut().controls.push((s, ctrl));
                    }
                    p.add(&g);
                }
                if n == 0 { p.add(&self.file_group(state, wr)); }
                self.dialog.add(&p);
            }
            self.sync();
        }
    }

    fn control(
        self: &Rc<Self>,
        state: &Rc<WindowState>,
        s: &'static Setting,
    ) -> (gtk::Widget, Control) {
        compact! {
            match s.kind {
                Kind::Bool(_) => {
                    let r = titled(adw::SwitchRow::new(), s.title, s.subtitle);
                    r.connect_active_notify(weak_cb!(self, |p, r| p.write_key(s.section, s.key, s.title, ConfigValue::Bool(r.is_active()))));
                    (r.clone().upcast(), Control::Switch(r))
                }
                Kind::Number { min, max, step, .. } => {
                    let r = set! { titled(adw::SpinRow::with_range(min as f64, max as f64, step as f64), s.title, s.subtitle); set_digits(0), set_numeric(true) };
                    r.connect_value_notify(weak_cb!(self, |p, r| p.write_later(s, r.value().round() as i64)));
                    (r.clone().upcast(), Control::Spin(r))
                }
                Kind::Choice { options, .. } => {
                    let lbls: Vec<&str> = options.iter().map(|(_, l)| *l).collect();
                    let r = set! { titled(adw::ComboRow::new(), s.title, s.subtitle); set_model(Some(&gtk::StringList::new(&lbls))) };
                    r.connect_selected_notify(weak_cb!(self, |p, r| if let Some((v, _)) = options.get(r.selected() as usize) { p.write_key(s.section, s.key, s.title, ConfigValue::Str(v)); }));
                    (r.clone().upcast(), Control::Choice(r))
                }
                Kind::Font => {
                    let flt = gtk::CustomFilter::new(|it| {
                        it.downcast_ref::<pango::FontFamily>().cloned()
                            .or_else(|| it.downcast_ref::<pango::FontFace>().map(pango::FontFace::family))
                            .is_none_or(|f| f.is_monospace())
                    });
                    let d = set! { gtk::FontDialog::new(); set_title("Editor Font"), set_modal(true), set_filter(Some(&flt)) };
                    let btn = set! { gtk::FontDialogButton::new(Some(d)); set_level(gtk::FontLevel::Font), set_use_font(true), set_use_size(false), set_valign(gtk::Align::Center) };
                    let r = set! { titled(adw::ActionRow::new(), s.title, "Monospaced fonts"); set_activatable_widget(Some(&btn)), add_suffix(&btn) };
                    btn.connect_font_desc_notify(weak_cb!(self, |p, b| if let Some(d) = b.font_desc() { p.write_key(s.section, s.key, s.title, ConfigValue::Str(&d.to_string())); }));
                    (r.upcast(), Control::Font(btn))
                }
                Kind::Language => {
                    let (r, cs) = self.dyn_combo(s.section, s.key, s.title, true, &state.config.spell.language, fetch_languages);
                    (r.clone().upcast(), Control::Language(r, cs))
                }
            }
        }
    }

    fn appearance_group(
        self: &Rc<Self>,
        state: &Rc<WindowState>,
        wr: bool,
    ) -> adw::PreferencesGroup {
        compact! {
            let g = set! { adw::PreferencesGroup::new(); set_title("Appearance") };
            let mgr = adw::StyleManager::default();
            let sr = set! { titled(adw::ComboRow::new(), "Color Style", "Switch between light and dark appearance"); set_model(Some(&gtk::StringList::new(&["Follow System", "Light", "Dark"]))), set_selected(scheme_idx(mgr.color_scheme())) };
            sr.connect_selected_notify(weak_cb!(self, |p, r| if !p.syncing.get() {
                let sc = [adw::ColorScheme::Default, adw::ColorScheme::ForceLight, adw::ColorScheme::ForceDark];
                adw::StyleManager::default().set_color_scheme(sc.get(r.selected() as usize).copied().unwrap_or(adw::ColorScheme::Default));
            }));
            let h = mgr.connect_color_scheme_notify(weak_cb!(self, |p, m| {
                let row = p.inner.borrow().color_style.clone();
                let idx = scheme_idx(m.color_scheme());
                if let Some(r) = row && r.selected() != idx {
                    let was = p.syncing.replace(true);
                    r.set_selected(idx);
                    p.syncing.set(was);
                }
            }));
            { let mut inner = self.inner.borrow_mut(); (inner.style_handler, inner.color_style) = (Some(h), Some(sr.clone())); }
            g.add(&sr);
            let ed = &state.config.editor;
            for (k, t, w) in [("scheme_light", "Light Color Scheme", ed.scheme_light.as_str()), ("scheme_dark", "Dark Color Scheme", ed.scheme_dark.as_str())] {
                let (r, ids) = self.dyn_combo("editor", k, t, wr, w, fetch_schemes);
                g.add(&r);
                self.inner.borrow_mut().schemes.push((k, r, ids));
            }
            g
        }
    }

    fn file_group(&self, state: &Rc<WindowState>, wr: bool) -> adw::PreferencesGroup {
        compact! {
            let g = set! { adw::PreferencesGroup::new(); set_title("Configuration File") };
            let path = state.config_file();
            let shown = match path.as_deref() {
                None => "No configuration file (no home directory)".into(),
                Some(p) if state.paths.is_some() => crate::fsutil::tilde_path(p),
                Some(p) => p.display().to_string(),
            };
            if !wr { g.set_description(Some("Lemma reads its settings from a place it cannot write, so they cannot be changed here")); }
            let name = path.as_deref().and_then(Path::file_name).map(|n| n.to_string_lossy());
            let btn = set! { gtk::Button::with_mnemonic("_Open"); set_valign(gtk::Align::Center), set_sensitive(wr && path.is_some()) };
            btn.update_property(&[gtk::accessible::Property::Label("Open the configuration file")]);
            let weak = self.state.clone();
            btn.connect_clicked(move |_| if let Some(s) = weak.upgrade() { open_config_file(&s); });
            let row = set! { adw::ActionRow::new(); set_title(&glib::markup_escape_text(name.as_deref().unwrap_or("config.toml"))), set_subtitle(&glib::markup_escape_text(&shown)), set_subtitle_selectable(true), add_suffix(&btn), set_activatable_widget(Some(&btn)) };
            g.add(&row);
            g
        }
    }

    fn sync(&self) {
        compact! {
            let Some(state) = self.state.upgrade() else { return };
            let cfg = state.config.get();
            let (ctrls, cs, schemes, pend) = {
                let i = self.inner.borrow();
                (i.controls.clone(), i.color_style.clone(), i.schemes.clone(), i.pending.keys().copied().collect::<Vec<_>>())
            };
            self.syncing.set(true);
            for (s, ctrl) in &ctrls {
                if pend.contains(&(s.section, s.key)) { continue; }
                match (s.kind, ctrl) {
                    (Kind::Bool(g), Control::Switch(r)) if r.is_active() != g(&cfg) => r.set_active(g(&cfg)),
                    (Kind::Number { get, .. }, Control::Spin(r)) if r.value() != get(&cfg) as f64 => r.set_value(get(&cfg) as f64),
                    (Kind::Choice { get, options }, Control::Choice(r)) => {
                        if let Some(i) = options.iter().position(|(v, _)| *v == get(&cfg)) && r.selected() as usize != i { r.set_selected(i as u32); }
                    }
                    (Kind::Font, Control::Font(b)) => {
                        let d = pango::FontDescription::from_string(&cfg.editor.font);
                        if b.font_desc().is_none_or(|x| x.to_string() != d.to_string()) { b.set_font_desc(&d); }
                    }
                    (Kind::Language, Control::Language(r, cs)) => sync_list(r, cs, &cfg.spell.language, fetch_languages),
                    _ => {}
                }
            }
            if let Some(r) = &cs {
                let idx = scheme_idx(adw::StyleManager::default().color_scheme());
                if r.selected() != idx { r.set_selected(idx); }
            }
            for (k, r, ids) in &schemes {
                let w = if *k == "scheme_light" { &cfg.editor.scheme_light } else { &cfg.editor.scheme_dark };
                sync_list(r, ids, w, fetch_schemes);
            }
            self.syncing.set(false);
        }
    }

    fn write_key(&self, sec: &str, key: &str, title: &str, val: ConfigValue<'_>) {
        compact! {
            if self.syncing.get() { return; }
            let Some(state) = self.state.upgrade() else { return };
            match state.edit_config_file(|t| set_keeping_comments(t, sec, key, val)) {
                Ok(()) => {
                    if (sec, key) == ("editor", "vim") && let ConfigValue::Bool(on) = val && state.vim_enabled() != on { state.set_vim_enabled(on); }
                }
                Err(e) => {
                    tracing::warn!("preferences: {sec}.{key}: {e}");
                    self.dialog.add_toast(set! { adw::Toast::new(&format!("Could not change “{title}”: {e}")); set_use_markup(false), set_timeout(8) });
                    self.sync();
                }
            }
        }
    }

    fn write_later(self: &Rc<Self>, s: &'static Setting, val: i64) {
        compact! {
            if self.syncing.get() { return; }
            let id = (s.section, s.key);
            let prev = self.inner.borrow_mut().pending.remove(&id);
            if let Some((t, _)) = prev { t.remove(); }
            let weak = Rc::downgrade(self);
            let timer = glib::timeout_add_local_once(NUMBER_DEBOUNCE, move || {
                let Some(p) = weak.upgrade() else { return };
                let entry = p.inner.borrow_mut().pending.remove(&id);
                if let Some((_, v)) = entry { p.write_key(s.section, s.key, s.title, ConfigValue::Int(v)); }
            });
            self.inner.borrow_mut().pending.insert(id, (timer, val));
        }
    }

    fn flush(&self) {
        compact! {
            let items: Vec<_> = self.inner.borrow_mut().pending.drain().map(|(k, (t, v))| { t.remove(); (k, v) }).collect();
            for ((sec, key), val) in items {
                if let Some(s) = settings().find(|s| (s.section, s.key) == (sec, key)) {
                    self.write_key(s.section, s.key, s.title, ConfigValue::Int(val));
                }
            }
        }
    }

    fn closed(&self) {
        compact! {
            self.flush();
            let (sh, hk) = { let mut i = self.inner.borrow_mut(); (i.style_handler.take(), i.hook.take()) };
            if let Some(h) = sh { adw::StyleManager::default().disconnect(h); }
            if let (Some(s), Some(h)) = (self.state.upgrade(), hk) { s.disconnect(h); }
            let d = self.dialog.clone();
            OPEN.with_borrow_mut(|o| o.retain(|(_, p)| p.dialog != d));
        }
    }
}

fn open_config_file(state: &Rc<WindowState>) {
    compact! {
        let Some(path) = state.config_file() else { return };
        if !path.exists() {
            let hdr = "# Lemma's settings. Every key is optional; Preferences (Ctrl+,) writes here.\n";
            if let Err(e) = path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| std::fs::write(&path, hdr)) {
                state.toast(&format!("Could not create {}: {e}", path.display()));
                return;
            }
        }
        if let Some(hook) = OPEN_HOOK.with_borrow(Clone::clone) { hook(&path); return; }
        if state.scripted { return; }
        let launcher = gtk::FileLauncher::new(Some(&gio::File::for_path(&path)));
        let state = state.clone();
        glib::spawn_future_local(async move {
            if let Err(e) = launcher.launch_future(Some(&state.window)).await && !e.matches(gtk::DialogError::Dismissed) {
                state.toast(&format!("Could not open {}: {e}", path.display()));
            }
        });
    }
}

macro_rules! ctrl_api {
    (set $f:ident ($($a:ident : $t:ty),*) -> $sec:expr, $key:expr, $pat:pat => $body:expr) => {
        pub fn $f(s: &WindowState $(, $a: $t)*) -> bool { let Some($pat) = ctrl(s, $sec, $key) else { return false }; $body }
    };
    (get $f:ident ($($a:ident : $t:ty),*) -> $ret:ty : $sec:expr, $key:expr, $pat:pat => $body:expr) => {
        pub fn $f(s: &WindowState $(, $a: $t)*) -> Option<$ret> { let $pat = ctrl(s, $sec, $key)? else { return None }; $body }
    };
}

ctrl_api! { set set_bool(sec: &str, k: &str, on: bool) -> sec, k, Control::Switch(r) => { r.set_active(on); true } }
ctrl_api! { set set_number(sec: &str, k: &str, v: i64) -> sec, k, Control::Spin(r) => { r.set_value(v as f64); true } }
ctrl_api! { set set_choice(sec: &str, k: &str, val: &str) -> sec, k, Control::Choice(r) => choice_opts(sec, k).and_then(|o| o.iter().position(|(v, _)| *v == val)).is_some_and(|i| { r.set_selected(i as u32); true }) }
ctrl_api! { set set_font(desc: &str) -> "editor", "font", Control::Font(b) => { b.set_font_desc(&pango::FontDescription::from_string(desc)); true } }
ctrl_api! { set set_language(code: &str) -> "spell", "language", Control::Language(r, cs) => { let pos = cs.borrow().iter().position(|c| c == code); pos.is_some_and(|i| { r.set_selected(i as u32); true }) } }
ctrl_api! { get choice_value(sec: &str, k: &str) -> &'static str : sec, k, Control::Choice(r) => choice_opts(sec, k)?.get(r.selected() as usize).map(|(v, _)| *v) }
ctrl_api! { get bool_value(sec: &str, k: &str) -> bool : sec, k, Control::Switch(r) => Some(r.is_active()) }
ctrl_api! { get number_value(sec: &str, k: &str) -> i64 : sec, k, Control::Spin(r) => Some(r.value().round() as i64) }
ctrl_api! { get font_value() -> String : "editor", "font", Control::Font(b) => b.font_desc().map(|d| d.to_string()) }
ctrl_api! { get language_value() -> (String, Vec<String>) : "spell", "language", Control::Language(r, cs) => { let c = cs.borrow().clone(); Some((c.get(r.selected() as usize)?.clone(), c)) } }

pub async fn run_demo(state: Rc<WindowState>) -> Result<(), String> {
    compact! {
        show(&state);
        let d = dialog(&state).ok_or("Preferences did not open")?;
        crate::testmode::wait_until(Duration::from_secs(5), "Preferences to be shown", || d.is_mapped() && d.height() > 0).await?;
        crate::testmode::wait_for_frames(&state.window, 1).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_and_all_settings() {
        compact! {
            for (l, e) in [("vim = false # mine", Some(" # mine")), ("a = \"x # y\"", None), ("a = 'x # y'  # c", Some("  # c")), ("a = \"q\\\" # \" #c", Some(" #c")), ("a = [\"#\", 'b']", None), ("a = 1", None)] { assert_eq!(trailing_comment(l), e); }
            let put = |t, s, k, v| set_keeping_comments(t, s, k, v).unwrap();
            let o = put("[editor]\r\n  vim = false  # modal\r\nwrap = true\r\n", "editor", "vim", ConfigValue::Bool(true));
            assert_eq!(o, "[editor]\r\n  vim = true  # modal\r\nwrap = true\r\n");
            let o = put(&o, "editor", "wrap", ConfigValue::Bool(false));
            assert_eq!(o, "[editor]\r\n  vim = true  # modal\r\nwrap = false\r\n");
            let o = put("# top\n[editor]\n  vim = false   # no vim\nfont = \"Mono 11\" # big\n", "editor", "vim", ConfigValue::Bool(true));
            assert_eq!(o, "# top\n[editor]\n  vim = true   # no vim\nfont = \"Mono 11\" # big\n");
            let o = put(&o, "editor", "font", ConfigValue::Str("A # B 12"));
            assert!(o.ends_with("font = \"A # B 12\" # big\n") && lemma_config::parse(&o).unwrap().editor.font == "A # B 12");
            let o = put(&o, "pdf", "thumbnails", ConfigValue::Bool(true));
            assert!(o.starts_with("# top\n[editor]\n  vim = true   # no vim\n") && o.ends_with("\n[pdf]\nthumbnails = true\n"));
            assert!(set_keeping_comments("[editor\n", "editor", "vim", ConfigValue::Bool(true)).is_err());

            let (def, mut seen) = (Config::default(), std::collections::HashSet::new());
            for s in settings() {
                assert!(seen.insert((s.section, s.key)));
                let val = match s.kind {
                    Kind::Bool(g) => ConfigValue::Bool(!g(&def)),
                    Kind::Number { get, min, max, .. } => { let v = get(&def); assert!((min..=max).contains(&v)); ConfigValue::Int(if v == max { min } else { v + 1 }) }
                    Kind::Choice { get, options } => {
                        let cur = get(&def);
                        assert!(options.iter().any(|(v, _)| *v == cur));
                        for &(v, l) in options { assert!(!l.is_empty()); assert_eq!(get(&lemma_config::parse(&put("", s.section, s.key, ConfigValue::Str(v))).unwrap()), v); }
                        ConfigValue::Str(options.iter().find(|(v, _)| *v != cur).unwrap().0)
                    }
                    Kind::Font => ConfigValue::Str("Mono 12"),
                    Kind::Language => ConfigValue::Str("de_DE"),
                };
                let cfg = lemma_config::parse(&put("", s.section, s.key, val)).unwrap();
                assert_ne!(cfg, def, "{}.{}", s.section, s.key);
                match s.kind {
                    Kind::Bool(g) => assert_eq!(g(&cfg), !g(&def)),
                    Kind::Number { get, .. } => assert_ne!(get(&cfg), get(&def)),
                    Kind::Choice { get, .. } => assert_ne!(get(&cfg), get(&def)),
                    Kind::Font | Kind::Language => {}
                }
            }
            assert!(PAGES.len() == 3 && seen.len() >= 33);
            let eq = |a: &[(&str, &str)], b: Vec<&str>| assert_eq!(a.iter().map(|(v, _)| *v).collect::<Vec<_>>(), b);
            eq(AUTOSAVE, lemma_config::Autosave::ALL.iter().map(|a| a.as_str()).collect());
            eq(AGENT_BACKENDS, lemma_config::AgentBackend::ALL.iter().map(|b| b.as_str()).collect());
        }
    }
}
