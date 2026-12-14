//! Hover popover registry for references, citations, macros, and math preview.

use super::{Editor, TexView, TextPoint, Trigger, keys};
use crate::ui::{Debouncer, SignalGroup};
use crate::{weak_cb, window::WindowState};
use gtk::prelude::*;
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::ops::{Deref, Range};
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

pub const PRIORITY_REFS: i32 = 200;
pub const PRIORITY_MATH: i32 = 100;
pub const PRIORITY_HIDE_KEYS: i32 = 1000;
pub const LEAVE_GRACE: Duration = Duration::from_millis(250);
pub const SPINNER_DELAY: Duration = Duration::from_millis(300);
pub const MIN_DELAY: Duration = Duration::from_millis(50);
pub const MAX_CONTENT_WIDTH: i32 = 640;
pub const MAX_CONTENT_HEIGHT: i32 = 420;
pub const CSS_CLASS: &str = "lemma-hover";

macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let w = $w; $(w.$m($($a),*);)* w }};
}

pub type PendingContent = Pin<Box<dyn Future<Output = Option<HoverContent>>>>;
pub enum HoverContent {
    Markup(String),
    Widget(gtk::Widget),
    Pending(PendingContent),
}
#[rustfmt::skip]
impl HoverContent {
    pub fn text(t: &str) -> Self { Self::Markup(glib::markup_escape_text(t).to_string()) }
    pub fn pending(f: impl Future<Output = Option<HoverContent>> + 'static) -> Self { Self::Pending(Box::pin(f)) }
}
impl std::fmt::Debug for HoverContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Markup(m) => f.debug_tuple("Markup").field(m).finish(),
            Self::Widget(w) => f.debug_tuple("Widget").field(&w.type_().name()).finish(),
            Self::Pending(_) => f.write_str("Pending(..)"),
        }
    }
}

pub struct HoverCtx {
    pub at: TextPoint,
    pub trigger: Trigger,
    range: RefCell<Option<Range<usize>>>,
}
#[rustfmt::skip]
impl HoverCtx {
    pub fn new(at: TextPoint, trigger: Trigger) -> Self { Self { at, trigger, range: RefCell::new(None) } }
    pub fn set_range(&self, r: Range<usize>) { self.range.replace(Some(r)); }
    pub fn range(&self) -> Range<usize> {
        self.range.borrow().clone().filter(|r| r.start <= self.at.offset && self.at.offset <= r.end).unwrap_or_else(|| self.at.anchor())
    }
}
impl Deref for HoverCtx {
    type Target = TextPoint;
    fn deref(&self) -> &TextPoint {
        &self.at
    }
}

pub type Provider = dyn Fn(&HoverCtx) -> Option<HoverContent>;
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProviderId(u64);

#[derive(Clone)]
struct Shown(Range<usize>, Trigger, usize);
#[derive(Clone)]
struct Popover(gtk::Popover, gtk::ScrolledWindow);

#[derive(Default)]
#[rustfmt::skip]
struct VhState {
    providers: Vec<(i32, ProviderId, Rc<Provider>)>, next_id: u64,
    popover: Option<Popover>, shown: Option<Shown>, epoch: u64,
    task: Option<glib::JoinHandle<()>>, leave_timer: Option<glib::SourceId>,
    pointer: Option<(f64, f64)>, last_motion: Option<Instant>, last_interrupt: Option<Instant>,
    in_popover: bool, ctrls: Vec<gtk::EventController>, sigs: SignalGroup, key_handler: Option<keys::HandlerId>,
}

#[rustfmt::skip]
struct ViewHover {
    view: glib::WeakRef<TexView>, editor: Weak<Editor>, state: Weak<WindowState>,
    dwell: Debouncer, spinner: Debouncer, st: RefCell<VhState>,
}

thread_local! { static VIEWS: RefCell<Vec<Rc<ViewHover>>> = const { RefCell::new(Vec::new()) }; }
#[rustfmt::skip]
fn lookup(v: &TexView) -> Option<Rc<ViewHover>> { VIEWS.with_borrow(|vs| vs.iter().find(|h| h.view.upgrade().as_ref() == Some(v)).cloned()) }

