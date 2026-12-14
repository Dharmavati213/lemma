//! Go-to-definition resolver registry, Ctrl+click / hover link underline, landing flash, and jump list.

use super::{Editor, TexView, TextPoint, Trigger, VimMode, keys};
use crate::document::Document;
use crate::hooks::{HookId, Hooks};
use crate::{pdf::pdf_view::Reveal, ui::SignalGroup, weak_cb, window::WindowState};
use adw::prelude::*;
use gtk::gdk;
use sourceview5::prelude::*;
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::ops::{Deref, Range};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

pub const PRIORITY_REFS: i32 = 200;
pub const PRIORITY_BACK_KEY: i32 = 50;
pub const MAX_JUMPS: usize = 100;
pub const LINK_TAG: &str = "lemma-goto-link";
pub const FLASH_TAG: &str = "lemma-goto-flash";
const FLASH_DURATION: Duration = Duration::from_millis(400);

macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let w = $w; $(w.$m($($a),*);)* w }};
}

#[derive(Clone, Debug, PartialEq)]
#[rustfmt::skip]
pub enum GotoTarget {
    File { path: PathBuf, offset: usize },
    Line { path: PathBuf, line: u32, find: Option<String> },
    LineColumn { path: PathBuf, line: u32, column: Option<u32> },
    Pdf { page: u32, rect: (f64, f64, f64, f64) },
    External { path: PathBuf },
}

pub struct GotoCtx {
    pub at: TextPoint,
    pub trigger: Trigger,
}
impl Deref for GotoCtx {
    type Target = TextPoint;
    fn deref(&self) -> &TextPoint {
        &self.at
    }
}

pub type Resolver = dyn Fn(&GotoCtx) -> Option<GotoTarget>;
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ResolverId(u64);
type BackHandler = dyn Fn(&Rc<WindowState>) -> bool;
pub type LaunchHook = dyn Fn(&Path) -> bool;
pub type JumpList = Vec<(PathBuf, usize)>;

struct Jump(PathBuf, usize, Option<gtk::TextMark>);
#[rustfmt::skip]
impl Jump {
    fn offset(&self, st: &WindowState) -> usize {
        let open = st.workspace.get(&self.0).and_then(|d| Some((d.buffer()?, d)));
        match (&self.2, open) {
            (Some(m), Some((b, d))) if !m.is_deleted() && m.buffer().as_ref() == Some(b.upcast_ref()) => d.byte_offset(&b.iter_at_mark(m)),
            _ => self.1,
        }
    }
    fn release(self) {
        if let Some(m) = self.2 && !m.is_deleted() && let Some(b) = m.buffer() { b.delete_mark(&m); }
    }
}

#[rustfmt::skip]
struct Nav {
    window: Weak<WindowState>, back: RefCell<Vec<Jump>>, forward: RefCell<Vec<Jump>>,
    back_handlers: Hooks<BackHandler>, launch_hook: RefCell<Option<Box<LaunchHook>>>,
}

#[derive(Default)]
#[rustfmt::skip]
struct VgState {
    resolvers: Vec<(i32, ResolverId, Rc<Resolver>)>, next_id: u64,
    link: Option<Range<usize>>, link_ver: u64, pointer: Option<(f64, f64)>,
    flash_timer: Option<glib::SourceId>, ctrls: Vec<gtk::EventController>,
    sigs: SignalGroup, key_handler: Option<keys::HandlerId>,
}

#[rustfmt::skip]
struct ViewGoto {
    view: glib::WeakRef<TexView>, link_tag: gtk::TextTag, flash_tag: gtk::TextTag,
    applying: Cell<bool>, st: RefCell<VgState>,
}

thread_local! {
    static WINDOWS: RefCell<Vec<Rc<Nav>>> = const { RefCell::new(Vec::new()) };
    static VIEWS: RefCell<Vec<Rc<ViewGoto>>> = const { RefCell::new(Vec::new()) };
}

#[rustfmt::skip]
fn nav(st: &WindowState) -> Option<Rc<Nav>> {
    WINDOWS.with_borrow_mut(|ws| { ws.retain(|w| w.window.strong_count() > 0); ws.iter().find(|w| std::ptr::eq(w.window.as_ptr(), st)).cloned() })
}
#[rustfmt::skip]
fn lookup(v: &TexView) -> Option<Rc<ViewGoto>> {
    VIEWS.with_borrow(|vs| vs.iter().find(|g| g.view.upgrade().as_ref() == Some(v)).cloned())
}

