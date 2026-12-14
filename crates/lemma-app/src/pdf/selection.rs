//! Interactive text selection, quick highlights, and context menu for `PdfView`.

use super::pdf_controller::Inner as PdfInner;
use super::pdf_view::{PageRect, PdfView};
use super::{
    alert, copy_text, hbox, install_pdf_css, lbl, swatch_css_class, truncate_ellipsis, vbox, with,
};
use crate::references::annotations::HighlightColor;
use crate::weak_cb;
use crate::window::WindowState;
use adw::prelude::*;
use gtk::{gdk, glib};
use lemma_pdf::{ByteLru, PageText, PdfCmd};
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::{Rc, Weak};
use std::sync::Arc;

pub const MAX_CACHED_PAGES: usize = 8;
const DRAG_THRESHOLD: f64 = 3.0;

struct TextCache(ByteLru<u32, Arc<PageText>>);
impl Default for TextCache {
    fn default() -> Self {
        Self(ByteLru::new(MAX_CACHED_PAGES))
    }
}

#[derive(Default)]
struct SelData {
    doc_gen: u64,
    texts: TextCache,
    req: HashSet<u32>,
    dragging: Option<(u32, usize)>,
    drag_start: (f64, f64),
    drag_moved: bool,
    active: Option<(u32, usize, usize)>,
    popover: Option<gtk::Popover>,
}

pub struct Selection {
    state: Weak<WindowState>,
    host: Weak<PdfInner>,
    view: PdfView,
    d: RefCell<SelData>,
}