#[rustfmt::skip]
pub fn register(view: &TexView, prio: i32, p: impl Fn(&HoverCtx) -> Option<HoverContent> + 'static) -> Option<ProviderId> {
    let vh = lookup(view)?;
    let mut s = vh.st.borrow_mut();
    s.next_id += 1;
    let id = ProviderId(s.next_id);
    let at = s.providers.iter().position(|(k, _, _)| *k < prio).unwrap_or(s.providers.len());
    s.providers.insert(at, (prio, id, Rc::new(p)));
    Some(id)
}
#[rustfmt::skip]
pub fn unregister(view: &TexView, id: ProviderId) { if let Some(vh) = lookup(view) { vh.st.borrow_mut().providers.retain(|(_, i, _)| *i != id); } }
#[rustfmt::skip]
pub fn provider_count(view: &TexView) -> usize { lookup(view).map_or(0, |vh| vh.st.borrow().providers.len()) }
#[rustfmt::skip]
pub fn query(view: &TexView, ctx: &HoverCtx) -> Option<HoverContent> { let vh = lookup(view)?; query_providers(&vh, ctx) }
#[rustfmt::skip]
fn query_providers(vh: &ViewHover, ctx: &HoverCtx) -> Option<HoverContent> {
    let ps: Vec<Rc<Provider>> = vh.st.borrow().providers.iter().map(|(_, _, p)| p.clone()).collect();
    ps.iter().find_map(|p| p(ctx))
}

#[rustfmt::skip]
pub fn show_at(ed: &Editor, offset: usize, trigger: Trigger) -> bool { lookup(ed.view()).is_some_and(|vh| request(&vh, offset, trigger)) }
#[rustfmt::skip]
pub fn show_at_cursor(st: &Rc<WindowState>) -> bool {
    let (Some(ed), Some(vh)) = (st.active_editor(), st.active_editor().and_then(|e| lookup(e.view()))) else { return false };
    ed.view().scroll_mark_onscreen(&ed.buffer().get_insert());
    let c = ed.cursor_offset();
    if request(&vh, c, Trigger::Keyboard) || char_before(&ed, c).is_some_and(|b| request(&vh, b, Trigger::Keyboard)) { return true; }
    ed.view().error_bell();
    false
}
#[rustfmt::skip]
pub(crate) fn char_before(ed: &Editor, offset: usize) -> Option<usize> {
    let mut it = ed.document().iter_at_byte(offset)?;
    if !it.backward_char() { return None; }
    let c = it.char();
    (c != '\n').then(|| offset.checked_sub(c.len_utf8())).flatten()
}
#[rustfmt::skip]
pub(crate) fn refit(view: &TexView) {
    if let Some(p) = lookup(view).and_then(|vh| vh.st.borrow().popover.clone()) && let Some(c) = scrolled_child(&p.1) { fit_scroller(&p.1, &c); }
}
#[rustfmt::skip]
pub fn hide(view: &TexView) { if let Some(vh) = lookup(view) { hide_now(&vh); } }
#[rustfmt::skip]
pub fn popover(view: &TexView) -> Option<gtk::Popover> { lookup(view)?.st.borrow().popover.as_ref().map(|p| p.0.clone()) }
#[rustfmt::skip]
pub fn is_shown(view: &TexView) -> bool { lookup(view).is_some_and(|vh| vh.st.borrow().shown.is_some()) }
#[rustfmt::skip]
pub fn shown_range(view: &TexView) -> Option<(Range<usize>, Trigger)> { lookup(view)?.st.borrow().shown.as_ref().map(|s| (s.0.clone(), s.1)) }
#[rustfmt::skip]
pub fn shown_widget(view: &TexView) -> Option<gtk::Widget> {
    let p = lookup(view)?.st.borrow().popover.clone()?;
    p.0.is_visible().then(|| scrolled_child(&p.1)).flatten()
}
#[rustfmt::skip]
fn scrolled_child(sc: &gtk::ScrolledWindow) -> Option<gtk::Widget> {
    let c = sc.child()?;
    match c.downcast::<gtk::Viewport>() { Ok(vp) => vp.child(), Err(c) => Some(c) }
}