#[rustfmt::skip]
pub fn register(view: &TexView, priority: i32, resolver: impl Fn(&GotoCtx) -> Option<GotoTarget> + 'static) -> Option<ResolverId> {
    let vg = lookup(view)?;
    let mut s = vg.st.borrow_mut();
    s.next_id += 1;
    let id = ResolverId(s.next_id);
    let at = s.resolvers.iter().position(|(p, _, _)| *p < priority).unwrap_or(s.resolvers.len());
    s.resolvers.insert(at, (priority, id, Rc::new(resolver)));
    Some(id)
}
#[rustfmt::skip]
pub fn unregister(view: &TexView, id: ResolverId) { if let Some(vg) = lookup(view) { vg.st.borrow_mut().resolvers.retain(|(_, i, _)| *i != id); } }
#[rustfmt::skip]
pub fn resolver_count(view: &TexView) -> usize { lookup(view).map_or(0, |vg| vg.st.borrow().resolvers.len()) }
#[rustfmt::skip]
pub fn resolve(view: &TexView, ctx: &GotoCtx) -> Option<GotoTarget> {
    let rs: Vec<Rc<Resolver>> = lookup(view)?.st.borrow().resolvers.iter().map(|(_, _, r)| r.clone()).collect();
    rs.iter().find_map(|r| r(ctx))
}
#[rustfmt::skip]
pub fn resolve_at(ed: &Editor, offset: usize, trigger: Trigger) -> Option<GotoTarget> {
    resolve(ed.view(), &GotoCtx { at: TextPoint::new(ed.document(), offset)?, trigger })
}
#[rustfmt::skip]
pub fn resolve_at_cursor(ed: &Editor) -> Option<GotoTarget> {
    let c = ed.cursor_offset();
    resolve_at(ed, c, Trigger::Keyboard).or_else(|| resolve_at(ed, super::hover::char_before(ed, c)?, Trigger::Keyboard))
}

#[rustfmt::skip]
pub fn goto_definition(st: &Rc<WindowState>) -> bool {
    let Some(ed) = st.active_editor() else { return false };
    let Some(t) = resolve_at_cursor(&ed) else { st.toast("Nothing to go to at the cursor"); return false; };
    spawn_navigate(st, t);
    true
}
#[rustfmt::skip]
pub fn ctrl_click(st: &Rc<WindowState>, ed: &Editor, offset: usize) -> bool {
    let Some(t) = resolve_at(ed, offset, Trigger::Pointer) else { return false };
    spawn_navigate(st, t);
    true
}
#[rustfmt::skip]
fn spawn_navigate(st: &Rc<WindowState>, target: GotoTarget) {
    let st = st.clone();
    glib::spawn_future_local(async move { if let Err(e) = navigate(&st, target).await { st.toast(&e); } });
}
#[rustfmt::skip]
pub fn navigate(st: &Rc<WindowState>, target: GotoTarget) -> impl Future<Output = Result<(), String>> + use<> {
    let st = st.clone();
    async move {
        let from = current_jump(&st);
        match (go(&st, &target).await, from) {
            (Ok(()), Some(f)) => {
                let moved = st.active_editor().is_none_or(|e| e.document().path() != f.0 || e.cursor_offset() != f.offset(&st));
                if moved && let Some(n) = nav(&st) {
                    push(&n.back, f);
                    n.forward.take().into_iter().for_each(Jump::release);
                } else { f.release(); }
                Ok(())
            }
            (r, f) => { if let Some(f) = f { f.release(); } r }
        }
    }
}
#[rustfmt::skip]
pub fn back(st: &Rc<WindowState>) -> bool {
    nav(st).is_some_and(|n| n.back_handlers.snapshot().iter().any(|h| h(st))) || step(st, true)
}
pub fn forward(st: &Rc<WindowState>) -> bool {
    step(st, false)
}

