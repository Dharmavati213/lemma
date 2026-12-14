//! Search in the PDF (Ctrl+F, `/`, `n`/`N`, Enter/Shift+Enter, Escape).

use super::pdf_controller::PdfController;
use super::pdf_view::{PageRect, PdfView};
use super::{
    add_shortcut, flat_btn, hbox, lbl, send_cmd, set_a11y, show_pane, sidebar, spinner,
    toggle_class, vbox, with,
};
use crate::weak_cb;
use crate::window::WindowState;
use adw::prelude::*;
use gtk::gdk;
use lemma_pdf::{PdfCmd, SearchMatch, SearchOptions};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq)]
struct Query {
    id: u64,
    text: String,
    options: SearchOptions,
    done: bool,
    rerun: bool,
    kept: Option<(u32, usize)>,
}

#[derive(Default)]
struct SearchData {
    query: Option<Query>,
    last_id: u64,
    counts: BTreeMap<u32, usize>,
    total: usize,
    origin: (u32, f64),
    vim: bool,
}

pub struct Search {
    state: Weak<WindowState>,
    view: PdfView,
    bar: gtk::SearchBar,
    entry: gtk::SearchEntry,
    count: gtk::Label,
    spinner: adw::Spinner,
    nav: gtk::Box,
    case_sensitive: gtk::CheckButton,
    whole_words: gtk::CheckButton,
    d: RefCell<SearchData>,
}

