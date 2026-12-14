//! Capture-phase key layer (runs before Vim), Vim normal-mode bindings, and ex commands.
use super::{Editor, TexView, VimMode, vim};
use crate::agent::{self, PromptBlock, PromptOrigin};
use crate::document::DocRef;
use crate::review_ui::{self, Decision};
use crate::settings::ConfigFile;
use crate::ui::Debouncer;
use crate::window::WindowState;
use glib::Propagation::{self, Proceed, Stop};
use gtk::gdk::{self, Key, ModifierType as Mod};
use gtk::prelude::*;
use lemma_review::HunkId;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};
use std::time::Duration;

pub const PRIORITY_SNIPPETS: i32 = 300;
pub const PRIORITY_TYPING: i32 = 200;
pub const PRIORITY_VIM_BINDINGS: i32 = 100;
pub const SEQUENCE_TIMEOUT: Duration = Duration::from_millis(1000);
const MAX_COUNT: u32 = 9999;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[rustfmt::skip]
pub struct KeyEvent { pub keyval: Key, pub keycode: u32, pub state: Mod, pub vim: bool }
pub type KeyHandler = dyn Fn(&KeyEvent, VimMode) -> Propagation;
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HandlerId(u64);
type Entry = (i32, HandlerId, Rc<KeyHandler>);

pub struct KeyLayer {
    /// Copy-on-write snapshot: zero per-keystroke allocation; mutated only on register/unregister.
    handlers: RefCell<Rc<[Entry]>>,
    next: Cell<u64>,
    mode: Box<dyn Fn() -> Option<VimMode>>,
    controller: gtk::EventControllerKey,
    host: glib::WeakRef<gtk::Widget>,
    current: RefCell<Option<gdk::Event>>,
}
#[rustfmt::skip]
impl KeyLayer {
    pub fn controller(&self) -> &gtk::EventControllerKey { &self.controller }
    pub fn len(&self) -> usize { self.handlers.borrow().len() }
    pub fn is_empty(&self) -> bool { self.handlers.borrow().is_empty() }
    fn run_with(&self, ev: &KeyEvent, mode: VimMode, real: Option<gdk::Event>) -> Propagation {
        let prev = self.current.replace(real);
        let snap = self.handlers.borrow().clone();
        let res = if snap.iter().any(|(_, _, h)| h(ev, mode) == Stop) { Stop } else { Proceed };
        self.current.replace(prev);
        res
    }
}
#[rustfmt::skip]
impl Drop for KeyLayer {
    fn drop(&mut self) { if let Some(h) = self.host.upgrade() { h.remove_controller(&self.controller); } }
}

#[rustfmt::skip]
pub fn install(view: &TexView, host: &impl IsA<gtk::Widget>, mode: impl Fn() -> Option<VimMode> + 'static) {
    let ctrl = gtk::EventControllerKey::new();
    ctrl.set_propagation_phase(gtk::PropagationPhase::Capture);
    ctrl.set_name(Some("lemma-key-layer"));
    let weak = view.downgrade();
    ctrl.connect_key_pressed(move |c, keyval, keycode, state| {
        let Some(l) = weak.upgrade().filter(|v| v.is_focus()).and_then(|v| v.key_layer()) else { return Proceed };
        let vm = (l.mode)();
        let ev = KeyEvent { keyval, keycode, state, vim: vm.is_some() };
        l.run_with(&ev, vm.unwrap_or(VimMode::Insert), c.current_event())
    });
    host.add_controller(ctrl.clone());
    view.set_key_layer(Some(Rc::new(KeyLayer {
        handlers: RefCell::new(Rc::from([])), next: Cell::new(0), mode: Box::new(mode),
        controller: ctrl, host: host.as_ref().downgrade(), current: RefCell::new(None),
    })));
}
#[rustfmt::skip]
pub fn register(view: &TexView, priority: i32, f: impl Fn(&KeyEvent, VimMode) -> Propagation + 'static) -> Option<HandlerId> {
    let l = view.key_layer()?;
    let id = HandlerId(l.next.get());
    l.next.set(id.0 + 1);
    let mut slot = l.handlers.borrow_mut();
    let mut v = slot.to_vec();
    let at = v.iter().position(|(p, _, _)| *p < priority).unwrap_or(v.len());
    v.insert(at, (priority, id, Rc::new(f)));
    *slot = Rc::from(v);
    Some(id)
}
#[rustfmt::skip]
pub fn unregister(view: &TexView, id: HandlerId) {
    if let Some(l) = view.key_layer() {
        let mut s = l.handlers.borrow_mut();
        *s = Rc::from(s.iter().filter(|(_, i, _)| *i != id).cloned().collect::<Vec<_>>());
    }
}
#[rustfmt::skip]
pub fn dispatch(view: &TexView, ev: &KeyEvent) -> Propagation {
    view.key_layer().map_or(Proceed, |l| l.run_with(ev, (l.mode)().unwrap_or(VimMode::Insert), None))
}
#[rustfmt::skip]
pub fn current_event(view: &TexView) -> Option<gdk::Event> { view.key_layer()?.current.borrow().clone() }
#[rustfmt::skip]
pub fn event_for(ed: &Editor, keyval: Key, state: Mod) -> KeyEvent {
    KeyEvent { keyval, keycode: 0, state, vim: ed.vim().is_some() }
}

// ----- Vim key notation -----