#[rustfmt::skip]
fn step(st: &Rc<WindowState>, backward: bool) -> bool {
    let Some(n) = nav(st) else { return false };
    let (from, to) = if backward { (&n.back, &n.forward) } else { (&n.forward, &n.back) };
    let Some(j) = from.borrow_mut().pop() else {
        if let Some(ed) = st.active_editor() { ed.view().error_bell(); }
        return false;
    };
    if let Some(here) = current_jump(st) { push(to, here); }
    let (offset, path) = (j.offset(st), j.0.clone());
    j.release();
    let st = st.clone();
    glib::spawn_future_local(async move { if let Err(e) = go(&st, &GotoTarget::File { path, offset }).await { st.toast(&e); } });
    true
}
#[rustfmt::skip]
fn push(list: &RefCell<Vec<Jump>>, j: Jump) {
    let mut l = list.borrow_mut();
    l.push(j);
    while l.len() > MAX_JUMPS { l.remove(0).release(); }
}
#[rustfmt::skip]
pub fn can_go_back(st: &WindowState) -> bool { nav(st).is_some_and(|n| !n.back.borrow().is_empty()) }
#[rustfmt::skip]
pub fn can_go_forward(st: &WindowState) -> bool { nav(st).is_some_and(|n| !n.forward.borrow().is_empty()) }
#[rustfmt::skip]
pub fn jumps(st: &WindowState) -> (JumpList, JumpList) {
    let Some(n) = nav(st) else { return (Vec::new(), Vec::new()) };
    let map = |l: &RefCell<Vec<Jump>>| l.borrow().iter().map(|j| (j.0.clone(), j.offset(st))).collect();
    (map(&n.back), map(&n.forward))
}
#[rustfmt::skip]
pub fn add_back_handler(st: &WindowState, h: impl Fn(&Rc<WindowState>) -> bool + 'static) -> Option<HookId> { Some(nav(st)?.back_handlers.add(Rc::new(h))) }
#[rustfmt::skip]
pub fn remove_back_handler(st: &WindowState, id: HookId) { if let Some(n) = nav(st) { n.back_handlers.remove(id); } }
#[rustfmt::skip]
pub fn set_launch_hook(st: &WindowState, hook: Option<Box<LaunchHook>>) { if let Some(n) = nav(st) { n.launch_hook.replace(hook); } }

#[rustfmt::skip]
fn current_jump(st: &WindowState) -> Option<Jump> {
    let ed = st.active_editor()?;
    let b = ed.buffer();
    let it = b.iter_at_mark(&b.get_insert());
    Some(Jump(ed.document().path().to_path_buf(), ed.document().byte_offset(&it), Some(b.create_mark(None, &it, true))))
}

#[rustfmt::skip]
async fn go(st: &Rc<WindowState>, target: &GotoTarget) -> Result<(), String> {
    match target {
        GotoTarget::File { path, offset } => show_offset(&st.open_file(path).await?, *offset),
        GotoTarget::Line { path, line, find } => { let ed = st.open_file(path).await?; show_offset(&ed, line_offset(&ed, *line, find.as_deref())); }
        GotoTarget::LineColumn { path, line, column } => { let ed = st.open_file(path).await?; show_offset(&ed, line_column_offset(&ed, *line, *column)); }
        GotoTarget::Pdf { page, rect } => {
            let pdf = st.pdf.get().ok_or("There is no PDF preview")?;
            if pdf.pdf().is_none() { return Err("There is no PDF to show yet; build the document first".into()); }
            st.pdf_pane.set_visible(true);
            pdf.view().flash_boxes(*page, &[*rect], Reveal::Always);
        }
        GotoTarget::External { path } => return open_external(st, path).await,
    }
    Ok(())
}

#[rustfmt::skip]
fn line_offset(ed: &Editor, line: u32, find: Option<&str>) -> usize {
    let doc = ed.document();
    let line = line.min(doc.line_index().line_count().saturating_sub(1));
    let txt = doc.line_text(line).unwrap_or_default();
    let c = txt.strip_suffix('\r').unwrap_or(&txt);
    let col = find.filter(|f| !f.is_empty()).and_then(|f| txt.find(f)).unwrap_or(c.len() - c.trim_start().len());
    doc.line_index().line_start(line) + col
}

#[rustfmt::skip]
pub fn last_line(doc: &Document) -> u32 {
    let idx = doc.line_index();
    let last = idx.line_count().saturating_sub(1);
    if last > 0 && idx.line_range(last).is_empty() { last - 1 } else { last }
}

#[rustfmt::skip]
fn line_column_offset(ed: &Editor, line: u32, col: Option<u32>) -> usize {
    let doc = ed.document();
    let line = line.min(last_line(doc));
    let Some(col) = col else { return line_offset(ed, line, None) };
    let Some(mut it) = i32::try_from(line).ok().and_then(|l| ed.buffer().iter_at_line(l)) else { return doc.line_index().line_start(line) };
    let (tab, mut vis) = (ed.view().tab_width().max(1), 0);
    while !it.ends_line() && vis < col {
        vis = if it.char() == '\t' { (vis / tab + 1) * tab } else { vis + 1 };
        it.forward_char();
    }
    doc.byte_offset(&it)
}

#[rustfmt::skip]
fn show_offset(ed: &Rc<Editor>, offset: usize) {
    ed.place_cursor_at(offset);
    let scroll = |e: &Rc<Editor>| e.view().scroll_to_mark(&e.buffer().get_insert(), 0.0, true, 0.0, 0.5);
    scroll(ed); ed.after_first_frame(scroll); flash_line(ed, offset); ed.view().grab_focus();
}

#[rustfmt::skip]
fn flash_line(ed: &Rc<Editor>, offset: usize) {
    if !gtk::Settings::default().is_some_and(|s| s.is_gtk_enable_animations()) { return; }
    let Some(vg) = lookup(ed.view()) else { return };
    let buf = ed.buffer();
    stop_flash(&vg, buf);
    let Some(it) = ed.iter_near(offset) else { return };
    let start = buf.iter_at_line(it.line()).unwrap_or(it);
    let mut end = start;
    if !end.ends_line() { end.forward_to_line_end(); }
    end.forward_char();
    let sm = adw::StyleManager::default();
    let (ac, peak) = (sm.accent_color_rgba(), if sm.is_dark() { 0.24 } else { 0.18 });
    let rgba = move |a| gdk::RGBA::new(ac.red(), ac.green(), ac.blue(), a);
    vg.flash_tag.set_paragraph_background_rgba(Some(&rgba(peak)));
    vg.applying.set(true); buf.apply_tag(&vg.flash_tag, &start, &end); vg.applying.set(false);
    let (t0, wvg, wb) = (Instant::now(), Rc::downgrade(&vg), buf.downgrade());
    let id = glib::timeout_add_local(Duration::from_millis(16), move || {
        let (Some(vg), Some(b)) = (wvg.upgrade(), wb.upgrade()) else { return glib::ControlFlow::Break };
        let dt = t0.elapsed();
        if dt >= FLASH_DURATION {
            vg.st.borrow_mut().flash_timer = None;
            super::remove_tag_everywhere(&b, &vg.flash_tag);
            return glib::ControlFlow::Break;
        }
        let u = 1.0 - dt.as_secs_f32() / FLASH_DURATION.as_secs_f32();
        vg.flash_tag.set_paragraph_background_rgba(Some(&rgba(peak * u * u)));
        glib::ControlFlow::Continue
    });
    vg.st.borrow_mut().flash_timer = Some(id);
}

#[rustfmt::skip]
fn stop_flash(vg: &ViewGoto, buf: &sourceview5::Buffer) {
    if let Some(id) = vg.st.borrow_mut().flash_timer.take() { id.remove(); }
    super::remove_tag_everywhere(buf, &vg.flash_tag);
}

#[rustfmt::skip]
fn ensure_tag(buf: &sourceview5::Buffer, name: &str, init: impl FnOnce(&gtk::TextTag)) -> gtk::TextTag {
    let tt = buf.tag_table();
    tt.lookup(name).unwrap_or_else(|| { let t = gtk::TextTag::new(Some(name)); init(&t); tt.add(&t); t })
}

#[rustfmt::skip]
async fn open_external(st: &Rc<WindowState>, path: &Path) -> Result<(), String> {
    if let Some(n) = nav(st) && let Some(h) = n.launch_hook.borrow().as_ref() {
        return if h(path) { Ok(()) } else { Err(format!("Could not open {}", path.display())) };
    }
    if !path.exists() { return Err(format!("{} does not exist", path.display())); }
    if st.scripted { return Err("Other applications are not started from scripted runs".into()); }
    let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into());
    let d = set!(adw::AlertDialog::new(Some(&format!("Open “{name}”?")), Some("It opens in the default application for this kind of file."));
        add_responses(&[("cancel", "_Cancel"), ("open", "_Open")]),
        set_response_appearance("open", adw::ResponseAppearance::Suggested),
        set_default_response(Some("open")), set_close_response("cancel"));
    if d.choose_future(Some(&st.window)).await != "open" { return Ok(()); }
    gtk::FileLauncher::new(Some(&gio::File::for_path(path))).launch_future(Some(&st.window)).await
        .map_err(|e| format!("Could not open “{name}”: {e}"))
}

