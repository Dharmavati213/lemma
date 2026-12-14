//! PDF controller: worker thread, document generations, SyncTeX, toolbar, tabs, and portal.

use super::pdf_view::{Fit, HighlightMap, PageRect, PdfView, Reveal};
use super::portal::{self, PinnedSpec, Portal};
use super::selection::Selection;
use super::sidebar::NoteRow;
use super::tabs::{PdfTabState, PdfTabs, PdfViewState};
use super::{
    act_btn, alert, bgra_texture, copy_text, detach, dialog_parent, fade_alpha, hbox,
    install_pdf_css, lbl, links, rgba, search, set_a11y, show_pane, sidebar, spinner, status_page,
    truncate_ellipsis, vbox, with,
};
use crate::app::{ShortcutGroup, describe_action, set_default_accels};
use crate::diagnostics_panel;
use crate::palette::{Picker, PickerRow, PickerSpec};
use crate::references;
use crate::references::annotations::{HighlightColor, PdfAnnotations};
use crate::references::history::PdfReadPlace;
use crate::ui::{Debouncer, add_action};
use crate::weak_cb;
use crate::window::WindowState;
use adw::prelude::*;
use gtk::gdk;
use lemma_build::PdfStamp;
use lemma_pdf::{
    DetectedRef, MathIndex, PageText, PdfCmd, PdfEvent, PdfHandle, PdfMetadata, SpreadMode,
    SyncBox, ThumbReq,
};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const FOLLOW_DELAY: Duration = Duration::from_millis(200);
const SOURCE_FLASH_TAG: &str = "lemma-synctex-flash";
const SOURCE_FLASH_HOLD: Duration = Duration::from_millis(150);
const SOURCE_FLASH_DURATION: Duration = Duration::from_millis(700);
const MAX_PENDING_FORWARDS: usize = 64;
const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);
const ACCELS: &[(&str, &[&str])] = &[
    ("win.sync-forward", &["<Control><Alt>j"]),
    ("win.pdf-invert", &["<Control><Shift>i"]),
];
const TOOLBAR_MENU: &str = "\
Fit _Width|win.pdf-fit-width|<Control>0;Fit _Page|win.pdf-fit-page;_Zoom to 100%|win.pdf-zoom-reset|<Control>1
Trim _Margins|win.pdf-trim-margins;_Two-Page Spread|win.pdf-two-page;First Page as _Cover|win.pdf-cover-page;_Follow Cursor|win.pdf-follow-cursor
Jump to _Theorem / Definition…|win.pdf-goto-theorem
Open _Reference PDF…|win.pdf-open-reference;Open in Separate _Window|win.pdf-detach;_Open in Another App|win.pdf-open-external;_Show in Files|win.pdf-show-in-folder";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handoff {
    Open,
    ShowInFolder,
}
impl Handoff {
    fn failure(self) -> &'static str {
        match self {
            Self::Open => "Could not open the PDF",
            Self::ShowInFolder => "Could not show the PDF in Files",
        }
    }
}

pub type LaunchHook = dyn Fn(Handoff, &Path) -> bool;
pub struct PdfController {
    pub(super) inner: Rc<Inner>,
}
struct PendingForward {
    file: PathBuf,
    line: u32,
    reveal: Option<Reveal>,
    pdf: Option<PathBuf>,
}
struct Toolbar {
    bar: gtk::Box,
    page: gtk::Entry,
    pages: gtk::Label,
    zoom: gtk::Label,
    search: gtk::ToggleButton,
    cached: Cell<(Option<u32>, Option<u32>, Option<i32>)>,
}

#[derive(Default)]
struct CtrlData {
    building: bool,
    pulse_timer: Option<glib::SourceId>,
    worker: Option<PdfHandle>,
    events: Option<async_channel::Sender<PdfEvent>>,
    last_gen: u64,
    pending_opens: Vec<(u64, PathBuf)>,
    requested: Option<(u64, PathBuf)>,
    requested_stamp: Option<PdfStamp>,
    shown: Option<(u64, PathBuf)>,
    dark_overrides: HashMap<PathBuf, bool>,
    dark_default: Option<bool>,
    forwards: VecDeque<PendingForward>,
    highlighted: Option<(PathBuf, u32, u32, PageRect)>,
    source_flash: Option<(glib::WeakRef<sourceview5::Buffer>, glib::SourceId)>,
    page_labels: (u64, Vec<String>),
    thumb_wants: Vec<ThumbReq>,
    math_index: Option<(u64, Arc<MathIndex>)>,
    metadata: Option<(u64, PdfMetadata)>,
    build_latest: Option<(PathBuf, Option<PdfStamp>)>,
    pending_restore: Option<(PathBuf, PdfViewState)>,
    switching_tab: bool,
}

pub(super) struct Inner {
    pub(super) state: Weak<WindowState>,
    view: PdfView,
    stack: gtk::Stack,
    placeholder: adw::StatusPage,
    toolbar: Toolbar,
    sync_buttons: gtk::Box,
    build_progress: gtk::ProgressBar,
    content: gtk::Box,
    tabs: OnceCell<Rc<PdfTabs>>,
    pub(super) portal: OnceCell<Rc<Portal>>,
    selection: OnceCell<Rc<Selection>>,
    pub(super) search: OnceCell<Rc<search::Search>>,
    pub(super) links: OnceCell<Rc<links::Links>>,
    pub(super) strip: OnceCell<Rc<sidebar::Strip>>,
    pub(super) annotations: RefCell<PdfAnnotations>,
    follow_debouncer: Debouncer,
    launch_hook: RefCell<Option<Box<LaunchHook>>>,
    d: RefCell<CtrlData>,
}

impl PdfController {
    methods! {
        pub fn open(&self, pdf: &Path) = self.inner.open(pdf, None);
        pub fn shows_requested(&self) -> bool = self.requested_generation().is_some_and(|g| Some(g) == self.generation());
        pub fn requested_generation(&self) -> Option<u64> = self.inner.d.borrow().requested.as_ref().map(|(g, _)| *g);
        pub fn requested_pdf(&self) -> Option<PathBuf> = self.inner.d.borrow().requested.as_ref().map(|(_, p)| p.clone());
        pub fn pdf(&self) -> Option<PathBuf> = self.inner.shown_path();
        pub fn generation(&self) -> Option<u64> = self.inner.shown_gen();
        pub fn view(&self) -> &PdfView = &self.inner.view;
        pub fn forward_search(&self, file: &Path, line: u32) = self.inner.forward(file, line, Some(Reveal::Always));
        pub fn is_dark(&self) -> bool = self.inner.view.is_dark();
        pub fn set_building(&self, b: bool) = self.inner.set_building(b);
        pub fn send(&self, cmd: PdfCmd) = self.inner.send(cmd);
        pub fn content(&self) -> &gtk::Box = &self.inner.content;
        pub fn toolbar(&self) -> &gtk::Box = &self.inner.toolbar.bar;
        pub fn sync_buttons(&self) -> &gtk::Box = &self.inner.sync_buttons;
        pub fn search_button(&self) -> &gtk::ToggleButton = &self.inner.toolbar.search;
        pub fn set_launch_hook(&self, hook: Option<Box<LaunchHook>>) = { self.inner.launch_hook.replace(hook); };
        pub fn open_reference(&self, path: &Path, bib_key: Option<String>) = self.inner.open_reference(path, bib_key);
        pub fn math_index(&self) -> Option<Arc<MathIndex>> = self.inner.current_math_index();
        pub fn wire_extras(&self) = self.inner.wire_extras();
        pub fn open_if_changed(&self, pdf: &Path, stamp: Option<PdfStamp>) -> bool = {
            let same = stamp.is_some() && self.inner.d.borrow().requested_stamp == stamp && self.requested_pdf().as_deref() == Some(pdf);
            if !same { self.inner.open(pdf, stamp); }
            !same
        };
        pub fn trim(&self) = {
            with(self.inner.worker(), |w| w.send(PdfCmd::Trim));
            with(self.inner.strip.get(), |s| s.trim_cache());
        };
    }
}