impl Search {
    methods! {
        fn send(&self, cmd: PdfCmd) = send_cmd(&self.state, cmd);
        fn options(&self) -> SearchOptions = SearchOptions { case_sensitive: self.case_sensitive.is_active(), whole_words: self.whole_words.is_active() };
        fn view_top(&self) -> (u32, f64) = {
            let p = self.view.current_page();
            let top = match self.view.anchor() { Some(a) if a.page == p => self.view.page_size(p).map_or(0.0, |(_, h)| a.frac.max(0.0) * h), _ => 0.0 };
            (p, top)
        };
        fn first_from_view(&self) -> Option<(u32, usize)> = {
            let (p, top) = self.view_top();
            if let Some(i) = self.view.search_matches(p).iter().position(|m| m.first().is_some_and(|r| r.1 + r.3 > top)) { return Some((p, i)); }
            adj_page(&self.d.borrow().counts, p + 1, true).map(|(p, _)| (p, 0))
        };
        fn reset(&self) = {
            let cancel = { let mut d = self.d.borrow_mut(); d.counts.clear(); d.total = 0; d.query.take().is_some_and(|q| !q.done) };
            if cancel { self.send(PdfCmd::CancelSearch); }
            self.view.clear_search_matches();
        };
        fn run(&self, text: &str, rerun: bool, kept: Option<(u32, usize)>) = {
            let options = self.options();
            if self.d.borrow().query.as_ref().is_some_and(|q| q.text == text && q.options == options) { return; }
            self.reset();
            if text.trim().is_empty() || self.view.page_count() == 0 {
                if !text.trim().is_empty() {
                    self.d.borrow_mut().query = Some(Query { id: 0, text: text.into(), options, done: true, rerun: false, kept: None });
                }
                return self.refresh_count();
            }
            let (start, top) = self.view_top();
            let id = {
                let mut d = self.d.borrow_mut();
                d.last_id += 1;
                d.origin = (start, top);
                d.query = Some(Query { id: d.last_id, text: text.into(), options, done: false, rerun, kept });
                d.last_id
            };
            self.send(PdfCmd::Search { id, query: text.into(), options, start });
            self.refresh_count();
        };
        pub(super) fn page_results(&self, id: u64, g: u64, p: u32, ms: Vec<SearchMatch>) = {
            if Some(g) != self.view.generation() || ms.is_empty() { return; }
            let (rerun, kept, first) = {
                let mut d = self.d.borrow_mut();
                let Some(q) = d.query.as_ref().filter(|q| q.id == id) else { return };
                let (rerun, kept, (start, top)) = (q.rerun, q.kept, d.origin);
                let first = if p == start { ms.iter().position(|m| m.first().is_some_and(|r| r.1 + r.3 > top)) } else { Some(0) };
                let n = ms.len();
                let prev = d.counts.insert(p, n).unwrap_or(0);
                d.total = d.total + n - prev;
                (rerun, kept, first)
            };
            let n = ms.len();
            self.view.set_search_matches(p, ms);
            if self.view.current_match().is_none() {
                if !rerun { if let Some(i) = first { return self.select(p, i); } }
                else if kept.is_some_and(|(kp, i)| kp == p && i < n) { self.view.set_current_match(kept); }
            }
            self.refresh_count();
        };
        pub(super) fn search_done(&self, id: u64, _: u64) = {
            let rerun = self.d.borrow_mut().query.as_mut().filter(|q| q.id == id).map(|q| { q.done = true; q.rerun });
            if self.view.current_match().is_none() {
                match rerun {
                    Some(true) => self.view.set_current_match(self.first_from_view()),
                    Some(false) => with(self.first_from_view(), |(p, i)| self.select(p, i)),
                    None => {}
                }
            }
            self.refresh_count();
        };
        pub(super) fn document_changed(&self, _: u64, rebuilt: bool) = {
            let Some(q) = self.d.borrow_mut().query.take() else { return };
            let cur = self.view.current_match();
            let (rerun, kept) = (q.rerun || q.done || cur.is_some(), cur.or(q.kept.filter(|_| q.rerun && !q.done)).filter(|_| rebuilt));
            self.reset();
            self.run(&q.text, rerun, kept);
        };
        fn select(&self, p: u32, idx: usize) = {
            self.view.set_current_match(Some((p, idx)));
            with(match_bounds(&self.view, p, idx), |r| { self.view.reveal(p, r); });
            self.refresh_count();
        };
        fn step(&self, fwd: bool) -> bool = {
            let target = {
                let d = self.d.borrow();
                if d.counts.is_empty() { None }
                else if let Some((p, i)) = self.view.current_match() {
                    let here = d.counts.get(&p).copied().unwrap_or(0);
                    if fwd && i + 1 < here { Some((p, i + 1)) }
                    else if !fwd && i > 0 && i <= here { Some((p, i - 1)) }
                    else { adj_page(&d.counts, if fwd { p + 1 } else { p }, fwd).map(|(np, n)| (np, if fwd { 0 } else { n - 1 })) }
                } else {
                    let p = self.view.current_page();
                    adj_page(&d.counts, if fwd { p } else { p.saturating_add(1) }, fwd).map(|(np, n)| (np, if fwd { 0 } else { n - 1 }))
                }
            };
            match target { Some((p, i)) => { self.select(p, i); true } None => { self.entry.error_bell(); false } }
        };
        fn ordinal(&self) -> Option<usize> = { let (p, i) = self.view.current_match()?; Some(self.d.borrow().counts.range(..p).map(|(_, n)| n).sum::<usize>() + i + 1) };
        fn refresh_count(&self) = {
            let (q, total) = { let d = self.d.borrow(); (d.query.clone(), d.total) };
            let searching = q.as_ref().is_some_and(|q| !q.done);
            let text = match (&q, total) {
                (None, _) => String::new(),
                (Some(_), 0) if searching => String::new(),
                (Some(_), 0) => "No matches".into(),
                (Some(_), _) => self.ordinal().map_or_else(|| format!("{total} matches"), |i| format!("{i} of {total}")),
            };
            set! { self.count => set_text(&text), set_visible(!text.is_empty()) };
            self.spinner.set_visible(searching);
            toggle_class(&self.entry, "error", q.as_ref().is_some_and(|q| q.done) && total == 0);
            self.nav.set_sensitive(total > 0);
        };
        fn open(&self, vim: bool) = { self.d.borrow_mut().vim = vim; self.bar.set_search_mode(true); set! { self.entry => grab_focus(), select_region(0, -1) }; };
        fn closed(&self) = { self.d.borrow_mut().vim = false; self.reset(); self.refresh_count(); if self.view.is_mapped() { self.view.grab_focus(); } };
    }
}