#[rustfmt::skip]
const NAMED: &[(&str, &[Key])] = &[
    ("Space", &[Key::space, Key::KP_Space]), ("Tab", &[Key::Tab, Key::ISO_Left_Tab, Key::KP_Tab]),
    ("CR", &[Key::Return, Key::KP_Enter, Key::ISO_Enter]), ("Esc", &[Key::Escape]),
    ("BS", &[Key::BackSpace]), ("Del", &[Key::Delete, Key::KP_Delete]),
    ("Insert", &[Key::Insert, Key::KP_Insert]), ("Up", &[Key::Up, Key::KP_Up]),
    ("Down", &[Key::Down, Key::KP_Down]), ("Left", &[Key::Left, Key::KP_Left]),
    ("Right", &[Key::Right, Key::KP_Right]), ("Home", &[Key::Home, Key::KP_Home]),
    ("End", &[Key::End, Key::KP_End]), ("PageUp", &[Key::Page_Up, Key::KP_Page_Up]),
    ("PageDown", &[Key::Page_Down, Key::KP_Page_Down]),
];
#[rustfmt::skip]
const FN_KEYS: [Key; 12] = [
    Key::F1, Key::F2, Key::F3, Key::F4, Key::F5, Key::F6,
    Key::F7, Key::F8, Key::F9, Key::F10, Key::F11, Key::F12,
];
#[rustfmt::skip]
const FN_NAMES: [&str; 12] = ["F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12"];
#[rustfmt::skip]
const MOD_KEYS: &[Key] = &[
    Key::Shift_L, Key::Shift_R, Key::Control_L, Key::Control_R, Key::Alt_L, Key::Alt_R,
    Key::Meta_L, Key::Meta_R, Key::Super_L, Key::Super_R, Key::Hyper_L, Key::Hyper_R,
    Key::Caps_Lock, Key::Shift_Lock, Key::Num_Lock, Key::ISO_Level3_Shift, Key::ISO_Level5_Shift, Key::Mode_switch,
];
const ALIASES: &str = "enter=CR|return=CR|escape=Esc|backspace=BS|delete=Del|ins=Insert";

#[rustfmt::skip]
fn render(c: bool, a: bool, s: bool, name: &str) -> String {
    if !c && !a && !s && name.chars().count() == 1 { return name.to_owned(); }
    let (mc, ma, ms) = (if c { "C-" } else { "" }, if a { "M-" } else { "" }, if s { "S-" } else { "" });
    format!("<{mc}{ma}{ms}{name}>")
}
#[rustfmt::skip]
fn char_key(c: char, ctrl: bool, alt: bool) -> String {
    let c = if ctrl { c.to_ascii_lowercase() } else { c };
    match c {
        ' ' => render(ctrl, alt, false, "Space"),
        '<' => render(ctrl, alt, false, "lt"),
        '\\' => render(ctrl, alt, false, "Bslash"),
        '|' => render(ctrl, alt, false, "Bar"),
        _ => render(ctrl, alt, false, c.encode_utf8(&mut [0u8; 4])),
    }
}
#[rustfmt::skip]
pub fn key_name(kv: Key, st: Mod) -> Option<String> {
    if MOD_KEYS.contains(&kv) { return None; }
    let (c, a) = (st.contains(Mod::CONTROL_MASK), st.contains(Mod::ALT_MASK));
    let named = FN_KEYS.iter().position(|&x| x == kv).map(|i| FN_NAMES[i])
        .or_else(|| NAMED.iter().find(|(_, ks)| ks.contains(&kv)).map(|(n, _)| *n));
    if let Some(n) = named {
        return Some(render(c, a, st.contains(Mod::SHIFT_MASK) || kv == Key::ISO_Left_Tab, n));
    }
    Some(char_key(kv.to_unicode().filter(|ch| !ch.is_control())?, c, a))
}
#[rustfmt::skip]
fn parse_special(inner: &str) -> Result<String, String> {
    let (mut c, mut a, mut s, mut rest) = (false, false, false, inner);
    while rest.len() > 2 && rest.as_bytes()[1] == b'-' {
        match rest.as_bytes()[0].to_ascii_lowercase() {
            b'c' => c = true,
            b'm' | b'a' => a = true,
            b's' => s = true,
            _ => break,
        }
        rest = &rest[2..];
    }
    let lo = rest.to_ascii_lowercase();
    let named = lo.strip_prefix('f').and_then(|d| d.parse::<usize>().ok())
        .filter(|&n| (1..=12).contains(&n)).map(|n| FN_NAMES[n - 1])
        .or_else(|| NAMED.iter().find(|(n, _)| n.eq_ignore_ascii_case(&lo)).map(|(n, _)| *n))
        .or_else(|| ALIASES.split('|').filter_map(|p| p.split_once('=')).find(|(k, _)| *k == lo).map(|(_, v)| v));
    if let Some(n) = named { return Ok(render(c, a, s, n)); }
    match lo.as_str() {
        "lt" => return Ok(char_key('<', c, a)),
        "bslash" => return Ok(char_key('\\', c, a)),
        "bar" => return Ok(char_key('|', c, a)),
        "leader" | "localleader" => return Err(format!(
            "<{inner}> is not supported: Lemma has no leader key, write the key itself (e.g. <Space>)"
        )),
        _ => {}
    }
    let mut ch = rest.chars();
    if let (Some(c0), None) = (ch.next(), ch.next()) && (c || a) && !s {
        return Ok(char_key(c0, c, a));
    }
    Err(format!("unknown key <{inner}>"))
}
#[rustfmt::skip]
pub fn parse_keys(notation: &str) -> Result<Vec<String>, String> {
    let (mut keys, mut rest) = (Vec::new(), notation);
    while let Some(c) = rest.chars().next() {
        if c == '<' && let Some(e) = rest.find('>') && e > 1 && !rest[1..e].contains('<') {
            keys.push(parse_special(&rest[1..e])?);
            rest = &rest[e + 1..];
            continue;
        }
        if c.is_control() { return Err(format!("control character {c:?} in {notation:?}")); }
        keys.push(char_key(c, false, false));
        rest = &rest[c.len_utf8()..];
    }
    if keys.is_empty() { return Err("empty key sequence".into()); }
    Ok(keys)
}