impl Inner {
    methods! {
        fn shown_gen(&self) -> Option<u64> = self.d.borrow().shown.as_ref().map(|(g, _)| *g);
        fn shown_path(&self) -> Option<PathBuf> = self.d.borrow().shown.as_ref().map(|(_, p)| p.clone());
        fn worker(&self) -> Option<PdfHandle> = self.d.borrow().worker.clone();
        fn stop_pulse(&self) = { let id = self.d.borrow_mut().pulse_timer.take(); with(id, glib::SourceId::remove); };
        fn action(&self, name: &str) -> Option<gio::SimpleAction> = self.state.upgrade()?.window.lookup_action(name).and_downcast();
        fn act_bool(&self, name: &str) -> bool = self.action(name).and_then(|a| a.state()).and_then(|v| v.get::<bool>()).unwrap_or(false);
        fn set_act(&self, name: &str, v: bool) = with(self.action(name), |a| a.set_state(&v.into()));
        fn with_switching<R>(&self, f: impl FnOnce() -> R) -> R = { self.d.borrow_mut().switching_tab = true; let r = f(); self.d.borrow_mut().switching_tab = false; r };
        pub(super) fn page_text(&self, p: u32) -> Option<Arc<PageText>> = self.selection.get()?.page_text(p);
        pub(super) fn page_label(&self, p: u32) -> String = self.strip.get().map_or_else(|| (p + 1).to_string(), |s| s.page_label(p));
        pub(super) fn open_pdf_dialog(&self) = with(self.state.upgrade(), |s| open_pdf_dialog(&s));
        pub(super) fn run_import_citation(&self, id: &str) = if let (Some(s), Some(p)) = (self.state.upgrade(), self.shown_path()) { references::import_from_pdf_identifier(&s, id, &p); };
        pub(super) fn remove_highlight(&self, id: u64) = self.mutate_ann(|a| a.remove_highlight(id));
        pub(super) fn add_highlight(&self, p: u32, rs: Vec<PageRect>, text: String, color: HighlightColor, note: String) = self.mutate_ann(|a| { a.add_highlight(p, rs, text, color, note); true });
        pub(super) fn send(&self, cmd: PdfCmd) = {
            let h = {
                let mut d = self.d.borrow_mut();
                if d.worker.is_none() { d.worker = d.events.clone().map(lemma_pdf::spawn); }
                d.worker.clone()
            };
            with(h, |h| h.send(cmd));
        };
        pub(super) fn set_thumbnail_wants(&self, reqs: Vec<ThumbReq>) = {
            let send = {
                let mut d = self.d.borrow_mut();
                if d.thumb_wants == reqs { return; }
                d.thumb_wants = reqs.clone();
                !(reqs.is_empty() && d.worker.is_none())
            };
            if send { self.send(PdfCmd::WantThumbnails(reqs)); }
        };
        fn current_math_index(&self) -> Option<Arc<MathIndex>> = {
            let d = self.d.borrow();
            let g = d.shown.as_ref()?.0;
            d.math_index.as_ref().filter(|(ig, _)| *ig == g).map(|(_, i)| Arc::clone(i))
        };
        pub(super) fn first_import_id(&self) -> Option<String> = {
            let d = self.d.borrow();
            let g = d.shown.as_ref()?.0;
            d.metadata.as_ref().filter(|(mg, _)| *mg == g).and_then(|(_, m)| m.identifiers.first().cloned())
        };
        pub(super) fn jump_to(&self, page: u32, y_bp: Option<f64>) = {
            if let Some(l) = self.links.get() { l.jump(page, y_bp); }
            else if let Some(y) = y_bp { self.view.scroll_to_point(page, y, links::JUMP_MARGIN); }
            else { self.view.goto_page(page); }
        };
        pub(super) fn jump_or_pin_ref(&self, r: &DetectedRef, pin: bool) = {
            let Some(idx) = self.current_math_index() else { return };
            let it = if r.is_bib { idx.resolve_bib(&r.number) } else { idx.resolve(r.kind, &r.number) };
            let Some(it) = it else { return };
            if pin {
                with(self.portal.get(), |p| p.pin(PinnedSpec { page: it.page, page_label: self.page_label(it.page), label: it.title.clone(), region_bp: it.bbox_bp }));
            } else { self.jump_to(it.page, Some(it.y_start_bp)); }
        };
        fn open(&self, pdf: &Path, stamp: Option<PdfStamp>) = {
            self.d.borrow_mut().build_latest = Some((pdf.to_path_buf(), stamp));
            if self.tabs.get().is_some_and(|t| !t.ensure_build_tab(pdf).1) { return; }
            self.open_path_now(pdf, stamp);
        };
        fn open_path_now(&self, pdf: &Path, stamp: Option<PdfStamp>) = {
            let (generation, rebuild, empty) = {
                let mut d = self.d.borrow_mut();
                d.last_gen += 1;
                let (g, rb) = (d.last_gen, d.requested.as_ref().is_some_and(|(_, p)| p == pdf));
                (d.requested, d.requested_stamp) = (Some((g, pdf.to_path_buf())), stamp);
                d.pending_opens.push((g, pdf.to_path_buf()));
                (g, rb, d.shown.is_none())
            };
            if empty { self.stack.set_visible_child_name("loading"); }
            let pdf = pdf.to_path_buf();
            self.send(if rebuild { PdfCmd::Reload { generation, pdf } } else { PdfCmd::Open { generation, pdf } });
        };
        fn save_active_tab_state(&self) = {
            let Some(path) = self.shown_path() else { return };
            let (back, forward) = self.links.get().map_or_else(Default::default, |l| l.history_snapshot());
            let dark = self.d.borrow().dark_overrides.get(&path).copied();
            let pinned = self.portal.get().map_or_else(Default::default, |p| p.snapshot_specs());
            let vs = PdfViewState { anchor: self.view.anchor(), zoom: self.view.zoom(), fit: self.view.fit(), dark, trim_margins: self.view.is_trim_margins(), back, forward, pinned };
            with(self.tabs.get(), |t| t.update_active_state(|tab| tab.view = vs.clone()));
            if let (Some(s), Some(a)) = (self.state.upgrade(), vs.anchor) {
                let fit = match vs.fit { Fit::Width => "width", Fit::Page => "page", Fit::None => "none" }.into();
                let ts = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
                references::history_record(&s, &path, PdfReadPlace { page: a.page, frac: a.frac, x: a.x, zoom: vs.zoom, fit, dark: vs.dark, trim_margins: vs.trim_margins, last_opened_unix: ts });
            }
        };
        fn open_tab_target(&self, tab: &PdfTabState) = {
            let (path, stamp) = if tab.is_build { self.d.borrow().build_latest.clone().unwrap_or_else(|| (tab.path.clone(), None)) } else { (tab.path.clone(), None) };
            self.d.borrow_mut().pending_restore = Some((path.clone(), tab.view.clone()));
            self.open_path_now(&path, stamp);
        };
        fn open_reference(&self, path: &Path, bib_key: Option<String>) = {
            let Some(state) = self.state.upgrade() else { return };
            if !path.is_file() { return state.toast(&format!("PDF file not found: {}", path.display())); }
            show_pane(&state);
            let key = bib_key.or_else(|| references::find_bib_key_for_pdf(&state, path));
            let Some(tabs) = self.tabs.get() else { return self.open_path_now(path, None) };
            let prev = tabs.active_id();
            self.save_active_tab_state();
            let (id, created) = self.with_switching(|| tabs.open_reference(path, key));
            if prev == Some(id) && self.shown_path().as_deref() == Some(path) { return; }
            let restore = if !created { tabs.active().map(|t| (t.path, t.view)) }
            else { references::history_get(&state, path).map(|pl| (path.to_path_buf(), PdfViewState::from_history(&pl))) };
            self.d.borrow_mut().pending_restore = restore;
            self.open_path_now(path, None);
        };
        pub(super) fn switch_tab(&self, id: u64) = {
            if self.d.borrow().switching_tab { return; }
            let Some(tabs) = self.tabs.get() else { return };
            if tabs.active_id() == Some(id) { return; }
            self.save_active_tab_state();
            let tab = self.with_switching(|| tabs.select(id));
            with(tab, |t| self.open_tab_target(&t));
        };
        pub(super) fn close_tab(&self, id: u64) = {
            let Some(tabs) = self.tabs.get() else { return };
            let active = tabs.active_id() == Some(id);
            if active { self.save_active_tab_state(); }
            let next = self.with_switching(|| tabs.close(id));
            if !active { return; }
            if let Some(nid) = next && let Some(tab) = tabs.active() && tab.id == nid { return self.open_tab_target(&tab); }
            { let mut d = self.d.borrow_mut(); (d.shown, d.requested, d.requested_stamp) = (None, None, None); }
            self.annotations.replace(PdfAnnotations::default());
            set! { self.view => clear_highlights(), clear_selection() };
            with(self.portal.get(), |p| p.unpin_all());
            self.stack.set_visible_child_name("empty");
            self.enable_handoff();
        };
        fn sync_annotations(&self) = {
            let (dark, ann) = (self.view.is_dark(), self.annotations.borrow());
            let (mut by_page, mut notes): (HighlightMap, _) = (HashMap::new(), Vec::with_capacity(ann.highlights.len()));
            for h in &ann.highlights {
                by_page.entry(h.page).or_default().push((h.rects.clone(), h.color.rgba(dark)));
                notes.push(NoteRow { id: h.id, page: h.page, y_bp: h.rects.first().map_or(0.0, |r| r.1), color: h.color, text: h.text.clone(), note: h.note.clone() });
            }
            drop(ann);
            self.view.set_highlights(by_page);
            with(self.strip.get(), |s| s.set_notes(notes));
        };
        fn mutate_ann(&self, f: impl FnOnce(&mut PdfAnnotations) -> bool) = {
            let (Some(s), Some(p)) = (self.state.upgrade(), self.shown_path()) else { return };
            let ch = {
                let mut ann = self.annotations.borrow_mut();
                let c = f(&mut ann);
                if c { references::annotations_save(&s, &p, &ann); }
                c
            };
            if ch { self.sync_annotations(); }
        };
        pub(super) fn edit_highlight_dialog(self: &Rc<Self>, id: u64) = {
            let Some(state) = self.state.upgrade() else { return };
            let hit = self.annotations.borrow().highlights.iter().find(|h| h.id == id).map(|h| (h.color, h.note.clone(), h.text.clone()));
            let Some((color, note, text)) = hit else { return };
            let entry = build! { gtk::Entry; text: &note, placeholder_text: "Add a note about this highlight…", activates_default: true };
            let body = format!("“{}”", truncate_ellipsis(&text, 101));
            let dlg = alert("Edit Highlight Note", Some(&body), Some(&entry), &[("remove", "_Remove"), ("cancel", "_Cancel"), ("save", "_Save")], "save", "save", Some("remove"));
            dlg.connect_response(None, weak_cb!(self, |i, _d, resp| {
                if resp == "remove" { i.remove_highlight(id); }
                else if resp == "save" { i.mutate_ann(|a| a.update_highlight(id, color, entry.text().into())); }
            }));
            dlg.present(Some(&dialog_parent(&self.view, &state.window)));
        };
        pub(super) fn cite_label(&self, label: &str) = {
            let Some(s) = self.state.upgrade() else { return };
            let bib = self.tabs.get().and_then(|t| t.active()).and_then(|t| t.bib_key)
                .or_else(|| self.shown_path().and_then(|p| references::find_bib_key_for_pdf(&s, &p)));
            if let Some(k) = bib { references::cite_in_editor(&s, &k, Some(label)); }
            else { copy_text(None::<&gtk::Widget>, label); s.toast(&format!("Copied “{label}”")); }
        };
        fn wire_extras(self: &Rc<Self>) = {
            let Some(s) = self.state.upgrade() else { return };
            let w = Rc::downgrade(self);
            references::set_open_pdf_handler(&s, move |p, k| with(w.upgrade(), |i| i.open_reference(p, k)));
            let _ = self.selection.set(Selection::new(&s, &self.view, Rc::downgrade(self)));
        };
        fn forward(&self, file: &Path, line: u32, reveal: Option<Reveal>) = {
            if reveal.is_some() && let Some(t) = self.tabs.get() && let Some(bid) = t.build_tab_id() && t.active_id() != Some(bid) { self.switch_tab(bid); }
            if self.shown_gen().is_none() {
                if reveal.is_some() { with(self.state.upgrade(), |s| s.toast("There is no PDF to search yet; build with F5")); }
                return;
            }
            if reveal.is_some() && let Some(s) = self.state.upgrade() && !detach::is_detached(&s) { s.pdf_pane.set_visible(true); }
            {
                let mut d = self.d.borrow_mut();
                let pdf = d.requested.as_ref().map(|(_, p)| p.clone());
                if d.forwards.len() >= MAX_PENDING_FORWARDS { d.forwards.pop_front(); }
                d.forwards.push_back(PendingForward { file: file.to_path_buf(), line, reveal, pdf });
            }
            self.send(PdfCmd::Forward { file: file.to_path_buf(), line });
        };
        fn inverse_from_view(self: &Rc<Self>) = {
            if self.shown_gen().is_none() { return with(self.state.upgrade(), |s| s.toast("There is no PDF to search yet; build with F5")); }
            let shown = self.view.shown_highlight();
            let hit = self.d.borrow().highlighted.clone().filter(|(_, _, p, r)| shown == Some((*p, *r)));
            if let Some((f, l, ..)) = hit { return self.show_source(f, l); }
            let points = self.view.sync_points();
            if points.is_empty() { with(self.state.upgrade(), |s| s.toast("No source location found at this point")); }
            else { self.send(PdfCmd::InversePoints { points }); }
        };
        fn show_source(self: &Rc<Self>, file: PathBuf, line: u32) = {
            let Some(state) = self.state.upgrade() else { return };
            if detach::is_detached(&state) { state.window.present(); }
            let norm = crate::workspace::normalize(&file);
            let existing = state.editors().into_iter().find(|e| e.document().path() == norm).or_else(|| {
                let t = lemma_core::canonicalize(&file).ok()?;
                state.editors().into_iter().find(|e| lemma_core::canonicalize(e.document().path()).ok().as_ref() == Some(&t))
            });
            if let Some(ed) = existing {
                state.select_editor(&ed);
                diagnostics_panel::goto_line(&ed, line);
                return self.flash_source_line(&ed, line);
            }
            if !file.is_file() { return state.toast(&format!("Source file not found: {}", file.display())); }
            let w = Rc::downgrade(self);
            glib::spawn_future_local(async move {
                match diagnostics_panel::open_at_line(&state, &file, Some(line)).await {
                    Ok(ed) => with(w.upgrade(), |i| i.flash_source_line(&ed, line)),
                    Err(e) => state.toast(&e),
                }
            });
        };
        fn flash_source_line(self: &Rc<Self>, editor: &crate::editor::Editor, line: u32) = {
            self.stop_source_flash();
            if !gtk::Settings::default().is_some_and(|s| s.is_gtk_enable_animations()) { return; }
            let (buf, style) = (editor.buffer(), adw::StyleManager::default());
            let last = buf.line_count().saturating_sub(1);
            let Some(start) = buf.iter_at_line(i32::try_from(line.saturating_sub(1)).map_or(last, |l| l.min(last))) else { return };
            let mut end = start;
            if !end.ends_line() { end.forward_to_line_end(); }
            end.forward_char();
            let tbl = buf.tag_table();
            let tag = tbl.lookup(SOURCE_FLASH_TAG).unwrap_or_else(|| { let t = gtk::TextTag::new(Some(SOURCE_FLASH_TAG)); tbl.add(&t); t });
            let (acc, peak) = (style.accent_color_rgba(), if style.is_dark() { 0.26 } else { 0.20 });
            tag.set_paragraph_background_rgba(Some(&rgba(acc.red(), acc.green(), acc.blue(), peak)));
            buf.apply_tag(&tag, &start, &end);
            let (started, wi, wb) = (Instant::now(), Rc::downgrade(self), buf.downgrade());
            let id = glib::timeout_add_local(Duration::from_millis(16), move || {
                let clear = || with(wi.upgrade(), |i| i.d.borrow_mut().source_flash = None);
                let Some(b) = wb.upgrade() else { clear(); return glib::ControlFlow::Break };
                let el = started.elapsed();
                if el >= SOURCE_FLASH_DURATION {
                    with(b.tag_table().lookup(SOURCE_FLASH_TAG), |t| b.remove_tag(&t, &b.start_iter(), &b.end_iter()));
                    clear();
                    return glib::ControlFlow::Break;
                }
                let a = peak * fade_alpha(el, SOURCE_FLASH_HOLD, SOURCE_FLASH_DURATION);
                with(b.tag_table().lookup(SOURCE_FLASH_TAG), |t| t.set_paragraph_background_rgba(Some(&rgba(acc.red(), acc.green(), acc.blue(), a))));
                glib::ControlFlow::Continue
            });
            self.d.borrow_mut().source_flash = Some((buf.downgrade(), id));
        };
        fn stop_source_flash(&self) = {
            let prev = self.d.borrow_mut().source_flash.take();
            if let Some((wb, id)) = prev {
                id.remove();
                if let Some(b) = wb.upgrade() && let Some(t) = b.tag_table().lookup(SOURCE_FLASH_TAG) {
                    b.remove_tag(&t, &b.start_iter(), &b.end_iter());
                }
            }
        };
        fn forward_from_cursor(&self, reveal: Option<Reveal>) = {
            let Some(s) = self.state.upgrade() else { return };
            let Some(ed) = s.active_editor() else {
                if reveal.is_some() { s.toast("There is no source file open to show in the PDF"); }
                return;
            };
            if reveal.is_none() && ed.document().is_dirty() { return; }
            self.forward(ed.document().path(), ed.cursor_position().0, reveal);
        };
        fn handle(self: &Rc<Self>, ev: PdfEvent) = {
            let (st, lk, sr) = (self.strip.get(), self.links.get(), self.search.get());
            let ok = |g: u64| self.shown_gen() == Some(g);
            match ev {
                PdfEvent::Opened { generation, page_sizes } => self.opened(generation, page_sizes),
                PdfEvent::PageSizes { generation: g, page_sizes } if ok(g) => { self.view.set_page_sizes(g, page_sizes); with(st, |s| s.page_sizes_changed()); }
                PdfEvent::OpenFailed { generation, error } => self.open_failed(generation, &error),
                PdfEvent::Rendered(r) => self.view.add_rendered(r),
                PdfEvent::Forward { file, line, boxes, .. } => self.forward_answer(&file, line, &boxes),
                PdfEvent::Inverse { target: Some(t) } => self.show_source(t.file, t.line),
                PdfEvent::Inverse { target: None } => with(self.state.upgrade(), |s| s.toast(if self.shown_path().is_some_and(|p| !has_synctex(&p)) {
                    "This PDF has no SyncTeX data; build with F5"
                } else { "No source location found at this point" })),
                PdfEvent::Links { generation, page, links } => with(lk, |l| l.links_arrived(generation, page, links)),
                PdfEvent::SearchPage { id, generation, page, matches } => with(sr, |s| s.page_results(id, generation, page, matches)),
                PdfEvent::SearchDone { id, generation } => with(sr, |s| s.search_done(id, generation)),
                PdfEvent::Thumbnail(t) => {
                    self.d.borrow_mut().thumb_wants.retain(|r| *r != t.req);
                    with(bgra_texture(t.width, t.height, t.stride, t.data), |(tex, sz)| with(st, |s| s.thumbnail(t.req, &tex, sz)));
                }
                PdfEvent::Outline { generation, items } => with(st, |s| s.outline(generation, items)),
                PdfEvent::PageLabels { generation: g, labels } => {
                    if ok(g) { self.d.borrow_mut().page_labels = (g, labels.clone()); }
                    with(st, |s| s.page_labels(g, labels));
                }
                PdfEvent::PageText { generation, page, text } => with(self.selection.get(), |sel| sel.page_text_arrived(generation, page, Arc::new(text))),
                PdfEvent::RenderedCrop(c) => with(bgra_texture(c.width, c.height, c.stride, c.data), |(tex, _)| {
                    if portal::is_portal_crop_id(c.req.id) { with(self.portal.get(), |p| p.crop_arrived(c.req, &tex)); }
                    else { with(lk, |l| l.crop_arrived(c.req, &tex)); }
                }),
                PdfEvent::MathIndex { generation: g, index } if ok(g) => {
                    self.d.borrow_mut().math_index = Some((g, Arc::clone(&index)));
                    with(lk, |l| l.math_index_arrived(g, Arc::clone(&index)));
                    with(st, |s| s.math_index(g, index));
                }
                PdfEvent::ContentMargins { generation: g, crop } if ok(g) => self.view.set_content_crop(crop),
                PdfEvent::Metadata { generation: g, info } if ok(g) => self.d.borrow_mut().metadata = Some((g, info)),
                _ => {}
            }
        };
        fn opened(&self, g: u64, sizes: Vec<(f64, f64)>) = {
            let (opened, rebuilt, restore) = {
                let mut d = self.d.borrow_mut();
                let path = d.pending_opens.iter().find(|(pg, _)| *pg == g).map(|(_, p)| p.clone());
                d.pending_opens.retain(|(pg, _)| *pg > g);
                let Some(path) = path else { return };
                if d.shown.as_ref().is_some_and(|(sg, _)| *sg > g) { return; }
                let rebuilt = d.shown.as_ref().is_some_and(|(_, p)| *p == path);
                with(d.dark_default.take(), |dk| { d.dark_overrides.entry(path.clone()).or_insert(dk); });
                if !rebuilt { (d.page_labels, d.math_index, d.metadata) = ((0, Vec::new()), None, None); }
                d.shown = Some((g, path.clone()));
                let rest = d.pending_restore.take().filter(|(p, _)| *p == path).map(|(_, vs)| vs);
                if let Some(dk) = rest.as_ref().and_then(|r| r.dark) { d.dark_overrides.insert(path.clone(), dk); }
                (path, rebuilt, rest)
            };
            if rebuilt { self.view.set_document(g, sizes); } else { self.view.open_document(g, sizes); }
            self.stack.set_visible_child_name("pdf");
            if let Some(r) = &restore {
                self.view.set_trim_margins(r.trim_margins);
                self.set_act("pdf-trim-margins", r.trim_margins);
                match r.fit {
                    Fit::Width => self.view.set_fit_width(),
                    Fit::Page => self.view.set_fit_page(),
                    Fit::None => self.view.set_zoom_immediate(if r.zoom > 0.0 { r.zoom } else { 1.0 }),
                }
                with(r.anchor, |a| self.view.set_anchor(a));
            }
            self.refresh_dark();
            self.enable_handoff();
            let is_ref = self.tabs.get().and_then(|t| t.active()).is_some_and(|t| !t.is_build);
            self.sync_buttons.set_visible(!is_ref || has_synctex(&opened));
            with(self.links.get(), |l| { l.document_changed(g, rebuilt); with(restore.as_ref(), |r| l.restore_history(r.back.clone(), r.forward.clone())); });
            with(self.strip.get(), |s| s.document_changed(g, rebuilt));
            with(self.search.get(), |s| s.document_changed(g, rebuilt));
            with(self.selection.get(), |sel| sel.document_changed(g));
            with(self.portal.get(), |p| {
                p.set_document(g, self.view.is_dark(), self.view.device_scale());
                if let Some(r) = restore { p.restore_specs(r.pinned); } else if !rebuilt { p.unpin_all(); }
            });
            with(self.state.upgrade(), |s| { self.annotations.replace(references::annotations_load(&s, &opened)); self.sync_annotations(); });
            self.send(PdfCmd::MathIndex);
            self.send(PdfCmd::Metadata);
            if self.view.is_trim_margins() { self.send(PdfCmd::ContentMargins); }
        };
        fn open_failed(&self, g: u64, err: &str) = {
            let empty = {
                let mut d = self.d.borrow_mut();
                d.pending_opens.retain(|(pg, _)| *pg > g);
                if d.requested.as_ref().is_some_and(|(rg, _)| *rg == g) { d.requested_stamp = None; }
                d.shown.is_none()
            };
            if empty {
                set! { self.placeholder => set_title("Cannot Show the PDF"), set_description(Some(err)) };
                self.stack.set_visible_child_name("empty");
            } else { with(self.state.upgrade(), |s| s.toast(&format!("Could not load the new PDF: {err}"))); }
        };
        fn forward_answer(&self, file: &Path, line: u32, boxes: &[SyncBox]) = {
            let (asked, shown) = {
                let mut d = self.d.borrow_mut();
                let Some(at) = d.forwards.iter().position(|f| f.file == file && f.line == line) else { return };
                d.forwards.drain(..at);
                (d.forwards.pop_front(), d.shown.as_ref().map(|(_, p)| p.clone()))
            };
            let Some(asked) = asked else { return };
            if asked.pdf.is_some() && asked.pdf != shown { return; }
            let Some(first) = boxes.first() else {
                if asked.reveal.is_some() {
                    with(self.state.upgrade(), |s| s.toast(if shown.as_deref().is_some_and(|p| !has_synctex(p)) {
                        "This PDF has no SyncTeX data; build with F5"
                    } else { "This line has no position in the PDF" }));
                }
                return;
            };
            let (p, p0) = (first.page, first.page.saturating_sub(1));
            let rects: Vec<_> = boxes.iter().filter(|b| b.page == p)
                .map(|b| (f64::from(b.h), f64::from(b.v_top), f64::from(b.width), f64::from(b.height))).collect();
            self.view.flash_boxes(p0, &rects, asked.reveal.unwrap_or(Reveal::IfHidden));
            self.d.borrow_mut().highlighted = rects.first().map(|r| (asked.file, asked.line, p0, *r));
        };
        fn effective_dark(&self) -> bool = {
            let d = self.d.borrow();
            if let Some((_, p)) = &d.shown && let Some(&v) = d.dark_overrides.get(p) { return v; }
            if let Some(v) = d.dark_default { return v; }
            drop(d);
            self.state.upgrade().is_some_and(|s| s.config.pdf.dark_invert) && adw::StyleManager::default().is_dark()
        };
        fn refresh_dark(&self) = {
            let dark = self.effective_dark();
            self.view.set_dark(dark);
            with(self.portal.get(), |p| p.set_dark(dark));
            if !self.annotations.borrow().highlights.is_empty() { self.sync_annotations(); }
            self.set_act("pdf-invert", dark);
        };
        fn set_spread(&self, two: bool, cover: bool) = {
            self.set_act("pdf-two-page", two);
            with(self.action("pdf-cover-page"), |a| { a.set_state(&cover.into()); a.set_enabled(two); });
            self.view.set_spread(match (two, cover) { (false, _) => SpreadMode::Single, (true, false) => SpreadMode::Facing, (true, true) => SpreadMode::FacingCover });
        };
        fn set_building(self: &Rc<Self>, b: bool) = {
            self.d.borrow_mut().building = b;
            if !b { self.stop_pulse(); return self.build_progress.set_visible(false); }
            self.build_progress.set_visible(true);
            if gtk::Settings::default().is_none_or(|s| s.is_gtk_enable_animations()) {
                self.build_progress.pulse();
                if self.build_progress.is_mapped() { self.start_pulse(); }
            } else { self.stop_pulse(); self.build_progress.set_fraction(1.0); }
        };
        fn start_pulse(self: &Rc<Self>) = {
            if self.d.borrow().pulse_timer.is_some() { return; }
            if !gtk::Settings::default().is_none_or(|s| s.is_gtk_enable_animations()) { return self.build_progress.set_fraction(1.0); }
            let w = Rc::downgrade(self);
            let id = glib::timeout_add_local(Duration::from_millis(80), move || {
                let Some(i) = w.upgrade() else { return glib::ControlFlow::Break };
                let active = i.d.borrow().building && i.build_progress.is_mapped();
                if !active { i.d.borrow_mut().pulse_timer = None; return glib::ControlFlow::Break; }
                i.build_progress.pulse();
                glib::ControlFlow::Continue
            });
            self.d.borrow_mut().pulse_timer = Some(id);
        };
        fn enable_handoff(&self) = {
            let on = self.shown_gen().is_some();
            for n in ["pdf-open-external", "pdf-show-in-folder"] { with(self.action(n), |a| a.set_enabled(on)); }
        };
        fn hand_off(&self, h: Handoff) = {
            let (Some(s), Some(pdf)) = (self.state.upgrade(), self.shown_path()) else { return };
            if let Some(hook) = self.launch_hook.borrow().as_ref() {
                if !hook(h, &pdf) { s.toast(h.failure()); }
                return;
            }
            if s.scripted { return s.toast("Other applications are not started from scripted runs"); }
            let (parent, ws) = (self.view.root().and_downcast::<gtk::Window>(), Rc::downgrade(&s));
            glib::spawn_future_local(async move {
                let l = gtk::FileLauncher::new(Some(&gio::File::for_path(&pdf)));
                let res = match h {
                    Handoff::Open => l.launch_future(parent.as_ref()).await,
                    Handoff::ShowInFolder if cfg!(target_os = "macos") => match gio::Subprocess::newv(
                        &[OsStr::new("/usr/bin/open"), OsStr::new("-R"), pdf.as_os_str()], gio::SubprocessFlags::NONE,
                    ) { Ok(p) => p.wait_check_future().await, Err(e) => Err(e) },
                    Handoff::ShowInFolder => l.open_containing_folder_future(parent.as_ref()).await,
                };
                if let (Err(e), Some(s)) = (res, ws.upgrade()) && !e.matches(gtk::DialogError::Dismissed) {
                    s.toast(&format!("{}: {e}", h.failure()));
                }
            });
        };
        fn restore_page_entry(&self) = {
            let c = self.view.page_count();
            let p = if c == 0 { 0 } else { self.view.current_page() + 1 };
            let (_, cc, cz) = self.toolbar.cached.get();
            self.toolbar.cached.set((Some(p), cc, cz));
            self.toolbar.page.set_text(&p.to_string());
        };
        fn refresh_toolbar(&self) = {
            let (c, z) = (self.view.page_count(), self.view.zoom());
            let (p, pct) = (if c == 0 { 0 } else { self.view.current_page() + 1 }, (z * 100.0).round() as i32);
            let (mut cp, mut cc, mut cz) = self.toolbar.cached.get();
            let foc = self.toolbar.page.has_focus() || self.toolbar.page.state_flags().contains(gtk::StateFlags::FOCUS_WITHIN);
            if !foc && cp != Some(p) { cp = Some(p); self.toolbar.page.set_text(&p.to_string()); }
            if cc != Some(c) { cc = Some(c); self.toolbar.pages.set_text(&format!("/ {c}")); }
            if cz != Some(pct) { cz = Some(pct); self.toolbar.zoom.set_text(&format!("{pct}%")); }
            self.toolbar.cached.set((cp, cc, cz));
            for (n, en) in [("pdf-zoom-out", z > super::geometry::MIN_ZOOM + 1e-6), ("pdf-zoom-in", z < super::geometry::MAX_ZOOM - 1e-6)] {
                if let Some(a) = self.action(n) && a.is_enabled() != en { a.set_enabled(en); }
            }
        };
        fn follow_cursor(self: &Rc<Self>, buffer: &sourceview5::Buffer) = {
            buffer.connect_cursor_position_notify(weak_cb!(self, |i, buf| {
                let ok = i.state.upgrade().filter(|s| s.config.pdf.follow_cursor).and_then(|s| s.active_editor())
                    .is_some_and(|e| e.buffer() == buf && !e.document().is_dirty());
                if !ok { return; }
                let w = Rc::downgrade(&i);
                i.follow_debouncer.trigger(FOLLOW_DELAY, move || with(w.upgrade(), |i| i.forward_from_cursor(None)));
            }));
        };
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.save_active_tab_state();
        self.follow_debouncer.cancel();
        self.stop_source_flash();
        let d = self.d.get_mut();
        with(d.pulse_timer.take(), glib::SourceId::remove);
        d.events.take();
        if let Some(w) = d.worker.take()
            && !w.shutdown_and_join(SHUTDOWN_WAIT)
        {
            tracing::warn!("the PDF thread did not stop within {SHUTDOWN_WAIT:?}");
        }
    }
}

