//! Detaches the PDF preview pane into its own `adw::Window` and re-attaches it on demand.

use super::pdf_view::ChangedId;
use super::{add_shortcut, with};
use crate::weak_cb;
use crate::window::WindowState;
use adw::prelude::*;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::Duration;

pub const ANCHOR_HOLD: Duration = Duration::from_millis(1500);
const DEFAULT_SIZE: (i32, i32) = (720, 900);
const SHARED_ACTIONS: &str = "pdf-zoom-in pdf-zoom-out pdf-fit-width pdf-fit-page pdf-zoom-reset \
    pdf-zoom-set pdf-open-external pdf-show-in-folder pdf-invert pdf-trim-margins \
    pdf-goto-theorem pdf-open-reference pdf-detach pdf-search toggle-pdf-sidebar \
    sync-forward sync-inverse goto-back build stop-build save";

#[derive(Default)]
struct Detach {
    window: RefCell<Option<adw::Window>>,
    size: Cell<(i32, i32)>,
    attaching: Cell<bool>,
    pane_handler: RefCell<Option<glib::SignalHandlerId>>,
    title_handler: Cell<Option<ChangedId>>,
}

thread_local! {
    static WINDOWS: RefCell<Vec<(Weak<WindowState>, Rc<Detach>)>> = const { RefCell::new(Vec::new()) };
}

methods! {
    fn detach_of(state: &WindowState) -> Option<Rc<Detach>> = WINDOWS.with_borrow_mut(|ws| {
        ws.retain(|(w, _)| w.strong_count() > 0);
        ws.iter().find(|(w, _)| std::ptr::eq(w.as_ptr(), state)).map(|(_, d)| d.clone())
    });
    pub fn install(state: &Rc<WindowState>) = {
        let d = Rc::new(Detach { size: Cell::new(DEFAULT_SIZE), ..Default::default() });
        WINDOWS.with_borrow_mut(|w| w.push((Rc::downgrade(state), d.clone())));
        state.window.connect_unrealize(weak_cb!(&d, |d, _w| with(d.window.take(), |win| { d.attaching.set(true); win.destroy(); })));
    };
    pub fn set_detached(state: &Rc<WindowState>, detached: bool) -> bool = {
        let Some(d) = detach_of(state) else { return false };
        if detached == d.window.borrow().is_some() { if detached { present(state); } return detached; }
        if detached { detach_now(state, &d) } else { attach_now(state, &d) }
        is_detached(state)
    };
    pub fn is_detached(state: &WindowState) -> bool = detach_of(state).is_some_and(|d| d.window.borrow().is_some());
    pub fn window(state: &WindowState) -> Option<adw::Window> = detach_of(state)?.window.borrow().clone();
    pub fn present(state: &WindowState) = with(window(state), |w| w.present());
    fn remember_size(d: &Detach, w: &adw::Window) = { let (ww, hh) = (w.default_width(), w.default_height()); if ww > 0 && hh > 0 { d.size.set((ww, hh)); } };
    fn update_title(win: &adw::Window, title: &adw::WindowTitle, pdf: Option<&std::path::Path>) = {
        let name = pdf.and_then(|p| p.file_name()).map_or_else(|| "PDF Preview".into(), |n| n.to_string_lossy().into_owned());
        set! { title => set_title(&name), set_subtitle(&pdf.and_then(|p| p.parent()).map_or_else(String::new, crate::fsutil::tilde_path)) };
        win.set_title(Some(&format!("{name} – Lemma")));
    };
}