#[rustfmt::skip]
fn request(vh: &Rc<ViewHover>, offset: usize, trigger: Trigger) -> bool {
    let Some(ed) = vh.editor.upgrade() else { return false };
    let Some(at) = TextPoint::new(ed.document(), offset) else { return false };
    let ctx = HoverCtx::new(at, trigger);
    let Some(content) = query_providers(vh, &ctx) else { return false };
    cancel_pending(vh);
    vh.st.borrow_mut().shown = Some(Shown(ctx.range(), trigger, offset));
    match content {
        HoverContent::Pending(fut) => {
            let epoch = vh.st.borrow().epoch;
            let w = Rc::downgrade(vh);
            vh.spinner.trigger(SPINNER_DELAY, move || {
                if let Some(vh) = w.upgrade().filter(|v| v.st.borrow().epoch == epoch) { present(&vh, spinner()); }
            });
            let w = Rc::downgrade(vh);
            let h = glib::spawn_future_local(async move {
                let mut c = fut.await;
                while let Some(HoverContent::Pending(n)) = c { c = n.await; }
                let Some(vh) = w.upgrade().filter(|v| v.st.borrow().epoch == epoch) else { return };
                vh.spinner.cancel();
                vh.st.borrow_mut().task = None;
                match c {
                    Some(HoverContent::Markup(m)) => present(&vh, markup_label(&m)),
                    Some(HoverContent::Widget(w)) => present(&vh, w),
                    _ => hide_now(&vh),
                }
            });
            vh.st.borrow_mut().task = Some(h);
        }
        HoverContent::Markup(m) => present(vh, markup_label(&m)),
        HoverContent::Widget(w) => present(vh, w),
    }
    true
}

#[rustfmt::skip]
fn present(vh: &Rc<ViewHover>, child: gtk::Widget) {
    let (Some(ed), Some(view)) = (vh.editor.upgrade(), vh.view.upgrade()) else { return };
    let Some(sh) = vh.st.borrow().shown.clone() else { return };
    let Some(r) = ed.range_rect(sh.0, sh.2).and_then(|r| clamp_to_view(r, view.width(), view.height())) else { return hide_now(vh); };
    let p = ensure_popover(vh, &view);
    if scrolled_child(&p.1).as_ref() != Some(&child) {
        if child.parent().is_some() {
            tracing::warn!("a hover provider gave a {} that is shown elsewhere", child.type_().name());
            return hide_now(vh);
        }
        p.1.set_child(Some(&child));
        fit_scroller(&p.1, &child);
    }
    p.0.set_pointing_to(Some(&r));
    if !p.0.is_visible() {
        if cfg!(windows) && p.0.is_realized() { WidgetExt::unrealize(&p.0); }
        p.0.popup();
    }
}

#[rustfmt::skip]
fn fit_scroller(sc: &gtk::ScrolledWindow, child: &gtk::Widget) {
    let (mw, w, _, _) = child.measure(gtk::Orientation::Horizontal, -1);
    let (_, h, _, _) = child.measure(gtk::Orientation::Vertical, w.min(MAX_CONTENT_WIDTH).max(mw));
    let pol = |f| if f { gtk::PolicyType::Never } else { gtk::PolicyType::Automatic };
    sc.set_policy(pol(w <= MAX_CONTENT_WIDTH), pol(h <= MAX_CONTENT_HEIGHT));
}

#[rustfmt::skip]
fn clamp_to_view(r: gtk::gdk::Rectangle, w: i32, h: i32) -> Option<gtk::gdk::Rectangle> {
    let ((x0, y0), (x1, y1)) = ((r.x().max(0), r.y().max(0)), ((r.x() + r.width()).min(w), (r.y() + r.height()).min(h)));
    (x1 > x0 && y1 > y0).then(|| gtk::gdk::Rectangle::new(x0, y0, x1 - x0, y1 - y0))
}