methods! {
    fn adj_page(c: &BTreeMap<u32, usize>, from: u32, fwd: bool) -> Option<(u32, usize)> =
        (if fwd { c.range(from..).next().or_else(|| c.iter().next()) } else { c.range(..from).next_back().or_else(|| c.iter().next_back()) }).map(|(&p, &n)| (p, n));
    fn match_bounds(view: &PdfView, p: u32, idx: usize) -> Option<PageRect> = {
        let ms = view.search_matches(p);
        let (mut x0, mut y0, mut x1, mut y1) = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
        for &(x, y, w, h) in ms.get(idx)? { (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x + w), y1.max(y + h)); }
        x0.is_finite().then_some((x0, y0, x1 - x0, y1 - y0))
    };
    fn search_of(s: &WindowState) -> Option<Rc<Search>> = s.pdf.get()?.inner.search.get().cloned();
    fn open_search(state: &Rc<WindowState>, vim: bool) = {
        if state.pdf.get().is_some_and(|p| p.pdf().is_none()) { return state.toast("There is no PDF to search yet; build with F5"); }
        let Some(s) = ensure(state) else { return };
        show_pane(state);
        let w = Rc::downgrade(&s);
        glib::idle_add_local_once(move || with(w.upgrade(), |s| s.open(vim)));
    };
    pub fn install(state: &Rc<WindowState>) = {
        let Some(pdf) = state.pdf.get() else { return };
        let keys = gtk::ShortcutController::new();
        type KeyRow = (&'static str, fn(&Rc<WindowState>) -> bool);
        let rows: &[KeyRow] = &[
            ("slash|KP_Divide", |s| { open_search(s, true); true }),
            ("Escape", |s| search_of(s).filter(|s| s.bar.is_search_mode()).is_some_and(|s| { s.bar.set_search_mode(false); true })),
            ("n", |s| search_of(s).filter(|s| s.bar.is_search_mode() && !s.d.borrow().counts.is_empty()).is_some_and(|s| s.step(true))),
            ("<Shift>n|N", |s| search_of(s).filter(|s| s.bar.is_search_mode() && !s.d.borrow().counts.is_empty()).is_some_and(|s| s.step(false))),
        ];
        for &(trig, run) in rows {
            let w = Rc::downgrade(state);
            add_shortcut(&keys, trig, move |_| if w.upgrade().is_some_and(|s| run(&s)) { glib::Propagation::Stop } else { glib::Propagation::Proceed });
        }
        pdf.view().add_controller(keys);
        pdf.search_button().connect_toggled(weak_cb!(state, |s, b| if b.is_active() { ensure(&s); }));
    };
    fn ensure(state: &Rc<WindowState>) -> Option<Rc<Search>> = {
        let pdf = state.pdf.get()?;
        if let Some(s) = pdf.inner.search.get() { return Some(s.clone()); }
        let entry = build! { gtk::SearchEntry; placeholder_text: "Search in PDF", hexpand: true, width_chars: 8 };
        set_a11y(&entry, "Search in PDF");
        let (count, spin) = (lbl("", &["dim-label", "numeric", "caption", "lemma-pdf-search-count"]), spinner(16));
        count.set_visible(false);
        spin.set_visible(false);
        let prev = flat_btn("go-up-symbolic", "Previous Match (Shift+Enter)", "Previous Match", &["flat"]);
        let next = flat_btn("go-down-symbolic", "Next Match (Enter)", "Next Match", &["flat"]);
        let (case_sensitive, whole_words) = (gtk::CheckButton::with_mnemonic("Match _Case"), gtk::CheckButton::with_mnemonic("_Whole Words"));
        let ob = vbox(2, &[]);
        pack!(ob, case_sensitive, whole_words);
        let opts = build! { gtk::MenuButton; icon_name: "view-more-symbolic", tooltip_text: "Search Options", valign: gtk::Align::Center, css_classes: ["flat"], popover: &build! { gtk::Popover; child: &ob } };
        set_a11y(&opts, "Search Options");
        let nav = hbox(0, &["linked"]);
        set! { nav => set_valign(gtk::Align::Center), set_sensitive(false) };
        pack!(nav, prev, next);
        let row = hbox(4, &[]);
        pack!(row, entry, spin, count, nav, opts);
        let bar = build! { gtk::SearchBar; child: &row, show_close_button: true, css_classes: ["lemma-pdf-search-bar"] };
        bar.connect_entry(&entry);
        pdf.content().insert_child_after(&bar, Some(pdf.toolbar()));

        let search = Rc::new(Search {
            state: Rc::downgrade(state), view: pdf.view().clone(), bar: bar.clone(), entry: entry.clone(),
            count, spinner: spin, nav, case_sensitive: case_sensitive.clone(), whole_words: whole_words.clone(), d: RefCell::default(),
        });
        let _ = pdf.inner.search.set(search.clone());

        entry.connect_search_changed(weak_cb!(&search, |s, e| s.run(&e.text(), false, None)));
        entry.connect_activate(weak_cb!(&search, |s, e| {
            let t = e.text().to_string();
            let (fresh, vim) = { let d = s.d.borrow(); (d.query.as_ref().is_some_and(|q| q.text == t && q.options == s.options()), d.vim) };
            if !fresh { s.run(&t, false, None); } else if !vim { s.step(true); }
            if vim && !t.trim().is_empty() { s.view.grab_focus(); }
        }));
        entry.connect_next_match(weak_cb!(&search, |s, _e| { s.step(true); }));
        entry.connect_previous_match(weak_cb!(&search, |s, _e| { s.step(false); }));
        entry.connect_stop_search(weak_cb!(&search, |s, _e| s.bar.set_search_mode(false)));
        let (keys, w) = (gtk::EventControllerKey::new(), Rc::downgrade(&search));
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed(move |_, k, _, m| {
            if matches!(k, gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::ISO_Enter)
                && m.contains(gdk::ModifierType::SHIFT_MASK) && let Some(s) = w.upgrade()
            { s.step(false); return glib::Propagation::Stop; }
            glib::Propagation::Proceed
        });
        entry.add_controller(keys);
        prev.connect_clicked(weak_cb!(&search, |s, _b| { s.step(false); }));
        next.connect_clicked(weak_cb!(&search, |s, _b| { s.step(true); }));
        bar.connect_search_mode_enabled_notify(weak_cb!(&search, |s, b| {
            if b.is_search_mode() { let t = s.entry.text().to_string(); s.run(&t, false, None); } else { s.closed(); }
        }));
        for c in [&case_sensitive, &whole_words] {
            c.connect_toggled(weak_cb!(&search, |s, _c| { let t = s.entry.text().to_string(); s.run(&t, false, None); }));
        }
        pdf.search_button().bind_property("active", &bar, "search-mode-enabled").bidirectional().sync_create().build();
        Some(search)
    };
    pub fn show(state: &Rc<WindowState>) = open_search(state, false);
    pub fn search_now(state: &Rc<WindowState>, text: &str) = with(ensure(state), |s| { s.bar.set_search_mode(true); s.entry.set_text(text); s.run(text, false, None); });
    pub fn step(s: &WindowState, fwd: bool) -> bool = search_of(s).is_some_and(|s| s.step(fwd));
    pub fn set_options(s: &WindowState, o: SearchOptions) = with(search_of(s), |s| { s.case_sensitive.set_active(o.case_sensitive); s.whole_words.set_active(o.whole_words); });
    pub fn close(s: &WindowState) = with(search_of(s), |s| s.bar.set_search_mode(false));
    pub fn entry(s: &WindowState) -> Option<gtk::SearchEntry> = search_of(s).map(|s| s.entry.clone());
    pub fn status(state: &WindowState) -> Option<Status> = {
        let s = search_of(state)?;
        let (q, total) = { let d = s.d.borrow(); (d.query.clone(), d.total) };
        Some(Status {
            open: s.bar.is_search_mode(), query: q.as_ref().map(|q| q.text.clone()),
            done: q.as_ref().is_some_and(|q| q.done), total, current: s.ordinal(),
            label: if s.count.is_visible() { s.count.text().into() } else { String::new() },
        })
    };
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub open: bool,
    pub query: Option<String>,
    pub done: bool,
    pub total: usize,
    pub current: Option<usize>,
    pub label: String,
}