// ----- Bindings & per-window state -----

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Bindings {
    entries: Vec<(Vec<String>, String)>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup<'a> {
    None,
    Prefix,
    Exact { action: &'a str, longer: bool },
}
#[rustfmt::skip]
impl Bindings {
    pub fn new(normal: &BTreeMap<String, String>) -> (Self, Vec<String>) {
        let (mut entries, mut errors) = (Vec::new(), Vec::new());
        for (ks, act) in normal {
            if gio::Action::parse_detailed_name(act).is_err() || !act.contains('.') {
                errors.push(format!("[vim.normal] {ks:?}: {act:?} is not an action name like \"win.review-next\""));
            } else {
                match parse_keys(ks) {
                    Ok(seq) => entries.push((seq, act.clone())),
                    Err(e) => errors.push(format!("[vim.normal] {ks:?}: {e}")),
                }
            }
        }
        (Self { entries }, errors)
    }
    pub fn is_empty(&self) -> bool { self.entries.is_empty() }
    pub fn lookup(&self, keys: &[String]) -> Lookup<'_> {
        let (mut exact, mut longer) = (None, false);
        for (seq, act) in &self.entries {
            if seq.as_slice() == keys { exact = Some(act.as_str()); }
            else if seq.len() > keys.len() && seq.starts_with(keys) { longer = true; }
        }
        match (exact, longer) {
            (Some(action), longer) => Lookup::Exact { action, longer },
            (None, true) => Lookup::Prefix,
            (None, false) => Lookup::None,
        }
    }
}

#[rustfmt::skip]
struct Held { name: String, keyval: Key, state: Mod, event: Option<gdk::Event> }
#[derive(Default)]
#[rustfmt::skip]
struct Sequence { held: RefCell<Vec<Held>>, count: Cell<Option<u32>>, timer: Debouncer, typed: RefCell<String> }
#[rustfmt::skip]
impl Sequence {
    fn names(&self) -> Vec<String> { self.held.borrow().iter().map(|h| h.name.clone()).collect() }
    fn clear(&self) -> Vec<Held> { self.timer.cancel(); self.count.set(None); self.held.take() }
    fn note(&self, pending: &str, name: &str) {
        let mut t = self.typed.borrow_mut();
        t.clear(); t.push_str(pending); t.push_str(name);
    }
}
#[rustfmt::skip]
pub(crate) fn waits_invisibly(typed: &str) -> bool {
    fn dig(s: &str) -> &str { s.trim_start_matches(|c: char| c.is_ascii_digit()) }
    let mut r = dig(typed);
    if let Some(reg) = r.strip_prefix('"') {
        let mut ch = reg.chars();
        ch.next();
        r = dig(ch.as_str());
    }
    matches!(r, "r" | "y" | "gq" | "g?")
}

#[rustfmt::skip]
struct Attached { editor: Weak<Editor>, seq: Rc<Sequence>, handler: Cell<Option<HandlerId>> }
#[rustfmt::skip]
struct WindowKeys {
    window: Weak<WindowState>, bindings: RefCell<Rc<Bindings>>,
    errors: RefCell<Vec<String>>, editors: RefCell<Vec<Attached>>,
}
thread_local! { static WINDOWS: RefCell<Vec<Rc<WindowKeys>>> = const { RefCell::new(Vec::new()) }; }
#[rustfmt::skip]
fn window_keys(state: &WindowState) -> Option<Rc<WindowKeys>> {
    WINDOWS.with_borrow_mut(|ws| {
        ws.retain(|w| w.window.strong_count() > 0);
        ws.iter().find(|w| std::ptr::eq(w.window.as_ptr(), state)).cloned()
    })
}
#[rustfmt::skip]
impl WindowKeys {
    fn load_bindings(&self, state: &WindowState) {
        let (b, errs) = Bindings::new(&state.config.vim.normal_bindings());
        let prev = self.errors.replace(errs.clone());
        self.bindings.replace(Rc::new(b));
        for e in &errs {
            if !prev.contains(e) { tracing::warn!("{e}"); state.toast(e); }
        }
    }
    fn sync(self: &Rc<Self>, state: &Rc<WindowState>) {
        self.editors.borrow_mut().retain(|a| a.editor.strong_count() > 0);
        let list: Vec<_> = self.editors.borrow().iter()
            .filter_map(|a| Some((a.editor.upgrade()?, a.seq.clone(), a.handler.get()))).collect();
        for (ed, seq, hid) in list {
            let id = match (state.vim_enabled(), hid) {
                (true, None) => {
                    let (st, ks, e, sq) = (Rc::downgrade(state), Rc::downgrade(self), Rc::downgrade(&ed), seq.clone());
                    register(ed.view(), PRIORITY_VIM_BINDINGS, move |ev, m| {
                        match (st.upgrade(), ks.upgrade(), e.upgrade()) {
                            (Some(s), Some(k), Some(e)) => on_key(&s, &k, &e, &sq, ev, m),
                            _ => Proceed,
                        }
                    })
                }
                (false, Some(id)) => { unregister(ed.view(), id); seq.clear(); seq.typed.borrow_mut().clear(); None }
                (_, h) => h,
            };
            if let Some(a) = self.editors.borrow().iter().find(|a| std::ptr::eq(a.editor.as_ptr(), Rc::as_ptr(&ed))) {
                a.handler.set(id);
            }
        }
    }
}