impl Selection {
    methods! {
        pub(super) fn new(state: &Rc<WindowState>, view: &PdfView, host: Weak<PdfInner>) -> Rc<Self> = {
            install_pdf_css();
            let sel = Rc::new(Self { state: Rc::downgrade(state), host, view: view.clone(), d: RefCell::default() });

            let drag = build! { gtk::GestureDrag; button: 1 };
            drag.connect_drag_begin(weak_cb!(&sel, |s, g, sx, sy| {
                s.hide_menu();
                { let mut d = s.d.borrow_mut(); (d.dragging, d.drag_moved) = (None, false); }
                let m = g.current_event_state() & (gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK);
                if m.is_empty() && !s.hit_link(sx, sy)
                    && let Some((p, xb, yb)) = s.view.page_point(sx, sy)
                    && let Some(t) = s.page_text(p) && let Some(a) = t.hit_char(xb, yb)
                { let mut d = s.d.borrow_mut(); (d.dragging, d.drag_start) = (Some((p, a)), (sx, sy)); }
            }));
            drag.connect_drag_update(weak_cb!(&sel, |s, g, ox, oy| {
                let (p, anchor, sx, sy, claim) = {
                    let mut d = s.d.borrow_mut();
                    let Some((p, a)) = d.dragging else { return };
                    let mut claim = false;
                    if !d.drag_moved {
                        if ox.hypot(oy) < DRAG_THRESHOLD { return; }
                        (d.drag_moved, claim) = (true, true);
                    }
                    (p, a, d.drag_start.0, d.drag_start.1, claim)
                };
                if claim { g.set_state(gtk::EventSequenceState::Claimed); }
                if let Some((hp, xb, yb)) = s.view.page_point(sx + ox, sy + oy) && hp == p
                    && let Some(t) = s.page_text(p)
                    && let Some(end) = t.hit_char(xb, yb).or_else(|| nearest_char_for_drag(&t, xb, yb))
                { s.set_active(p, anchor, end, &t); }
            }));
            drag.connect_drag_end(weak_cb!(&sel, |s, _g, _x, _y| { let mut d = s.d.borrow_mut(); (d.dragging, d.drag_moved) = (None, false); }));
            view.add_controller(drag);

            let click = build! { gtk::GestureClick; button: 0 };
            click.connect_pressed(weak_cb!(&sel, |s, g, n, x, y| match g.current_button() {
                3 if n == 1 => { s.view.grab_focus(); g.set_state(gtk::EventSequenceState::Claimed); s.show_menu(x, y); }
                1 => {
                    s.hide_menu();
                    let m = g.current_event_state() & (gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK);
                    if !m.is_empty() || s.hit_link(x, y) { return; }
                    if n == 1 { s.clear(); }
                    else if let Some((p, xb, yb)) = s.view.page_point(x, y)
                        && let Some(t) = s.page_text(p) && let Some(i) = t.hit_char(xb, yb)
                    {
                        let (a, b) = if n == 2 { t.word_span_at(i) } else { t.line_span_at(i) };
                        s.set_active(p, a, b, &t);
                        g.set_state(gtk::EventSequenceState::Claimed);
                    }
                }
                _ => {}
            }));
            view.add_controller(click);

            let (keys, w) = (gtk::EventControllerKey::new(), Rc::downgrade(&sel));
            keys.connect_key_pressed(move |_, key, _, mods| {
                let Some(s) = w.upgrade() else { return glib::Propagation::Proceed };
                let m = mods & (gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK | gdk::ModifierType::SUPER_MASK | gdk::ModifierType::META_MASK);
                let handled = (m == gdk::ModifierType::CONTROL_MASK && matches!(key, gdk::Key::c | gdk::Key::C) && s.copy_selection())
                    || (key == gdk::Key::Escape && m.is_empty() && (s.hide_menu() || s.clear_if_active()));
                if handled { glib::Propagation::Stop } else { glib::Propagation::Proceed }
            });
            view.add_controller(keys);
            view.connect_changed(weak_cb!(&sel, |s, _v| { s.hide_menu(); s.request_visible(); }));
            view.connect_unmap(weak_cb!(&sel, |s, _v| { s.hide_menu(); }));
            sel
        };
        pub fn document_changed(&self, g: u64) = {
            { let mut d = self.d.borrow_mut(); d.doc_gen = g; d.texts.0.retain(|_| false); d.req.clear(); }
            self.clear();
            self.hide_menu();
            self.request_visible();
        };
        pub fn page_text_arrived(&self, g: u64, page: u32, text: Arc<PageText>) = {
            let mut d = self.d.borrow_mut();
            if g != d.doc_gen { return; }
            with(d.active.filter(|&(p, _, _)| p != page), |(p, _, _)| { d.texts.0.get(&p); });
            for p in d.texts.0.insert(page, text, 1) { d.req.remove(&p); }
        };
        pub fn page_text(&self, page: u32) -> Option<Arc<PageText>> = {
            let ask = {
                let mut d = self.d.borrow_mut();
                if let Some(t) = d.texts.0.get(&page).cloned() { return Some(t); }
                d.doc_gen != 0 && page < self.view.page_count() && d.req.insert(page)
            };
            if ask { with(self.host.upgrade(), |h| h.send(PdfCmd::PageText { page })); }
            None
        };
        pub fn selected_text(&self) -> Option<(u32, Vec<PageRect>, String)> = {
            let mut d = self.d.borrow_mut();
            let (p, a, b) = d.active?;
            let t = d.texts.0.get(&p).cloned()?;
            let s = t.selected_text(a, b);
            (!s.is_empty()).then(|| (p, t.selection_rects(a, b), s))
        };
        pub fn copy_selection(&self) -> bool = {
            let Some((_, _, text)) = self.selected_text() else { return false };
            copy_text(Some(&self.view), &text);
            with(self.state.upgrade(), |s| s.toast("Copied to clipboard"));
            true
        };
        pub fn clear(&self) = {
            { let mut d = self.d.borrow_mut(); (d.dragging, d.drag_moved, d.active) = (None, false, None); }
            self.view.clear_selection();
        };
        fn clear_if_active(&self) -> bool = { let has = self.d.borrow().active.is_some() || self.view.has_selection(); if has { self.clear(); } has };
        fn hit_link(&self, x: f64, y: f64) -> bool = self.host.upgrade().is_some_and(|h| h.links.get().is_some_and(|l| l.has_interactive_hit(x, y)));
        fn set_active(&self, page: u32, a: usize, b: usize, t: &PageText) = {
            let (s, e) = (a.min(b), a.max(b));
            self.d.borrow_mut().active = Some((page, s, e));
            self.view.set_selection_rects(page, t.selection_rects(s, e));
        };
        fn request_visible(&self) = {
            let pages: Vec<u32> = {
                let mut d = self.d.borrow_mut();
                if self.view.page_count() == 0 || d.doc_gen == 0 { return; }
                self.view.visible_pages().take(MAX_CACHED_PAGES).filter(|&p| d.texts.0.get(&p).is_none() && d.req.insert(p)).collect()
            };
            with(self.host.upgrade(), |h| for page in pages { h.send(PdfCmd::PageText { page }); });
        };
        fn hide_menu(&self) -> bool = {
            let pop = self.d.borrow().popover.clone();
            if let Some(p) = pop.filter(|p| p.is_visible()) { p.popdown(); return true; }
            false
        };
        fn add_btn(self: &Rc<Self>, m: &gtk::Box, title: &str, destr: bool, f: impl Fn(&Rc<Self>, &Rc<PdfInner>) + 'static) = {
            let (l, b) = (lbl(title, &[]), gtk::Button::new());
            set! { l => set_xalign(0.0), set_hexpand(true) };
            let cls: &[&str] = if destr { &["flat", "lemma-pdf-context-item", "destructive-action"] } else { &["flat", "lemma-pdf-context-item"] };
            set! { b => set_child(Some(&l)), set_css_classes(cls) };
            b.connect_clicked(weak_cb!(self, |s, _b| { s.hide_menu(); with(s.host.upgrade(), |h| f(&s, &h)); }));
            m.append(&b);
        };
        fn show_menu(self: &Rc<Self>, x: f64, y: f64) = {
            let Some(host) = self.host.upgrade() else { return };
            let (pt, sel) = (self.view.page_point(x, y), self.selected_text());
            let hit_hl = pt.and_then(|(p, xb, yb)| host.annotations.borrow().hit_highlight(p, xb, yb).map(|h| h.id));
            let det = pt.and_then(|(p, xb, yb)| host.links.get()?.detected_ref_at(p, self.page_text(p)?.hit_char(xb, yb)?).map(|(d, _)| d));
            let (import_id, menu, mut secs) = (host.first_import_id(), vbox(2, &["lemma-pdf-context-box"]), 0usize);
            let sep = |m: &gtk::Box, n: &mut usize| {
                if *n > 0 { let s = gtk::Separator::new(gtk::Orientation::Horizontal); set! { s => set_margin_top(4), set_margin_bottom(4) }; m.append(&s); }
                *n += 1;
            };
            if let Some((sp, rects, text)) = sel {
                sep(&menu, &mut secs);
                self.add_btn(&menu, "Copy", false, |s, _| { s.copy_selection(); });
                let (row, hl) = (hbox(6, &["lemma-pdf-context-swatch-row"]), lbl("Highlight", &[]));
                set! { hl => set_xalign(0.0), set_hexpand(true) };
                row.append(&hl);
                for c in HighlightColor::ALL {
                    let b = gtk::Button::new();
                    set! { b => set_tooltip_text(Some(&format!("Highlight {}", c.label()))), set_valign(gtk::Align::Center), set_css_classes(&["flat", "lemma-pdf-swatch", swatch_css_class(c)]) };
                    let (r, t) = (rects.clone(), text.clone());
                    b.connect_clicked(weak_cb!(self, |s, _b| {
                        s.hide_menu();
                        with(s.host.upgrade(), |h| h.add_highlight(sp, r.clone(), t.clone(), c, String::new()));
                        s.clear();
                    }));
                    row.append(&b);
                }
                menu.append(&row);
                let (r, t) = (rects, text.clone());
                self.add_btn(&menu, "Highlight with Note…", false, move |s, _| s.prompt_note(sp, r.clone(), t.clone()));
                self.add_btn(&menu, "Search in PDF", false, move |_, h| with(h.state.upgrade(), |s| super::search::search_now(&s, &text)));
            }
            if let Some(id) = hit_hl {
                sep(&menu, &mut secs);
                self.add_btn(&menu, "Edit Highlight Note…", false, move |_, h| h.edit_highlight_dialog(id));
                self.add_btn(&menu, "Remove Highlight", true, move |_, h| h.remove_highlight(id));
            }
            if let Some(r) = &det {
                sep(&menu, &mut secs);
                let (j, p) = (r.clone(), r.clone());
                self.add_btn(&menu, &format!("Go to {}", r.label), false, move |_, h| h.jump_or_pin_ref(&j, false));
                self.add_btn(&menu, &format!("Pin {}", r.label), false, move |_, h| h.jump_or_pin_ref(&p, true));
            }
            let cp = pt.map(|(p, _, _)| p).or_else(|| self.d.borrow().active.map(|(p, _, _)| p));
            if cp.is_some() || import_id.is_some() {
                sep(&menu, &mut secs);
                if let Some(p) = cp {
                    let lb = det.as_ref().map(|r| r.label.clone());
                    let ttl = lb.as_ref().map_or_else(|| "Cite in Editor".into(), |l| format!("Cite {l} in Editor"));
                    self.add_btn(&menu, &ttl, false, move |_, h| h.cite_label(&lb.clone().unwrap_or_else(|| format!("p. {}", p + 1))));
                }
                if let Some(id) = import_id {
                    let ttl = format!("Import BibTeX ({})", truncate_ellipsis(&id, 28));
                    self.add_btn(&menu, &ttl, false, move |_, h| h.run_import_citation(&id));
                }
            }
            if secs == 0 { return; }
            let pop = {
                let mut d = self.d.borrow_mut();
                d.popover.get_or_insert_with(|| {
                    let p = build! { gtk::Popover; has_arrow: false, autohide: true, halign: gtk::Align::Start, css_classes: ["menu", "lemma-pdf-context-menu"] };
                    p.set_parent(&self.view);
                    p
                }).clone()
            };
            set! { pop => set_child(Some(&menu)), set_pointing_to(Some(&gdk::Rectangle::new(x.round() as i32, y.round() as i32, 1, 1))), popup() };
        };
        fn prompt_note(self: &Rc<Self>, page: u32, rects: Vec<PageRect>, text: String) = {
            let (chosen, row, mut first) = (Rc::new(Cell::new(HighlightColor::Yellow)), hbox(8, &[]), None::<gtk::ToggleButton>);
            row.set_halign(gtk::Align::Center);
            for c in HighlightColor::ALL {
                let t = gtk::ToggleButton::new();
                set! { t => set_tooltip_text(Some(c.label())), set_active(c == HighlightColor::Yellow), set_css_classes(&["flat", "lemma-pdf-swatch", swatch_css_class(c)]) };
                if let Some(g) = &first { t.set_group(Some(g)); } else { first = Some(t.clone()); }
                let ch = chosen.clone();
                t.connect_toggled(move |b| if b.is_active() { ch.set(c); });
                row.append(&t);
            }
            let (entry, content) = (build! { gtk::Entry; placeholder_text: "Optional note…", hexpand: true }, vbox(10, &[]));
            pack!(content, row, entry);
            let dlg = alert("Highlight with Note", None, Some(&content), &[("cancel", "_Cancel"), ("save", "_Highlight")], "save", "save", None);
            dlg.set_focus(Some(&entry));
            dlg.connect_response(None, weak_cb!(self, |s, _d, resp| if resp == "save" {
                with(s.host.upgrade(), |h| h.add_highlight(page, rects.clone(), text.clone(), chosen.get(), entry.text().trim().into()));
                s.clear();
            }));
            let par: Option<gtk::Widget> = self.view.root().map(|r| r.upcast()).or_else(|| self.state.upgrade().map(|s| s.window.clone().upcast()));
            dlg.present(par.as_ref());
        };
    }
}