pub const QUERY_ENV: &str = "LEMMA_DEMO_PDF_QUERY";
pub const STRIP_ENV: &str = "LEMMA_DEMO_PDF_STRIP";
pub const DEMO_QUERY: &str = "nulla";
const DEMO_TIMEOUT: Duration = Duration::from_secs(15);

pub async fn run_demo(state: Rc<WindowState>) -> Result<(), String> {
    use crate::testmode::{wait_for_frames, wait_until};
    let build = state.build.get().ok_or("there is no build controller")?;
    let ctrl: &PdfController = state.pdf.get().ok_or("there is no PDF preview")?;
    let pdf = build
        .show_existing_pdf()
        .await
        .map_err(|e| format!("no PDF to show ({e}); build the document first"))?;
    let view = ctrl.view().clone();
    wait_until(DEMO_TIMEOUT, "the PDF to open", || {
        ctrl.pdf().as_deref() == Some(pdf.as_path())
            && view.page_count() > 0
            && view.render_scale_q() > 0
    })
    .await?;
    wait_for_frames(&state.window, 1).await;
    let strip = std::env::var(STRIP_ENV).ok().filter(|s| !s.is_empty());
    if let Some(p) = &strip {
        let pg = match p.as_str() {
            "thumbnails" => sidebar::Page::Thumbnails,
            "bookmarks" => sidebar::Page::Bookmarks,
            other => return Err(format!("{STRIP_ENV}={other}: use thumbnails or bookmarks")),
        };
        state.pdf_sidebar.split.set_show_sidebar(true);
        sidebar::show_page(&state, pg);
    }
    let query = std::env::var(QUERY_ENV).unwrap_or_else(|_| DEMO_QUERY.into());
    let mut out = format!(
        "demo pdf-search: {} ({} pages)",
        pdf.display(),
        view.page_count()
    );
    if !query.is_empty() {
        search_now(&state, &query);
        wait_until(DEMO_TIMEOUT, "the search to finish", || {
            status(&state).is_some_and(|s| s.done)
        })
        .await?;
        let s = status(&state).ok_or("no search")?;
        if s.total == 0 {
            return Err(format!("{query:?} was not found"));
        }
        wait_until(DEMO_TIMEOUT, "the pages to render", || {
            let v = view.visible_pages();
            !v.is_empty() && v.clone().all(|p| view.is_page_rendered(p))
        })
        .await?;
        let (page, _) = view.current_match().ok_or("no current match")?;
        out += &format!(
            "; {query:?}: {} matches on {} pages, {} on page {}",
            s.total,
            view.pages_with_matches().len(),
            s.label,
            page + 1
        );
    }
    if strip.is_some() {
        wait_until(DEMO_TIMEOUT, "the strip to fill", || {
            sidebar::is_ready(&state)
        })
        .await?;
        out += &format!("; strip: {}", sidebar::describe(&state));
    }
    wait_for_frames(&state.window, 2).await;
    println!("{out}");
    Ok(())
}