#[rustfmt::skip]
fn ensure_popover(vh: &Rc<ViewHover>, view: &TexView) -> Popover {
    if let Some(p) = vh.st.borrow().popover.clone() { return p; }
    let sc = set!(gtk::ScrolledWindow::new();
        set_propagate_natural_width(true), set_propagate_natural_height(true),
        set_max_content_width(MAX_CONTENT_WIDTH), set_max_content_height(MAX_CONTENT_HEIGHT),
        set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic), set_can_focus(false));
    let pop = set!(gtk::Popover::new();
        set_child(Some(&sc)), set_autohide(false), set_has_arrow(true),
        set_position(gtk::PositionType::Top), set_can_focus(false), set_focusable(false), add_css_class(CSS_CLASS));
    view.adopt_popover(&pop);
    let m = gtk::EventControllerMotion::new();
    m.connect_enter(weak_cb!(vh, |vh, _, _, _| {
        let mut s = vh.st.borrow_mut(); s.in_popover = true;
        if let Some(t) = s.leave_timer.take() { t.remove(); }
    }));
    m.connect_leave(weak_cb!(vh, |vh, _| { vh.st.borrow_mut().in_popover = false; start_leave_grace(&vh); }));
    pop.add_controller(m);
    let p = Popover(pop, sc);
    vh.st.borrow_mut().popover = Some(p.clone());
    p
}

#[rustfmt::skip]
fn markup_label(markup: &str) -> gtk::Widget {
    let ok = pango::parse_markup(markup, '\0').is_ok();
    if !ok { tracing::warn!("a hover provider gave invalid markup: {markup:?}"); }
    let l = set!(gtk::Label::new(None);
        set_wrap(true), set_wrap_mode(pango::WrapMode::WordChar), set_max_width_chars(72),
        set_xalign(0.0), set_yalign(0.0), set_selectable(false), set_can_focus(false), add_css_class("lemma-hover-text"));
    if ok { l.set_markup(markup) } else { l.set_text(markup) };
    l.upcast()
}

#[rustfmt::skip]
fn spinner() -> gtk::Widget {
    set!(adw::Spinner::new(); set_size_request(24, 24), set_margin_top(4), set_margin_bottom(4), set_margin_start(4), set_margin_end(4)).upcast()
}

#[rustfmt::skip]
fn cancel_pending(vh: &ViewHover) {
    vh.spinner.cancel();
    let mut s = vh.st.borrow_mut();
    s.epoch += 1;
    if let Some(t) = s.task.take() { t.abort(); }
}

#[rustfmt::skip]
fn hide_now(vh: &ViewHover) {
    cancel_pending(vh);
    let pop = {
        let mut s = vh.st.borrow_mut();
        if let Some(t) = s.leave_timer.take() { t.remove(); }
        s.shown = None; s.in_popover = false;
        s.popover.as_ref().map(|p| p.0.clone())
    };
    if let Some(p) = pop.filter(|p| p.is_visible()) { p.popdown(); }
}

#[rustfmt::skip]
fn delay(vh: &ViewHover) -> Duration { Duration::from_millis(u64::from(vh.state.upgrade().map_or(300, |s| s.config.preview.delay_ms))).max(MIN_DELAY) }
#[rustfmt::skip]
fn pointer_enabled(vh: &ViewHover) -> bool { vh.state.upgrade().is_some_and(|s| s.config.editor.hover) }
#[rustfmt::skip]
pub fn pointer_moved(view: &TexView, x: f64, y: f64) { if let Some(vh) = lookup(view) { on_motion(&vh, x, y); } }
#[rustfmt::skip]
pub fn pointer_left(view: &TexView) { if let Some(vh) = lookup(view) { on_leave(&vh); } }