methods! {
    fn nearest_char_for_drag(text: &PageText, x: f64, y: f64) -> Option<usize> = {
        if !text.has_boxes() || text.lines.is_empty() || !x.is_finite() || !y.is_finite() { return None; }
        let dist = |v: f64, lo: f64, hi: f64| if v < lo { lo - v } else if v > hi { v - hi } else { 0.0 };
        let line = text.lines.iter().filter(|l| l.bbox.2 > l.bbox.0 && l.bbox.3 > l.bbox.1).min_by(|a, b| {
            dist(y, a.bbox.1, a.bbox.3).total_cmp(&dist(y, b.bbox.1, b.bbox.3))
                .then_with(|| dist(x, a.bbox.0, a.bbox.2).total_cmp(&dist(x, b.bbox.0, b.bbox.2)))
        })?;
        if x <= line.bbox.0 { return Some(line.start); }
        if x >= line.bbox.2 { return Some(line.end.saturating_sub(1).max(line.start)); }
        (line.start..line.end)
            .filter(|&i| text.boxes[i].2 > text.boxes[i].0 || text.boxes[i].3 > text.boxes[i].1)
            .min_by(|&i, &j| (x - 0.5 * (text.boxes[i].0 + text.boxes[i].2)).abs().total_cmp(&(x - 0.5 * (text.boxes[j].0 + text.boxes[j].2)).abs()))
            .or(Some(line.start))
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nearest_char_and_truncate() {
        let (mut chars, mut boxes) = (Vec::new(), Vec::new());
        for (row, line) in ["Hello world", "Second line"].iter().enumerate() {
            let y1 = 100.0 + row as f64 * 20.0;
            for (col, ch) in line.chars().enumerate() {
                chars.push(ch);
                boxes.push((
                    50.0 + col as f64 * 6.0,
                    y1,
                    56.0 + col as f64 * 6.0,
                    y1 + 10.0,
                ));
            }
            if row == 0 {
                chars.push('\n');
                boxes.push((0.0, 0.0, 0.0, 0.0));
            }
        }
        let t = PageText::from_parts(chars, boxes);
        assert_eq!(
            (
                nearest_char_for_drag(&t, 5.0, 105.0),
                nearest_char_for_drag(&t, 500.0, 105.0),
                nearest_char_for_drag(&t, 500.0, 200.0),
                nearest_char_for_drag(&t, 10.0, 125.0)
            ),
            (Some(0), Some(10), Some(22), Some(12)),
        );
        assert_eq!(
            truncate_ellipsis("10.1007/very-long-doi-identifier-string", 12),
            "10.1007/ver…"
        );
    }
}