methods! {
    fn has_synctex(p: &Path) -> bool = p.with_extension("synctex.gz").is_file() || p.with_extension("synctex").is_file();
    fn menu_spec(spec: &str) -> gio::Menu = {
        let m = gio::Menu::new();
        for sec in spec.lines() {
            let sub = gio::Menu::new();
            for row in sec.split(';') {
                let mut it = row.split('|');
                let item = gio::MenuItem::new(it.next(), it.next());
                with(it.next(), |k| item.set_attribute_value("accel", Some(&k.to_variant())));
                sub.append_item(&item);
            }
            m.append_section(None, &sub);
        }
        m
    };
    fn build_toolbar() -> Toolbar = {
        let page = build! { gtk::Entry; width_chars: 2, max_width_chars: 6, xalign: 1.0, tooltip_text: "Go to Page (Number or Label)", valign: gtk::Align::Center };
        set_a11y(&page, "Page Number");
        let (pages, zoom) = (lbl("", &["dim-label", "numeric"]), lbl("", &["numeric", "zoom-label"]));
        let (zm, pre) = (menu_spec("Fit _Width|win.pdf-fit-width;Fit _Page|win.pdf-fit-page"), gio::Menu::new());
        for pct in [50i32, 75, 100, 125, 150, 200] {
            let it = gio::MenuItem::new(Some(&format!("{pct}%")), None);
            it.set_action_and_target_value(Some("win.pdf-zoom-set"), Some(&pct.to_variant()));
            pre.append_item(&it);
        }
        zm.append_section(None, &pre);
        let zoom_btn = build! { gtk::MenuButton; child: &zoom, menu_model: &zm, always_show_arrow: false, tooltip_text: "Zoom Presets", focus_on_click: false, valign: gtk::Align::Center, css_classes: ["flat", "lemma-pdf-zoom-menu"] };
        set_a11y(&zoom_btn, "Zoom Level");
        let tgl = |icon, tip, act: Option<&str>, a11y| {
            let b = gtk::ToggleButton::new();
            set! { b => set_icon_name(icon), set_tooltip_text(Some(tip)), set_valign(gtk::Align::Center), add_css_class("flat") };
            with(act, |a| set! { b => set_action_name(Some(a)), set_focus_on_click(false) });
            set_a11y(&b, a11y);
            b
        };
        let search = tgl("edit-find-symbolic", "Search (Ctrl+F)", None, "Search in PDF");
        let dark = tgl("weather-clear-night-symbolic", "Dark Pages (Ctrl+Shift+I)", Some("win.pdf-invert"), "Dark Pages");
        let tm = menu_spec(TOOLBAR_MENU);
        let more = build! { gtk::MenuButton; icon_name: "view-more-symbolic", tooltip_text: "PDF Options", menu_model: &tm, focus_on_click: false, valign: gtk::Align::Center, css_classes: ["flat"] };
        set_a11y(&more, "PDF Options");
        let (sp, sep) = (hbox(0, &[]), gtk::Separator::new(gtk::Orientation::Vertical));
        sp.set_hexpand(true);
        let zo = act_btn("zoom-out-symbolic", "Zoom Out (Ctrl+−)", "win.pdf-zoom-out");
        let zi = act_btn("zoom-in-symbolic", "Zoom In (Ctrl++)", "win.pdf-zoom-in");
        let fw = act_btn("zoom-fit-best-symbolic", "Fit Width (Ctrl+0)", "win.pdf-fit-width");
        let bar = hbox(2, &["lemma-pdf-toolbar"]);
        pack!(bar, page, pages, sp, search, zo, zoom_btn, zi, fw, sep, dark, more);
        Toolbar { bar, page, pages, zoom, search, cached: Cell::new((None, None, None)) }
    };
    fn install_actions(state: &Rc<WindowState>, inner: &Rc<Inner>) = {
        type ActRow = (&'static str, fn(&Rc<Inner>), bool);
        type ToggleRow = (&'static str, bool, bool, fn(&Rc<Inner>, bool));
        let win = &state.window;
        let simple: &[ActRow] = &[
            ("pdf-zoom-in", |i| i.view.zoom_in(), true),
            ("pdf-zoom-out", |i| i.view.zoom_out(), true),
            ("pdf-fit-width", |i| i.view.set_fit_width(), true),
            ("pdf-fit-page", |i| i.view.set_fit_page(), true),
            ("pdf-zoom-reset", |i| i.view.reset_zoom(), true),
            ("sync-forward", |i| i.forward_from_cursor(Some(Reveal::Always)), true),
            ("sync-inverse", |i| i.inverse_from_view(), true),
            ("pdf-open-reference", |i| i.open_pdf_dialog(), true),
            ("pdf-goto-theorem", |i| with(i.state.upgrade(), |s| goto_theorem_palette(&s)), true),
            ("pdf-open-external", |i| i.hand_off(Handoff::Open), false),
            ("pdf-show-in-folder", |i| i.hand_off(Handoff::ShowInFolder), false),
        ];
        for &(n, f, en) in simple {
            let w = Rc::downgrade(inner);
            let a = add_action(win, n, move || with(w.upgrade(), |i| f(&i)));
            if !en { a.set_enabled(false); }
        }
        let zs = gio::SimpleAction::new("pdf-zoom-set", Some(glib::VariantTy::INT32));
        zs.connect_activate(weak_cb!(inner, |i, _a, p| with(p.and_then(|v| v.get::<i32>()), |pct| i.view.set_zoom_immediate(f64::from(pct) / 100.0))));
        win.add_action(&zs);
        let toggles: &[ToggleRow] = &[
            ("pdf-invert", false, true, |i, _| {
                let dk = !i.effective_dark();
                {
                    let mut d = i.d.borrow_mut();
                    match d.shown.as_ref().map(|(_, p)| p.clone()) {
                        Some(p) => { d.dark_overrides.insert(p, dk); }
                        None => d.dark_default = Some(dk),
                    }
                }
                i.refresh_dark();
            }),
            ("pdf-two-page", false, true, |i, on| i.set_spread(on, i.act_bool("pdf-cover-page"))),
            ("pdf-cover-page", false, false, |i, on| if i.act_bool("pdf-two-page") { i.set_spread(true, on); }),
            ("pdf-follow-cursor", state.config.pdf.follow_cursor, true, |i, on| {
                let Some(s) = i.state.upgrade() else { return };
                i.set_act("pdf-follow-cursor", on);
                let res = s.edit_config_file(|t| lemma_config::set_value(t, "pdf", "follow_cursor", lemma_config::ConfigValue::Bool(on)));
                if res.is_err() {
                    let mut cfg = (*s.config.get()).clone();
                    cfg.pdf.follow_cursor = on;
                    s.set_config(Rc::new(cfg));
                }
            }),
            ("pdf-trim-margins", state.config.pdf.trim_margins, true, |i, on| {
                i.view.set_trim_margins(on);
                i.set_act("pdf-trim-margins", on);
                if on && i.shown_gen().is_some() { i.send(PdfCmd::ContentMargins); }
            }),
        ];
        for &(n, init, en, f) in toggles {
            let act = gio::SimpleAction::new_stateful(n, None, &init.into());
            act.connect_activate(weak_cb!(inner, |i, a, _p| f(&i, !a.state().and_then(|v| v.get::<bool>()).unwrap_or(false))));
            if !en { act.set_enabled(false); }
            win.add_action(&act);
        }
        for (n, t, h) in [
            ("win.pdf-two-page", "Two-Page PDF Spread", None),
            ("win.pdf-cover-page", "First Page as Cover in Spread", Some("Enable Two-Page Spread first")),
            ("win.pdf-follow-cursor", "Follow Cursor in PDF", None),
            ("win.pdf-trim-margins", "Trim PDF Margins", None),
            ("win.pdf-open-reference", "Read Reference PDF…", None),
            ("win.pdf-goto-theorem", "Jump to Theorem or Definition in PDF…", None),
        ] { describe_action(n, t, ShortcutGroup::BuildPdf, h); }
        set_default_accels(state, ACCELS);
    };
    pub fn open_pdf_dialog(state: &Rc<WindowState>) = {
        if state.scripted { return; }
        let (filters, pdf) = (gio::ListStore::new::<gtk::FileFilter>(), gtk::FileFilter::new());
        set! { pdf => set_name(Some("PDF Documents")), add_pattern("*.pdf") };
        filters.append(&pdf);
        let init = gio::File::for_path(state.workspace.root().path());
        let dlg = build! { gtk::FileDialog; title: "Open Reference PDF", modal: true, filters: &filters, default_filter: &pdf, initial_folder: &init };
        let w = Rc::downgrade(state);
        glib::spawn_future_local(async move {
            let Some(s) = w.upgrade() else { return };
            if let Ok(f) = dlg.open_future(Some(&s.window)).await {
                match f.path() { Some(p) => references::open_pdf(&s, &p, None), None => s.toast("Only local PDF files can be opened") }
            }
        });
    };
    pub fn goto_theorem_palette(state: &Rc<WindowState>) = {
        let Some(pdf) = state.pdf.get() else { return };
        let Some(index) = pdf.math_index() else {
            if pdf.pdf().is_none() { state.toast("Open a PDF first to jump to theorems or definitions"); }
            else { pdf.send(PdfCmd::MathIndex); state.toast("Indexing theorems and definitions… try again in a moment"); }
            return;
        };
        let items: Rc<Vec<_>> = Rc::new(index.items().to_vec());
        if items.is_empty() { return state.toast("No numbered theorems, definitions or equations found in this PDF"); }
        let (strip, items_f) = (pdf.inner.strip.get().cloned(), Rc::clone(&items));
        Picker::open(state, PickerSpec {
            kind: "pdf-theorem",
            placeholder: "Jump to theorem, definition, lemma, equation…",
            empty_title: "No Matching Theorem or Definition",
            accessible_label: "Jump to Theorem or Definition in PDF",
            filter: Box::new(move |query| {
                let toks: Vec<_> = query.split_whitespace().map(str::to_ascii_lowercase).collect();
                items_f.iter().enumerate()
                    .filter(|(_, it)| toks.is_empty() || {
                        let h = format!("{} {} {} {} {}", it.kind.display_name(), it.kind.short_name(), it.title, it.number, it.snippet).to_ascii_lowercase();
                        toks.iter().all(|t| h.contains(t.as_str()))
                    })
                    .take(200)
                    .map(|(i, it)| {
                        let pl = strip.as_ref().map_or_else(|| (it.page + 1).to_string(), |s| s.page_label(it.page));
                        PickerRow { key: i.to_string(), title: it.title.clone(), subtitle: it.snippet.clone(), enabled: true, badge: Some(format!("p. {pl}")), ..PickerRow::default() }
                    })
                    .collect()
            }),
            choose: Box::new(move |state, row| {
                if let Ok(idx) = row.key.parse::<usize>() && let Some(it) = items.get(idx) && let Some(pdf) = state.pdf.get() {
                    pdf.inner.jump_to(it.page, Some(it.y_start_bp));
                }
            }),
        });
    };
    pub fn install(state: &Rc<WindowState>) -> PdfController = {
        install_pdf_css();
        let view = PdfView::new((state.config.pdf.cache_mib as usize).max(1) << 20);
        let scroller = build! { gtk::ScrolledWindow; child: &view, hexpand: true, vexpand: true };
        let toolbar = build_toolbar();
        toolbar.bar.prepend(&state.pdf_sidebar.toggle);
        let content = vbox(0, &["lemma-pdf-content"]);
        content.append(&toolbar.bar);
        let sync_buttons = hbox(0, &["linked", "lemma-pdf-sync"]);
        set! { sync_buttons => set_halign(gtk::Align::Start), set_valign(gtk::Align::Start) };
        for (l, icon, tip, act, first) in [
            ("Source", "go-previous-symbolic", "Show This Page in the Source (Ctrl+Click in PDF)", "win.sync-inverse", true),
            ("PDF", "go-next-symbolic", "Show the Cursor in the PDF (Ctrl+Alt+J)", "win.sync-forward", false),
        ] {
            let (bx, im, tx) = (hbox(4, &[]), gtk::Image::from_icon_name(icon), gtk::Label::new(Some(l)));
            if first { pack!(bx, im, tx); } else { pack!(bx, tx, im); }
            let b = build! { gtk::Button; child: &bx, tooltip_text: tip, action_name: act, focus_on_click: false, css_classes: ["osd"] };
            set_a11y(&b, tip);
            sync_buttons.append(&b);
        }
        let build_progress = build! { gtk::ProgressBar; valign: gtk::Align::Start, hexpand: true, can_target: false, visible: false, pulse_step: 0.18, css_classes: ["osd", "lemma-pdf-build-progress"] };
        let overlay = build! { gtk::Overlay; child: &scroller };
        set! { overlay => add_overlay(&sync_buttons), add_overlay(&build_progress) };
        state.pdf_sidebar.split.set_content(Some(&overlay));
        content.append(&state.pdf_sidebar.split);

        let cta = build! { gtk::Button; label: "Build Document", action_name: "win.build", halign: gtk::Align::Center, css_classes: ["pill", "suggested-action"] };
        let placeholder = status_page(Some("view-paged-symbolic"), "No PDF Yet", Some("Build with F5 to see the preview here."), Some(&cta));
        let loading = vbox(12, &[]);
        set! { loading => set_halign(gtk::Align::Center), set_valign(gtk::Align::Center), set_hexpand(true), set_vexpand(true) };
        pack!(loading, spinner(32), lbl("Loading PDF…", &["dim-label"]));
        let stack = gtk::Stack::new();
        set! { stack => add_css_class("lemma-pdf-stack"), add_named(&placeholder, Some("empty")), add_named(&loading, Some("loading")), add_named(&content, Some("pdf")), set_visible_child_name("empty") };
        state.pdf_pane.set_child(Some(&stack));

        let (events, rx) = async_channel::unbounded();
        let inner = Rc::new(Inner {
            state: Rc::downgrade(state), view, stack, placeholder, toolbar, sync_buttons,
            build_progress, content, tabs: OnceCell::new(), portal: OnceCell::new(),
            selection: OnceCell::new(), search: OnceCell::new(), links: OnceCell::new(),
            strip: OnceCell::new(), annotations: RefCell::new(PdfAnnotations::default()),
            follow_debouncer: Debouncer::new(), launch_hook: RefCell::default(),
            d: RefCell::new(CtrlData { events: Some(events), ..CtrlData::default() }),
        });
        let pdf_tabs = PdfTabs::new(Rc::downgrade(&inner));
        inner.content.prepend(pdf_tabs.widget());
        let _ = inner.tabs.set(pdf_tabs);
        let pdf_portal = Portal::new(Rc::downgrade(&inner));
        inner.content.insert_child_after(pdf_portal.widget(), Some(&inner.toolbar.bar));
        let _ = inner.portal.set(pdf_portal);
        inner.view.set_trim_margins(state.config.pdf.trim_margins);

        let w = Rc::downgrade(&inner);
        glib::spawn_future_local(async move {
            while let Ok(ev) = rx.recv().await {
                let Some(i) = w.upgrade() else { return };
                i.handle(ev);
            }
        });
        let (v, bp, pe) = (&inner.view, &inner.build_progress, &inner.toolbar.page);
        v.set_request_handler(weak_cb!(&inner, |i, reqs| with(i.worker(), |w| w.send(PdfCmd::Want(reqs)))));
        v.set_inverse_handler(weak_cb!(&inner, |i, page, x_bp, y_bp| if i.shown_gen().is_some() { i.send(PdfCmd::Inverse { page, x_bp, y_bp }); }));
        v.connect_changed(weak_cb!(&inner, |i, _v| i.refresh_toolbar()));
        bp.connect_map(weak_cb!(&inner, |i, _w| if i.d.borrow().building { i.start_pulse(); }));
        bp.connect_unmap(weak_cb!(&inner, |i, _w| i.stop_pulse()));
        pe.connect_activate(weak_cb!(&inner, |i, entry| {
            let (c, t) = (i.view.page_count(), entry.text().trim().to_string());
            let target = match t.parse::<u32>() {
                Ok(p) if (1..=c).contains(&p) => Some(p - 1),
                _ => i.strip.get().and_then(|s| s.find_page_label(&t))
                    .or_else(|| i.d.borrow().page_labels.1.iter().position(|l| l.eq_ignore_ascii_case(&t)).and_then(|x| u32::try_from(x).ok()))
                    .filter(|&p| p < c),
            };
            match target { Some(p) => i.view.goto_page(p), None => { entry.error_bell(); i.restore_page_entry(); } }
            i.view.grab_focus();
        }));

        let (pf, ew, wi) = (gtk::EventControllerFocus::new(), pe.downgrade(), Rc::downgrade(&inner));
        pf.connect_enter(move |_| {
            if let Some(i) = wi.upgrade() && let Some(g) = i.shown_gen() {
                let need = i.d.borrow().page_labels.0 != g;
                if need { i.send(PdfCmd::PageLabels); }
            }
            let ew = ew.clone();
            glib::idle_add_local_once(move || {
                if let Some(e) = ew.upgrade() && (e.has_focus() || e.state_flags().contains(gtk::StateFlags::FOCUS_WITHIN)) {
                    e.select_region(0, -1);
                }
            });
        });
        pf.connect_leave(weak_cb!(&inner, |i, _c| {
            let (_, cc, cz) = i.toolbar.cached.get();
            i.toolbar.cached.set((None, cc, cz));
            i.restore_page_entry();
            i.refresh_toolbar();
        }));
        pe.add_controller(pf);

        let (pk, w) = (gtk::EventControllerKey::new(), Rc::downgrade(&inner));
        pk.connect_key_pressed(move |_, k, _, _| {
            if k == gdk::Key::Escape && let Some(i) = w.upgrade() {
                i.restore_page_entry();
                i.view.grab_focus();
                glib::Propagation::Stop
            } else { glib::Propagation::Proceed }
        });
        pe.add_controller(pk);

        install_actions(state, &inner);
        let sh = RefCell::new(Some(adw::StyleManager::default().connect_dark_notify(weak_cb!(&inner, |i, _s| i.refresh_dark()))));
        state.window.connect_destroy(move |_| with(sh.take(), |id| adw::StyleManager::default().disconnect(id)));
        inner.refresh_dark();

        state.connect_config_changed(weak_cb!(&inner, |i, s, f| if f == crate::settings::ConfigFile::Config {
            i.refresh_dark();
            i.set_act("pdf-follow-cursor", s.config.pdf.follow_cursor);
        }));
        state.tab_view.connect_page_attached(weak_cb!(&inner, |i, _tv, pg, _p| {
            let ch = pg.child();
            let ed = i.state.upgrade().and_then(|s| s.editors().into_iter().find(|e| e.widget().upcast_ref::<gtk::Widget>() == &ch));
            with(ed, |e| i.follow_cursor(e.buffer()));
        }));
        state.pdf_pane.connect_visible_notify(weak_cb!(&inner, |i, pane| {
            if pane.is_visible() || pane.child().is_none() { return; }
            i.view.trim_cache();
            with(i.strip.get(), |s| s.trim_cache());
            crate::heap::trim();
            let w = Rc::downgrade(&i);
            glib::idle_add_local_once(move || {
                if let Some(i) = w.upgrade() && let Some(s) = i.state.upgrade()
                    && !s.pdf_pane.is_visible() && !detach::is_detached(&s)
                    && let Some(w) = i.worker()
                { w.send(PdfCmd::Trim); }
            });
        }));
        inner.refresh_toolbar();
        PdfController { inner }
    };
}