#[rustfmt::skip]
fn hold_key(st: &Rc<WindowState>, ks: &Rc<WindowKeys>, ed: &Rc<Editor>, seq: &Rc<Sequence>, h: Held) -> Propagation {
    seq.held.borrow_mut().push(h);
    let (ws, wk, we, wq) = (Rc::downgrade(st), Rc::downgrade(ks), Rc::downgrade(ed), Rc::downgrade(seq));
    seq.timer.trigger(SEQUENCE_TIMEOUT, move || {
        let (Some(s), Some(k), Some(e), Some(q)) = (ws.upgrade(), wk.upgrade(), we.upgrade(), wq.upgrade()) else { return };
        let b = k.bindings.borrow().clone();
        if let Lookup::Exact { action, .. } = b.lookup(&q.names()) {
            let cnt = q.count.get();
            q.clear(); q.typed.borrow_mut().clear();
            run_binding(&s, &e, action, cnt);
        } else { flush(&s, &e, &q); }
    });
    show_command(st, ed, &seq.names());
    Stop
}
#[rustfmt::skip]
fn on_key(st: &Rc<WindowState>, ks: &Rc<WindowKeys>, ed: &Rc<Editor>, seq: &Rc<Sequence>, ev: &KeyEvent, mode: VimMode) -> Propagation {
    if !ev.vim { return Proceed; }
    let has_held = !seq.held.borrow().is_empty();
    if !has_held && mode != VimMode::Normal {
        if !seq.typed.borrow().is_empty() { seq.typed.borrow_mut().clear(); }
        return Proceed;
    }
    let Some(name) = key_name(ev.keyval, ev.state) else { return Proceed };
    let bindings = ks.bindings.borrow().clone();
    let held = Held { name, keyval: ev.keyval, state: ev.state, event: current_event(ed.view()) };
    if has_held {
        let mut names = seq.names();
        names.push(held.name.clone());
        match bindings.lookup(&names) {
            Lookup::Exact { action, longer: false } => {
                let cnt = seq.count.get();
                seq.clear(); seq.typed.borrow_mut().clear();
                run_binding(st, ed, action, cnt);
                return Stop;
            }
            Lookup::Exact { longer: true, .. } | Lookup::Prefix => return hold_key(st, ks, ed, seq, held),
            Lookup::None => {
                flush(st, ed, seq);
                if ed.vim_blocks_key(ev.keyval, ev.state) { ed.view().error_bell(); return Stop; }
            }
        }
    }
    let Some(status) = ed.vim_status() else { return Proceed };
    let waits = status.command.is_empty() && waits_invisibly(&seq.typed.borrow());
    if status.mode != VimMode::Normal || waits { seq.typed.borrow_mut().clear(); return Proceed; }
    let cnt = match status.command.as_str() {
        "" => None,
        d if d.bytes().all(|b| b.is_ascii_digit()) => Some(d.parse::<u32>().unwrap_or(MAX_COUNT).clamp(1, MAX_COUNT)),
        p => { seq.note(p, &held.name); return Proceed; }
    };
    match bindings.lookup(std::slice::from_ref(&held.name)) {
        Lookup::None => { seq.note(&status.command, &held.name); Proceed }
        Lookup::Exact { action, longer: false } => { seq.typed.borrow_mut().clear(); run_binding(st, ed, action, cnt); Stop }
        Lookup::Exact { longer: true, .. } | Lookup::Prefix => { seq.count.set(cnt); hold_key(st, ks, ed, seq, held) }
    }
}
#[rustfmt::skip]
fn flush(state: &Rc<WindowState>, ed: &Rc<Editor>, seq: &Sequence) {
    for k in seq.clear() {
        let Some(im) = ed.vim() else { break };
        seq.note(&ed.vim_status().map(|s| s.command).unwrap_or_default(), &k.name);
        if ed.vim_blocks_key(k.keyval, k.state) { ed.view().error_bell(); continue; }
        let hit = match &k.event { Some(e) => im.filter_keypress(e), None => vim::feed_key(&im, ed.view(), k.keyval, k.state) };
        if !hit && ed.vim_status().is_some_and(|s| matches!(s.mode, VimMode::Insert | VimMode::Replace))
            && let Some(c) = k.keyval.to_unicode().filter(|c| !c.is_control())
            && !k.state.intersects(Mod::CONTROL_MASK | Mod::ALT_MASK | Mod::SUPER_MASK)
        {
            let v = ed.view();
            v.buffer().insert_interactive_at_cursor(c.encode_utf8(&mut [0u8; 4]), v.is_editable());
        }
    }
    show_command(state, ed, &seq.names());
}
#[rustfmt::skip]
fn show_command(state: &WindowState, ed: &Rc<Editor>, held: &[String]) {
    if !state.active_editor().is_some_and(|a| Rc::ptr_eq(&a, ed)) { return; }
    let mut text = ed.vim_status().map(|s| s.command).unwrap_or_default();
    text.extend(held.iter().map(String::as_str));
    state.status.vim_command.set_text(&text);
}
#[rustfmt::skip]
fn run_binding(state: &Rc<WindowState>, ed: &Rc<Editor>, action: &str, count: Option<u32>) {
    if count.is_some() && let Some(im) = ed.vim() { vim::cancel_pending(&im, ed.view()); }
    show_command(state, ed, &[]);
    let (st, e, act, n) = (Rc::downgrade(state), Rc::downgrade(ed), action.to_owned(), count.unwrap_or(1));
    glib::idle_add_local_full(glib::Priority::HIGH, move || {
        if let (Some(s), Some(e)) = (st.upgrade(), e.upgrade()) {
            match act.as_str() {
                "win.review-next" if n > 1 => step_hunks(&s, &e, true, n),
                "win.review-prev" if n > 1 => step_hunks(&s, &e, false, n),
                "win.review-accept" if n > 1 => decide_hunks(&s, &e, Decision::Accept, n),
                "win.review-reject" if n > 1 => decide_hunks(&s, &e, Decision::Reject, n),
                _ => if let Err(err) = activate(e.view(), &act) { s.toast(&err); }
            }
        }
        glib::ControlFlow::Break
    });
}
#[rustfmt::skip]
pub fn activate(widget: &impl IsA<gtk::Widget>, detailed: &str) -> Result<(), String> {
    let (name, target) = gio::Action::parse_detailed_name(detailed)
        .map_err(|e| format!("“{detailed}” is not an action name: {}", e.message()))?;
    widget.activate_action(&name, target.as_ref())
        .map_err(|_| format!("There is no action “{detailed}”"))
}