#[rustfmt::skip]
fn ctrl_only(s: gdk::ModifierType) -> bool {
    use gdk::ModifierType as M;
    s & (M::CONTROL_MASK | M::SHIFT_MASK | M::ALT_MASK | M::SUPER_MASK | M::META_MASK) == M::CONTROL_MASK
}

#[rustfmt::skip]
pub fn pointer_moved(ed: &Editor, x: f64, y: f64, ctrl: bool) {
    let Some(vg) = lookup(ed.view()) else { return };
    vg.st.borrow_mut().pointer = Some((x, y));
    let off = ctrl.then(|| ed.offset_at_point(x, y)).flatten();
    if let Some(o) = off {
        let s = vg.st.borrow();
        if s.link_ver == ed.document().version() && s.link.as_ref().is_some_and(|r| r.contains(&o)) { return; }
    }
    let link = off.and_then(|o| {
        let at = TextPoint::new(ed.document(), o)?;
        let r = at.anchor();
        resolve(ed.view(), &GotoCtx { at, trigger: Trigger::Pointer }).map(|_| r)
    });
    set_link(&vg, ed, link);
}

#[rustfmt::skip]
pub fn link_range(view: &TexView) -> Option<Range<usize>> { lookup(view)?.st.borrow().link.clone() }

#[rustfmt::skip]
fn set_link(vg: &ViewGoto, ed: &Editor, link: Option<Range<usize>>) {
    let ver = ed.document().version();
    let had = {
        let mut s = vg.st.borrow_mut();
        if s.link == link && (link.is_none() || s.link_ver == ver) { return; }
        s.link_ver = ver;
        std::mem::replace(&mut s.link, link.clone()).is_some()
    };
    let buf = ed.buffer();
    if had { super::remove_tag_everywhere(buf, &vg.link_tag); }
    match link.and_then(|r| Some((ed.iter_near(r.start)?, ed.iter_near(r.end)?))) {
        Some((a, b)) => { vg.applying.set(true); buf.apply_tag(&vg.link_tag, &a, &b); vg.applying.set(false); ed.view().set_cursor_from_name(Some("pointer")); }
        None => ed.view().set_cursor_from_name(Some("text")),
    }
}