fn detach_now(state: &Rc<WindowState>, detach: &Rc<Detach>) {
    let Some(content) = state.pdf_pane.child() else {
        return;
    };
    let view = state.pdf.get().map(|p| p.view().clone());
    let anchor = view.as_ref().and_then(|v| v.anchor());
    if GtkWindowExt::focus(&state.window).is_some_and(|f| f == content || f.is_ancestor(&content)) {
        match state.active_editor() {
            Some(ed) => {
                ed.view().grab_focus();
            }
            None => GtkWindowExt::set_focus(&state.window, None::<&gtk::Widget>),
        }
    }
    set! { state.pdf_pane => set_child(None::<&gtk::Widget>), set_visible(false) };

    let title = adw::WindowTitle::new("PDF Preview", "");
    let bc = build! { adw::ButtonContent; icon_name: "view-dual-symbolic", label: "_Attach", use_underline: true };
    let attach = build! { gtk::Button; child: &bc, tooltip_text: "Show the PDF in the Main Window Again", action_name: "win.pdf-detach" };
    let header = build! { adw::HeaderBar; title_widget: &title };
    header.pack_start(&attach);
    let tv = adw::ToolbarView::new();
    set! { tv => add_top_bar(&header), set_content(Some(&content)) };
    let (w, h) = detach.size.get();
    let win = build! { adw::Window; application: &state.app, title: "PDF Preview – Lemma", default_width: w, default_height: h, content: &tv };
    win.add_css_class("lemma-pdf-window");
    update_title(
        &win,
        &title,
        state.pdf.get().and_then(|p| p.pdf()).as_deref(),
    );

    let acts = gio::SimpleActionGroup::new();
    for name in SHARED_ACTIONS.split_whitespace() {
        with(state.window.lookup_action(name), |a| acts.add_action(&a));
    }
    win.insert_action_group("win", Some(&acts));
    let (keys, ws) = (gtk::ShortcutController::new(), Rc::downgrade(state));
    add_shortcut(&keys, "<Control>f", move |_| {
        with(ws.upgrade(), |s| super::search::show(&s));
        glib::Propagation::Stop
    });
    win.add_controller(keys);

    let ws = Rc::downgrade(state);
    win.connect_close_request(move |_| {
        if let Some(s) = ws.upgrade()
            && let Some(d) = detach_of(&s)
            && !d.attaching.get()
        {
            attach_now(&s, &d);
            with(
                s.window
                    .lookup_action("pdf-detach")
                    .and_downcast::<gio::SimpleAction>(),
                |a| a.set_state(&false.into()),
            );
        }
        glib::Propagation::Proceed
    });
    win.connect_default_width_notify(weak_cb!(detach, |d, w| remember_size(&d, w)));
    win.connect_default_height_notify(weak_cb!(detach, |d, w| remember_size(&d, w)));
    if let Some(v) = &view {
        let (ws, t, ww, lg) = (
            Rc::downgrade(state),
            title.clone(),
            win.downgrade(),
            Cell::new(v.generation()),
        );
        let h = v.connect_changed(move |v| {
            let g = v.generation();
            if lg.replace(g) != g
                && let (Some(s), Some(w)) = (ws.upgrade(), ww.upgrade())
            {
                update_title(&w, &t, s.pdf.get().and_then(|p| p.pdf()).as_deref());
            }
        });
        with(detach.title_handler.replace(Some(h)), |old| {
            v.disconnect_changed(old)
        });
    }
    let ws = Rc::downgrade(state);
    let h = state.pdf_pane.connect_visible_notify(move |p| {
        if p.is_visible() {
            let ws = ws.clone();
            glib::idle_add_local_once(move || {
                if let Some(s) = ws.upgrade()
                    && is_detached(&s)
                {
                    s.pdf_pane.set_visible(false);
                    present(&s);
                }
            });
        }
    });
    detach.pane_handler.replace(Some(h));
    detach.window.replace(Some(win.clone()));
    win.present();
    if let Some(v) = &view {
        v.grab_focus();
        with(anchor, |a| v.hold_anchor(a, ANCHOR_HOLD));
    }
}

fn attach_now(state: &Rc<WindowState>, detach: &Rc<Detach>) {
    let Some(win) = detach.window.take() else {
        return;
    };
    with(detach.pane_handler.take(), |h| state.pdf_pane.disconnect(h));
    let view = state.pdf.get().map(|p| p.view().clone());
    if let (Some(v), Some(h)) = (&view, detach.title_handler.take()) {
        v.disconnect_changed(h);
    }
    let anchor = view.as_ref().and_then(|v| v.anchor());
    let tv = win.content().and_downcast::<adw::ToolbarView>();
    let content = tv.as_ref().and_then(|t| t.content());
    GtkWindowExt::set_focus(&win, None::<&gtk::Widget>);
    with(tv, |tv| tv.set_content(None::<&gtk::Widget>));
    with(content.as_ref(), |c| state.pdf_pane.set_child(Some(c)));
    state.pdf_pane.set_visible(true);
    detach.attaching.set(true);
    win.destroy();
    detach.attaching.set(false);
    if let (Some(v), Some(a)) = (view, anchor) {
        v.hold_anchor(a, ANCHOR_HOLD);
    }
}