// ----- Counted review actions & Ex commands -----

#[rustfmt::skip]
pub fn nth_position<T: Ord>(pos: &[T], cur: &T, fwd: bool, n: usize) -> Option<usize> {
    let len = pos.len();
    if len == 0 || n == 0 { return None; }
    let steps = (n - 1) % len;
    Some(if fwd { (pos.iter().position(|p| p > cur).unwrap_or(0) + steps) % len }
        else { (pos.iter().rposition(|p| p < cur).unwrap_or(len - 1) + len - steps) % len })
}
#[rustfmt::skip]
pub fn step_hunks(state: &Rc<WindowState>, ed: &Rc<Editor>, fwd: bool, n: u32) {
    let mut hunks = Vec::new();
    for doc in review_ui::reviewed_documents(&state.workspace) {
        if let Some(r) = doc.review.borrow().as_ref() {
            hunks.extend(r.hunks().iter().map(|h| (doc.clone(), h.cur_lines.start)));
        }
    }
    if hunks.is_empty() { state.toast("No changes to review"); return; }
    let pos: Vec<_> = hunks.iter().map(|(d, l)| (d.path(), *l)).collect();
    let cur = (ed.document().path(), ed.document().line_index().line_of(ed.cursor_offset()));
    if let Some(i) = nth_position(&pos, &cur, fwd, usize::try_from(n).unwrap_or(usize::MAX)) {
        review_ui::show_line(state, &hunks[i].0, hunks[i].1);
    }
}
#[rustfmt::skip]
pub fn decide_hunks(state: &Rc<WindowState>, ed: &Rc<Editor>, decision: Decision, n: u32) {
    let doc = ed.document();
    let Some(first) = review_ui::hunk_at_cursor(ed) else { state.toast("No change at the cursor"); return; };
    let ids = |d: &DocRef| -> Vec<HunkId> {
        d.review.borrow().as_ref().map(|r| r.hunks().iter().map(|h| h.id).collect()).unwrap_or_default()
    };
    let own = ids(doc);
    let at = own.iter().position(|&id| id == first).unwrap_or(0);
    let mut order: Vec<_> = own[at..].iter().chain(&own[..at]).map(|&id| (doc.clone(), id)).collect();
    let others: Vec<_> = review_ui::reviewed_documents(&state.workspace).into_iter().filter(|d| !Rc::ptr_eq(d, doc)).collect();
    let sp = others.partition_point(|d| d.path() < doc.path());
    for o in others[sp..].iter().chain(&others[..sp]) {
        order.extend(ids(o).into_iter().map(|id| (o.clone(), id)));
    }
    let n = usize::try_from(n).unwrap_or(usize::MAX).min(order.len());
    let next = order.get(n).cloned();
    for (d, id) in &order[..n] {
        if let Err(e) = review_ui::decide(state, d, *id, decision) { state.toast(&e); break; }
    }
    if let Some((d, id)) = next {
        let line = d.review.borrow().as_ref().and_then(|r| r.hunk(id)).map(|h| h.cur_lines.start);
        if let Some(l) = line { review_ui::show_line(state, &d, l); }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[rustfmt::skip]
pub enum ExCommand {
    Agent(String), AgentStop { force: bool },
    Decide { decision: Decision, count: u32 }, Hunk { forward: bool, count: u32 },
}
#[rustfmt::skip]
pub fn parse_ex_command(command: &str) -> Option<Result<ExCommand, String>> {
    let line = command.trim().trim_start_matches(':').trim_start();
    let (prefix, line) = line.split_at(line.bytes().take_while(u8::is_ascii_digit).count());
    let (name, rest) = line.split_at(line.bytes().take_while(u8::is_ascii_alphabetic).count());
    let (force, rest) = rest.strip_prefix('!').map_or((false, rest), |r| (true, r));
    if !(rest.is_empty() || rest.starts_with(char::is_whitespace)) { return None; }
    let args = rest.trim();
    let count = |w: &str| -> Result<u32, String> {
        if force { return Err(format!(":{w} does not take a !")); }
        let g = match (prefix, args) { ("", "") => return Ok(1), (p, "") => p, ("", a) => a, _ => return Err(format!(":{w}: give the count once")) };
        match g.parse::<u64>() {
            Ok(0) => Err(format!(":{w}: the count must be positive")),
            Ok(v) => Ok(u32::try_from(v).unwrap_or(MAX_COUNT).min(MAX_COUNT)),
            Err(_) => Err(format!(":{w}: {g:?} is not a count")),
        }
    };
    Some(match name {
        "Agent" if prefix.is_empty() && !force => Ok(ExCommand::Agent(args.into())),
        "AgentStop" if prefix.is_empty() => if args.is_empty() { Ok(ExCommand::AgentStop { force }) } else { Err(":AgentStop takes no arguments".into()) },
        "Accept" | "Reject" => count(name).map(|count| ExCommand::Decide { decision: if name == "Accept" { Decision::Accept } else { Decision::Reject }, count }),
        "Hnext" | "Hprev" => count(name).map(|count| ExCommand::Hunk { forward: name == "Hnext", count }),
        _ => return None,
    })
}

#[rustfmt::skip]
pub fn install_window(state: &Rc<WindowState>) {
    let ks = Rc::new(WindowKeys {
        window: Rc::downgrade(state), bindings: RefCell::new(Rc::new(Bindings::default())),
        errors: RefCell::new(Vec::new()), editors: RefCell::new(Vec::new()),
    });
    ks.load_bindings(state);
    WINDOWS.with_borrow_mut(|ws| { ws.retain(|w| w.window.strong_count() > 0); ws.push(ks); });
    install_vim_accelerator_keys(state);
    state.connect_config_changed(|st, f| {
        if f != ConfigFile::Config { return; }
        let Some(ks) = window_keys(st) else { return };
        let eds: Vec<_> = ks.editors.borrow().iter().filter_map(|a| Some((a.editor.upgrade()?, a.seq.clone()))).collect();
        for (ed, seq) in eds { flush(st, &ed, &seq); }
        ks.load_bindings(st); set_inline_edit_accel(st);
    });
    if let Some(a) = state.window.lookup_action("toggle-vim") {
        a.connect_notify_local(Some("state"), crate::weak_cb!(state, |s, _, _| if let Some(k) = window_keys(&s) { k.sync(&s); }));
    }
    set_inline_edit_accel(state);
}
#[rustfmt::skip]
pub(crate) fn is_vim_accelerator_key(kv: Key, st: Mod) -> bool {
    let m = st & (Mod::CONTROL_MASK | Mod::ALT_MASK | Mod::SHIFT_MASK | Mod::SUPER_MASK | Mod::META_MASK);
    m == Mod::CONTROL_MASK && matches!(kv, Key::w | Key::W | Key::o | Key::O | Key::n | Key::N)
}
#[rustfmt::skip]
fn install_vim_accelerator_keys(state: &Rc<WindowState>) {
    let ctrl = gtk::EventControllerKey::new();
    ctrl.set_propagation_phase(gtk::PropagationPhase::Capture);
    ctrl.set_name(Some("lemma-vim-accelerator-keys"));
    let weak = Rc::downgrade(state);
    ctrl.connect_key_pressed(move |c, kv, kc, m| {
        let Some(ed) = weak.upgrade().filter(|_| is_vim_accelerator_key(kv, m))
            .and_then(|st| st.editors().into_iter().find(|e| e.vim().is_some() && e.view().has_focus())) else { return Proceed };
        let (real, ev) = (c.current_event(), KeyEvent { keyval: kv, keycode: kc, state: m, vim: true });
        let res = ed.view().key_layer().map_or(Proceed, |l| l.run_with(&ev, (l.mode)().unwrap_or(VimMode::Insert), real.clone()));
        if res != Stop && !ed.vim_blocks_key(kv, m) && let Some(im) = ed.vim() {
            let hit = match &real { Some(e) => im.filter_keypress(e), None => vim::feed_key(&im, ed.view(), kv, m) };
            let ins = ed.vim_status().is_some_and(|s| matches!(s.mode, VimMode::Insert | VimMode::Replace));
            if !hit && ins && matches!(kv, Key::w | Key::W) { delete_word_before_cursor(ed.view()); }
        }
        Stop
    });
    state.window.add_controller(ctrl);
}
#[rustfmt::skip]
pub fn delete_word_before_cursor(view: &TexView) {
    let buf = view.buffer();
    let (mut start, mut end) = (buf.iter_at_mark(&buf.get_insert()), buf.iter_at_mark(&buf.get_insert()));
    let prev = |at: &gtk::TextIter| { let mut p = *at; (!at.starts_line() && p.backward_cursor_position()).then(|| p.char()) };
    if start.starts_line() {
        start.backward_cursor_position();
    } else {
        while prev(&start).is_some_and(|c| c == ' ' || c == '\t') { start.backward_cursor_position(); }
        let is_w = |c: char| c.is_alphanumeric() || c == '_';
        if let Some(c0) = prev(&start) {
            let k = is_w(c0);
            while prev(&start).is_some_and(|c| !c.is_whitespace() && is_w(c) == k) { start.backward_cursor_position(); }
        }
    }
    if start != end {
        buf.begin_user_action();
        buf.delete_interactive(&mut start, &mut end, view.is_editable());
        buf.end_user_action();
    }
}
#[rustfmt::skip]
fn set_inline_edit_accel(state: &WindowState) {
    if state.app.accels_for_action("win.agent-inline-edit").is_empty() {
        crate::app::set_default_accels(state, &[("win.agent-inline-edit", &["<Control>k"])]);
    }
}
#[rustfmt::skip]
pub fn attach(state: &Rc<WindowState>, ed: &Rc<Editor>) {
    let Some(ks) = window_keys(state) else { return };
    if ks.editors.borrow().iter().any(|a| std::ptr::eq(a.editor.as_ptr(), Rc::as_ptr(ed))) { return; }
    ks.editors.borrow_mut().push(Attached { editor: Rc::downgrade(ed), seq: Rc::default(), handler: Cell::new(None) });
    ks.sync(state);
}
#[rustfmt::skip]
pub fn detach(state: &Rc<WindowState>, ed: &Rc<Editor>) {
    let Some(ks) = window_keys(state) else { return };
    let rem = {
        let mut eds = ks.editors.borrow_mut();
        eds.iter().position(|a| std::ptr::eq(a.editor.as_ptr(), Rc::as_ptr(ed))).map(|i| eds.remove(i))
    };
    if let Some(a) = rem {
        a.seq.clear();
        if let Some(id) = a.handler.get() { unregister(ed.view(), id); }
    }
}
#[rustfmt::skip]
pub fn ex_command(state: &Rc<WindowState>, ed: &Rc<Editor>, command: &str) -> bool {
    let buf = ed.buffer();
    let sel = buf.selection_bounds().map(|(s, e)| (s.line(), e.line() - i32::from(e.starts_line() && e.line() > s.line())));
    if vim::join_command_lines(command, buf.iter_at_mark(&buf.get_insert()).line(), buf.end_iter().line(), sel)
        .is_some_and(|(a, b)| vim::join_range_would_hang(buf, a, b))
    {
        ed.view().error_bell(); return true;
    }
    let cmd = match parse_ex_command(command) {
        None => return false,
        Some(Err(m)) => { state.toast(&m); return true; }
        Some(Ok(c)) => c,
    };
    let (st, e, mut cmd) = (Rc::downgrade(state), Rc::downgrade(ed), Some(cmd));
    glib::idle_add_local_full(glib::Priority::HIGH, move || {
        if let (Some(s), Some(e), Some(c)) = (st.upgrade(), e.upgrade(), cmd.take()) { run_ex(&s, &e, c); }
        glib::ControlFlow::Break
    });
    true
}
#[rustfmt::skip]
fn run_ex(state: &Rc<WindowState>, ed: &Rc<Editor>, cmd: ExCommand) {
    match cmd {
        ExCommand::Agent(t) if t.is_empty() => agent::panel::focus_prompt(state),
        ExCommand::Agent(t) => {
            if lemma_config::find_prompt(&state.prompts(), &t).is_some() {
                if let Err(e) = agent::quick::run(state, &t) { state.toast(&e); }
            } else if state.agent_controller().is_none() {
                state.toast("This window has no agent");
            } else if agent::panel::send_prompt(state, vec![PromptBlock::Text(t)], PromptOrigin::Panel) {
                state.agent.split.set_show_sidebar(true);
            }
        }
        ExCommand::AgentStop { force } => {
            let Some(ctrl) = state.agent_controller() else { return };
            if force {
                if let Some(p) = agent::panel::get(state) { p.actions().activate_action("shutdown", None); }
                if ctrl.state() != agent::AgentState::Stopped { ctrl.stop(); }
            } else if ctrl.is_running() { ctrl.cancel(); }
            else { state.toast("No agent turn is running"); }
        }
        ExCommand::Decide { decision, count } => decide_hunks(state, ed, decision, count),
        ExCommand::Hunk { forward, count } => step_hunks(state, ed, forward, count),
    }
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::*;
    #[test]
    fn notation_bindings_and_ex() {
        let k = |s: &str| parse_keys(s).unwrap();
        let cases = "]h=],h;<Space>a=<Space>,a;<space>A=<Space>,A;<C-k>=<C-k>;<c-K>=<C-k>;<A-x><M-X>=<M-x>,<M-X>;<C-M-a>=<C-M-a>;<S-Tab>=<S-Tab>;<Enter><return><CR>=<CR>,<CR>,<CR>;<lt>=<lt>;<=<lt>;a<b=a,<lt>,b;<Bslash><Bar>=<Bslash>,<Bar>;\\|=<Bslash>,<Bar>;<F5>=<F5>;<C-->=<C-->;é=é; a=<Space>,a";
        for pair in cases.split(';') {
            let (s, w) = pair.split_once('=').unwrap();
            assert_eq!(k(s), w.split(',').collect::<Vec<_>>(), "{s}");
        }
        assert!(parse_keys("").is_err() && parse_keys("a\tb").is_err());
        assert!(parse_keys("<Foo>").unwrap_err().contains("unknown key <Foo>"));
        assert!(parse_keys("<Leader>a").unwrap_err().contains("no leader"));
        let (none, locks) = (Mod::empty(), Mod::LOCK_MASK | Mod::from_bits_retain(1 << 4) | Mod::from_bits_retain(1 << 7));
        for &(kv, st, w) in &[
            (Key::bracketright, none, Some("]")), (Key::h, none, Some("h")), (Key::H, Mod::SHIFT_MASK, Some("H")),
            (Key::braceright, Mod::SHIFT_MASK, Some("}")), (Key::space, none, Some("<Space>")),
            (Key::k, Mod::CONTROL_MASK, Some("<C-k>")), (Key::K, Mod::CONTROL_MASK | Mod::SHIFT_MASK, Some("<C-k>")),
            (Key::x, Mod::ALT_MASK, Some("<M-x>")), (Key::ISO_Left_Tab, Mod::SHIFT_MASK, Some("<S-Tab>")),
            (Key::Return, none, Some("<CR>")), (Key::less, Mod::SHIFT_MASK, Some("<lt>")),
            (Key::bracketright, locks, Some("]")), (Key::Shift_L, none, None), (Key::Control_R, Mod::CONTROL_MASK, None),
        ] { assert_eq!(key_name(kv, st).as_deref(), w); }
        for (kv, st) in [(Key::space, none), (Key::k, Mod::CONTROL_MASK), (Key::ISO_Left_Tab, Mod::SHIFT_MASK), (Key::backslash, Mod::ALT_MASK), (Key::F10, Mod::CONTROL_MASK), (Key::less, Mod::CONTROL_MASK)] {
            let n = key_name(kv, st).unwrap();
            assert_eq!(k(&n), [n]);
        }
        let cfg: BTreeMap<_, _> = [
            ("]h", "win.review-next"), ("[h", "win.review-prev"), ("ga", "win.review-accept"), ("g", "win.only-g"),
            ("gab", "win.longer"), ("<Space>a", "win.agent-focus"), ("x y", "not an action"), ("<Bogus>", "win.x"),
        ].into_iter().map(|(a, b)| (a.into(), b.into())).collect();
        let (b, errs) = Bindings::new(&cfg);
        assert_eq!(errs.len(), 2);
        let s = |v: &str| v.split(',').map(str::to_owned).collect::<Vec<_>>();
        let ex = |a, l| Lookup::Exact { action: a, longer: l };
        assert_eq!((b.lookup(&s("]")), b.lookup(&s("],h")), b.lookup(&s("],x"))), (Lookup::Prefix, ex("win.review-next", false), Lookup::None));
        assert_eq!((b.lookup(&s("g")), b.lookup(&s("g,a"))), (ex("win.only-g", true), ex("win.review-accept", true)));
        let (def, errs) = Bindings::new(&lemma_config::VimCfg::default().normal_bindings());
        assert!(errs.is_empty() && def.lookup(&s("<Space>,a")) == ex("win.agent-focus", false));
        assert!("r|2r|\"ar|2\"a3r|y|\"+y|12y|gq|g?".split('|').all(waits_invisibly));
        assert!("|x|fr|dr|yy|]|g|gg|rr|<Space>|\"r".split('|').all(|t| !waits_invisibly(t)));
        let p = [10, 20, 30];
        assert_eq!(nth_position::<i32>(&[], &0, true, 1), None);
        for (c, f, n, w) in [(15, true, 1, 1), (20, true, 1, 2), (15, true, 2, 2), (15, true, 3, 0), (35, true, 1, 0), (15, false, 1, 0), (10, false, 1, 2), (25, false, 2, 0), (25, false, 4, 1), (25, true, 7, 2)] {
            assert_eq!(nth_position(&p, &c, f, n), Some(w));
        }
        for c in 0..40 {
            for f in [true, false] {
                let mut at = c;
                for n in 1..8 { let i = nth_position(&p, &at, f, 1).unwrap(); at = p[i]; assert_eq!(nth_position(&p, &c, f, n), Some(i)); }
            }
        }
        let ok = |c| parse_ex_command(c).unwrap().unwrap();
        let err = |c| parse_ex_command(c).unwrap().unwrap_err();
        assert_eq!(ok(":Agent fix the proof"), ExCommand::Agent("fix the proof".into()));
        assert_eq!(ok("Agent   x  "), ExCommand::Agent("x".into()));
        assert_eq!(ok(":Agent"), ExCommand::Agent(String::new()));
        assert_eq!(ok(":AgentStop"), ExCommand::AgentStop { force: false });
        assert_eq!(ok(":AgentStop!"), ExCommand::AgentStop { force: true });
        assert_eq!(ok(":Accept 3"), ExCommand::Decide { decision: Decision::Accept, count: 3 });
        assert_eq!(ok(":2Reject"), ExCommand::Decide { decision: Decision::Reject, count: 2 });
        assert_eq!(ok(":Accept"), ExCommand::Decide { decision: Decision::Accept, count: 1 });
        assert_eq!(ok(":Hnext 2"), ExCommand::Hunk { forward: true, count: 2 });
        assert_eq!(ok(":4Hprev"), ExCommand::Hunk { forward: false, count: 4 });
        assert_eq!(ok(":Hnext 123456789"), ExCommand::Hunk { forward: true, count: MAX_COUNT });
        assert!(err(":AgentStop now").contains("no arguments") && err(":Hnext 0").contains("positive"));
        assert!(err(":Accept x").contains("not a count") && err(":2Accept 3").contains("once") && err(":Accept! 2").contains("does not take a !"));
        for o in ":w|:Agentx|:Hnext2|:AcceptAll|:2Agent hi|:Agent!|:hnext|:s/a/b/|:|".split('|') { assert_eq!(parse_ex_command(o), None); }
    }
}