fn style_link_tag(t: &gtk::TextTag) {
    t.set_foreground_rgba(Some(&adw::StyleManager::default().accent_color_rgba()));
}

#[rustfmt::skip]
pub fn install(st: &Rc<WindowState>) {
    let n = Rc::new(Nav { window: Rc::downgrade(st), back: RefCell::default(), forward: RefCell::default(), back_handlers: Hooks::default(), launch_hook: RefCell::default() });
    WINDOWS.with_borrow_mut(|ws| { ws.retain(|w| w.window.strong_count() > 0); ws.push(n); });
}

#[rustfmt::skip]
pub fn attach(st: &Rc<WindowState>, ed: &Rc<Editor>) {
    let view = ed.view();
    if lookup(view).is_some() { return; }
    let buf = ed.buffer();
    let lt = ensure_tag(buf, LINK_TAG, |t| { t.set_underline(pango::Underline::Single); style_link_tag(t); });
    let ft = ensure_tag(buf, FLASH_TAG, |_| {});
    let vg = Rc::new(ViewGoto { view: view.downgrade(), link_tag: lt.clone(), flash_tag: ft.clone(), applying: Cell::new(false), st: RefCell::default() });
    VIEWS.with_borrow_mut(|vs| { vs.retain(|v| v.view.upgrade().is_some()); vs.push(vg.clone()); });

    let click = set!(gtk::GestureClick::new(); set_name(Some("lemma-goto-click")), set_button(gdk::BUTTON_PRIMARY), set_propagation_phase(gtk::PropagationPhase::Capture));
    let (wst, wed) = (Rc::downgrade(st), Rc::downgrade(ed));
    click.connect_pressed(move |g, n, x, y| {
        let (Some(st), Some(ed)) = (wst.upgrade(), wed.upgrade()) else { return };
        if n != 1 || !ctrl_only(g.current_event_state()) { return; }
        let Some(t) = ed.offset_at_point(x, y).and_then(|o| resolve_at(&ed, o, Trigger::Pointer)) else { return };
        g.set_state(gtk::EventSequenceState::Claimed);
        if let Some(vg) = lookup(ed.view()) { set_link(&vg, &ed, None); }
        glib::idle_add_local_once(move || spawn_navigate(&st, t));
    });
    let motion = set!(gtk::EventControllerMotion::new(); set_name(Some("lemma-goto-motion")));
    motion.connect_motion(weak_cb!(ed, |e, c, x, y| pointer_moved(&e, x, y, ctrl_only(c.current_event_state()))));
    motion.connect_leave(weak_cb!(ed, |e, _| if let Some(vg) = lookup(e.view()) { vg.st.borrow_mut().pointer = None; set_link(&vg, &e, None); }));

    let ckey = set!(gtk::EventControllerKey::new(); set_name(Some("lemma-goto-ctrl")), set_propagation_phase(gtk::PropagationPhase::Capture));
    let wed = Rc::downgrade(ed);
    ckey.connect_key_pressed(move |_, k, _, s| {
        if matches!(k, gdk::Key::Control_L | gdk::Key::Control_R)
            && let Some(e) = wed.upgrade()
            && let Some((x, y)) = lookup(e.view()).and_then(|g| g.st.borrow().pointer)
        {
            pointer_moved(&e, x, y, ctrl_only(s | gdk::ModifierType::CONTROL_MASK));
        }
        glib::Propagation::Proceed
    });
    ckey.connect_key_released(weak_cb!(ed, |e, _, k, _, _| {
        if matches!(k, gdk::Key::Control_L | gdk::Key::Control_R) && let Some(g) = lookup(e.view()) { set_link(&g, &e, None); }
    }));

    let ctrls: Vec<gtk::EventController> = vec![click.upcast(), motion.upcast(), ckey.upcast()];
    ctrls.iter().for_each(|c| view.add_controller(c.clone()));
    let (wst, wed) = (Rc::downgrade(st), Rc::downgrade(ed));
    let kh = keys::register(view, PRIORITY_BACK_KEY, move |ev, mode| {
        let (Some(st), Some(ed)) = (wst.upgrade(), wed.upgrade()) else { return glib::Propagation::Proceed };
        let ok = ev.vim && mode == VimMode::Normal && ctrl_only(ev.state) && matches!(ev.keyval, gdk::Key::o | gdk::Key::O);
        if !ok || !can_go_back(&st) || ed.vim_status().is_some_and(|s| !s.command.is_empty()) { return glib::Propagation::Proceed; }
        let wst = Rc::downgrade(&st);
        glib::idle_add_local_full(glib::Priority::HIGH, move || { if let Some(st) = wst.upgrade() { back(&st); } glib::ControlFlow::Break });
        glib::Propagation::Stop
    });

    {
        let mut s = vg.st.borrow_mut();
        (s.ctrls, s.key_handler) = (ctrls, kh);
        let (lt2, ft2, wvg) = (lt.clone(), ft, Rc::downgrade(&vg));
        let id = buf.connect_apply_tag(move |b, tag, _, _| {
            if (*tag == lt2 || *tag == ft2) && wvg.upgrade().is_some_and(|g| !g.applying.get()) {
                b.stop_signal_emission_by_name("apply-tag");
            }
        });
        s.sigs.push(buf, id);
        let sm = adw::StyleManager::default();
        let recolor = || { let w = lt.downgrade(); move |_: &adw::StyleManager| { if let Some(t) = w.upgrade() { style_link_tag(&t); } } };
        let (i1, i2) = (sm.connect_accent_color_rgba_notify(recolor()), sm.connect_dark_notify(recolor()));
        s.sigs.push(&sm, i1); s.sigs.push(&sm, i2);
    }

    let wst = Rc::downgrade(st);
    let id = register(view, PRIORITY_REFS, move |ctx| { let st = wst.upgrade()?; crate::labels::resolve::goto_target(&st, ctx) });
    crate::labels::remember_tools(view, None, id);
}

#[rustfmt::skip]
pub fn detach(_st: &Rc<WindowState>, ed: &Rc<Editor>) {
    let view = ed.view();
    let Some(vg) = lookup(view) else { return };
    VIEWS.with_borrow_mut(|vs| vs.retain(|v| !Rc::ptr_eq(v, &vg)));
    stop_flash(&vg, ed.buffer());
    set_link(&vg, ed, None);
    let (ctrls, kh) = { let mut s = vg.st.borrow_mut(); s.resolvers.clear(); s.sigs.clear(); (std::mem::take(&mut s.ctrls), s.key_handler.take()) };
    ctrls.iter().for_each(|c| view.remove_controller(c));
    if let Some(id) = kh { keys::unregister(view, id); }
}