#[rustfmt::skip]
fn on_motion(vh: &Rc<ViewHover>, x: f64, y: f64) {
    let sh = {
        let mut s = vh.st.borrow_mut();
        if s.pointer == Some((x, y)) { return; }
        s.pointer = Some((x, y)); s.last_motion = Some(Instant::now());
        s.shown.clone().filter(|sh| sh.1 == Trigger::Pointer)
    };
    if let Some(sh) = sh {
        if vh.editor.upgrade().and_then(|e| e.offset_at_point(x, y)).is_some_and(|o| sh.0.contains(&o)) {
            if let Some(t) = vh.st.borrow_mut().leave_timer.take() { t.remove(); }
            return;
        }
        start_leave_grace(vh);
    }
    if pointer_enabled(vh) {
        let w = Rc::downgrade(vh);
        vh.dwell.trigger(delay(vh), move || { if let Some(vh) = w.upgrade() { dwelled(&vh); } });
    }
}

#[rustfmt::skip]
fn on_leave(vh: &Rc<ViewHover>) {
    vh.dwell.cancel();
    let ptr = { let mut s = vh.st.borrow_mut(); s.pointer = None; s.shown.as_ref().is_some_and(|sh| sh.1 == Trigger::Pointer) };
    if ptr { start_leave_grace(vh); }
}

#[rustfmt::skip]
fn dwelled(vh: &Rc<ViewHover>) {
    let ptr = {
        let s = vh.st.borrow();
        if let (Some(i), Some(m)) = (s.last_interrupt, s.last_motion) && i >= m { return; }
        s.pointer
    };
    let (Some((x, y)), Some(ed), Some(v)) = (ptr, vh.editor.upgrade(), vh.view.upgrade()) else { return };
    if !v.is_mapped() || !pointer_enabled(vh) { return; }
    let Some(off) = ed.offset_at_point(x, y) else { return };
    if !vh.st.borrow().shown.as_ref().is_some_and(|s| s.1 == Trigger::Pointer && s.0.contains(&off)) { request(vh, off, Trigger::Pointer); }
}

#[rustfmt::skip]
fn start_leave_grace(vh: &Rc<ViewHover>) {
    if vh.st.borrow().leave_timer.is_some() { return; }
    let w = Rc::downgrade(vh);
    let id = glib::timeout_add_local_once(LEAVE_GRACE, move || {
        let Some(vh) = w.upgrade() else { return };
        let (in_p, sh, ptr) = {
            let mut s = vh.st.borrow_mut(); s.leave_timer = None;
            (s.in_popover, s.shown.clone().filter(|sh| sh.1 == Trigger::Pointer), s.pointer)
        };
        let Some(sh) = sh.filter(|_| !in_p) else { return };
        let inside = matches!((ptr, vh.editor.upgrade()), (Some((x, y)), Some(e)) if e.offset_at_point(x, y).is_some_and(|o| sh.0.contains(&o)));
        if !inside { hide_now(&vh); }
    });
    vh.st.borrow_mut().leave_timer = Some(id);
}

#[rustfmt::skip]
fn interrupt(vh: &ViewHover) {
    vh.dwell.cancel();
    let shown = { let mut s = vh.st.borrow_mut(); s.last_interrupt = Some(Instant::now()); s.shown.is_some() };
    if shown { hide_now(vh); }
}

#[rustfmt::skip]
pub fn attach(st: &Rc<WindowState>, ed: &Rc<Editor>) {
    let view = ed.view();
    if lookup(view).is_some() { return; }
    let vh = Rc::new(ViewHover {
        view: view.downgrade(), editor: Rc::downgrade(ed), state: Rc::downgrade(st),
        dwell: Debouncer::new(), spinner: Debouncer::new(), st: RefCell::default(),
    });
    VIEWS.with_borrow_mut(|vs| { vs.retain(|v| v.view.upgrade().is_some()); vs.push(vh.clone()); });

    let m = set!(gtk::EventControllerMotion::new(); set_name(Some("lemma-hover-motion")));
    m.connect_motion(weak_cb!(&vh, |vh, c, x, y| {
        use gtk::gdk::ModifierType as M;
        if c.current_event_state().intersects(M::BUTTON1_MASK | M::BUTTON2_MASK | M::BUTTON3_MASK) {
            { let mut s = vh.st.borrow_mut(); s.pointer = Some((x, y)); s.last_motion = Some(Instant::now()); }
            interrupt(&vh);
        } else { on_motion(&vh, x, y); }
    }));
    m.connect_leave(weak_cb!(&vh, |vh, _| on_leave(&vh)));
    let cl = set!(gtk::GestureClick::new(); set_name(Some("lemma-hover-click")), set_button(0), set_propagation_phase(gtk::PropagationPhase::Capture));
    cl.connect_pressed(weak_cb!(&vh, |vh, _, _, _, _| interrupt(&vh)));
    let ctrls: Vec<gtk::EventController> = vec![m.upcast(), cl.upcast()];
    ctrls.iter().for_each(|c| view.add_controller(c.clone()));
    let w = Rc::downgrade(&vh);
    let kh = keys::register(view, PRIORITY_HIDE_KEYS, move |ev, _| {
        if let Some(vh) = w.upgrade() && keys::key_name(ev.keyval, ev.state).is_some() { interrupt(&vh); }
        glib::Propagation::Proceed
    });

    {
        let mut s = vh.st.borrow_mut();
        (s.ctrls, s.key_handler) = (ctrls, kh);
        let b = ed.buffer();
        let id = b.connect_changed(weak_cb!(&vh, |vh, _| interrupt(&vh)));
        s.sigs.push(b, id);
        for a in [view.vadjustment(), view.hadjustment()].into_iter().flatten() {
            let (last, w) = (Cell::new(a.value()), Rc::downgrade(&vh));
            let id = a.connect_value_changed(move |a| {
                let now = a.value();
                if (now - last.replace(now)).abs() >= 0.5 && let Some(vh) = w.upgrade() { interrupt(&vh); }
            });
            s.sigs.push(&a, id);
        }
        let i1 = view.connect_has_focus_notify(weak_cb!(&vh, |vh, v| {
            if !v.has_focus() && vh.st.borrow().shown.as_ref().is_some_and(|sh| sh.1 == Trigger::Keyboard) { hide_now(&vh); }
        }));
        let i2 = view.connect_unmap(weak_cb!(&vh, |vh, _| { vh.dwell.cancel(); hide_now(&vh); }));
        s.sigs.push(view, i1); s.sigs.push(view, i2);
    }

    let wst = Rc::downgrade(st);
    let id = register(view, PRIORITY_REFS, move |ctx| crate::labels::resolve::hover_content(&wst.upgrade()?, ctx));
    crate::labels::remember_tools(view, id, None);
}

#[rustfmt::skip]
pub fn detach(_st: &Rc<WindowState>, ed: &Rc<Editor>) {
    let view = ed.view();
    let Some(vh) = lookup(view) else { return };
    VIEWS.with_borrow_mut(|vs| vs.retain(|v| !Rc::ptr_eq(v, &vh)));
    hide_now(&vh);
    vh.dwell.cancel();
    let (ctrls, kh, pop) = {
        let mut s = vh.st.borrow_mut(); s.providers.clear(); s.sigs.clear();
        (std::mem::take(&mut s.ctrls), s.key_handler.take(), s.popover.take())
    };
    ctrls.iter().for_each(|c| view.remove_controller(c));
    if let Some(id) = kh { keys::unregister(view, id); }
    if let Some(p) = pop { p.0.unparent(); }
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::clamp_to_view;
    use gtk::gdk::Rectangle;
    #[test]
    fn rectangles_are_cut_to_the_view() {
        let r = Rectangle::new;
        for (a, b) in [
            (r(10, 20, 30, 18), Some(r(10, 20, 30, 18))), (r(-5, 590, 30, 18), Some(r(0, 590, 25, 10))),
            (r(198, -449, 35, 18), None), (r(10, 600, 30, 18), None), (r(800, 10, 30, 18), None),
        ] { assert_eq!(clamp_to_view(a, 800, 600), b); }
    }
}
