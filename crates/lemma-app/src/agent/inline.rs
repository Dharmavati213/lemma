//! Ctrl+K inline edit popover.

use super::{AgentController, AgentState, PromptBlock, PromptOrigin, panel};
use crate::editor::Editor;
use crate::ui::{SignalGroup, add_action, icon_button, install_css_once};
use crate::weak_cb;
use crate::window::WindowState;
use adw::prelude::*;
use gtk::{Align as A, Orientation as O};
use lemma_agent::{AgentEvent, StopReason};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    rc::{Rc, Weak},
};

pub const REGION_TAG: &str = "lemma-inline-region";
const POPOVER_CSS_CLASS: &str = "lemma-inline-edit";
const HISTORY_LEN: usize = 20;
const SCOPE_ENVS: &str = "proof theorem thm lemma lem proposition prop corollary cor conjecture conj definition defn def remark rem example ex exercise claim fact assumption axiom notation observation problem solution question align alignat equation gather multline flalign eqnarray subequations";

#[rustfmt::skip]
const QUICK_CHIPS: &[(&str, &str)] = &[
    ("Check proof", "Check this proof for logical gaps, missing hypotheses, or edge cases"),
    ("Tighten prose", "Tighten the prose for clarity while keeping mathematical notation intact"),
    ("Convert to align*", "Convert the math in this region into an align* environment"),
    ("Expand steps", "Expand the intermediate steps so the derivation is easier to follow"),
];

macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let __w = $w; $(__w.$m($($a),*);)* __w }};
}
macro_rules! pack {
    ($b:expr; $($c:expr),+ $(,)?) => {{ let __b = $b; $(__b.append($c);)+ __b }};
}
macro_rules! cb2 {
    ($a:expr, $b:expr, |$va:ident, $vb:ident $(, $arg:ident)*| $body:expr) => {{
        let (wa, wb) = (Rc::downgrade($a), Rc::downgrade($b));
        move |$($arg),*| { if let (Some($va), Some($vb)) = (wa.upgrade(), wb.upgrade()) { $body } }
    }};
}
macro_rules! def_types { ($($it:item)*) => { $($it)* }; }
macro_rules! one_liners {
    ($($it:item)*) => { $($it)* };
}

def_types! {
    #[derive(Default)]
    struct State {
        running: Cell<bool>, error: RefCell<Option<String>>, closed: Cell<bool>,
        events: RefCell<Vec<super::SignalId>>, signals: RefCell<SignalGroup>,
        recalled: Cell<Option<usize>>, draft: RefCell<String>, recalling: Cell<bool>,
    }
    struct Session {
        editor: Weak<Editor>, popover: gtk::Popover, heading: gtk::Label, entry: gtk::Entry,
        action_btn: gtk::Button, chips_row: adw::WrapBox, scope: Option<(gtk::Box, [gtk::TextMark; 4])>,
        status_row: gtk::Box, spinner: adw::Spinner, status: gtk::Label,
        start: gtk::TextMark, end: gtk::TextMark, st: State,
    }
    #[derive(Default)]
    struct WinInline { session: Option<Rc<Session>>, history: VecDeque<String> }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Unparent { Now, Later, TabGoes }
}

thread_local! {
    static WINDOWS: RefCell<Vec<(glib::WeakRef<adw::ApplicationWindow>, WinInline)>> = const { RefCell::new(Vec::new()) };
}

one_liners! {
    fn with_win<R>(state: &WindowState, f: impl FnOnce(&mut WinInline) -> R) -> R { WINDOWS.with_borrow_mut(|ws| { ws.retain(|(w, _)| w.upgrade().is_some()); if let Some((_, d)) = ws.iter_mut().find(|(w, _)| w.upgrade().as_ref() == Some(&state.window)) { return f(d); } ws.push((state.window.downgrade(), WinInline::default())); f(&mut ws.last_mut().expect("pushed").1) }) }
    fn current(s: &WindowState) -> Option<Rc<Session>> { with_win(s, |w| w.session.clone()) }
    fn cls<W: IsA<gtk::Widget>>(w: W, cs: &[&str]) -> W { for c in cs { w.add_css_class(c); } w }
    fn a11y(w: &impl IsA<gtk::Accessible>, s: &str) { w.update_property(&[gtk::accessible::Property::Label(s)]); }
    fn who(s: &WindowState) -> String { super::bridge::agent_label(panel::backend(s), &s.config.agent) }
    fn is_scope_env(name: &str) -> bool { let b = name.strip_suffix('*').unwrap_or(name); SCOPE_ENVS.split(' ').any(|e| e == b) }
    fn heading_text(a: i32, b: i32, name: &str, agent: &str) -> String { if a == b { format!("Edit line {a} of {name} with {agent}") } else { format!("Edit lines {a}–{b} of {name} with {agent}") } }
    fn line_span(s: &gtk::TextIter, e: &gtk::TextIter) -> (i32, i32) { let a = s.line() + 1; (a, (e.line() + 1 - i32::from(e.starts_line() && e.offset() > s.offset())).max(a)) }
    pub fn popover(s: &WindowState) -> Option<gtk::Popover> { current(s).map(|x| x.popover.clone()) }
    pub fn entry(s: &WindowState) -> Option<gtk::Entry> { current(s).map(|x| x.entry.clone()) }
    pub fn status(s: &WindowState) -> Option<String> { current(s).map(|x| x.status.text().into()) }
    fn unparent_popovers(view: &impl IsA<gtk::Widget>) { let mut c = view.first_child(); while let Some(w) = c { c = w.next_sibling(); if w.is::<gtk::Popover>() && w.has_css_class(POPOVER_CSS_CLASS) { w.unparent(); } } }
    fn disconnect_events(state: &WindowState, ses: &Session) { if let Some(c) = state.agent_controller() { for id in ses.st.events.take() { c.disconnect(id); } } }
    pub fn install(state: &Rc<WindowState>) { add_action(&state.window, "agent-inline-edit", weak_cb!(state, |s| match s.active_editor() { Some(ed) => open(&s, &ed), None => s.toast(&format!("Open a document to edit it with {}", who(&s))) })); crate::app::set_default_accels(state, &[("win.agent-inline-edit", &["<Control>k"])]); }
    pub fn detach(state: &Rc<WindowState>, editor: &Rc<Editor>) { if let Some(s) = current(state) && s.editor.upgrade().is_some_and(|e| Rc::ptr_eq(&e, editor)) { close(state, &s, Unparent::TabGoes); } unparent_popovers(editor.view()); }
    pub fn paragraph_bounds(at: &gtk::TextIter) -> (gtk::TextIter, gtk::TextIter) { let blank = |it: &gtk::TextIter| { let (mut s, mut e) = (*it, *it); s.set_line_offset(0); if !e.ends_line() { e.forward_to_line_end(); } s.slice(&e).trim().is_empty() }; let (mut s, mut e) = (*at, *at); s.set_line_offset(0); if blank(&s) { return (s, s); } let mut p = s; while p.backward_line() && !blank(&p) { s = p; } e.set_line_offset(0); let mut n = e; while n.forward_line() && !blank(&n) { e = n; } if !e.ends_line() { e.forward_to_line_end(); } (s, e) }
    fn place(ses: &Session) { let Some(ed) = ses.editor.upgrade() else { return }; let (v, b) = (ed.view(), ed.buffer()); let (f, l) = (v.iter_location(&b.iter_at_mark(&ses.start)), v.iter_location(&b.iter_at_mark(&ses.end))); let (x, y) = v.buffer_to_window_coords(gtk::TextWindowType::Widget, f.x(), l.y()); let h = l.height().max(1); ses.popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x.clamp(0, (v.width() - 1).max(0)), y.clamp(0, (v.visible_rect().height() - h).max(0)), 1, h))); }
    fn region_tag(buf: &sourceview5::Buffer) -> gtk::TextTag { let a = adw::StyleManager::default().accent_color_rgba(); let (bg, pbg) = (gtk::gdk::RGBA::new(a.red(), a.green(), a.blue(), 0.16), gtk::gdk::RGBA::new(a.red(), a.green(), a.blue(), 0.08)); let tbl = buf.tag_table(); let tag = tbl.lookup(REGION_TAG).unwrap_or_else(|| { let t = gtk::TextTag::new(Some(REGION_TAG)); tbl.add(&t); t }); set!(tag; set_background_rgba(Some(&bg)), set_paragraph_background_rgba(Some(&pbg))) }
    fn set_status(ses: &Session, text: &str, err: bool) { let (add, rem) = if err { ("error", "dim-label") } else { ("dim-label", "error") }; set!(&ses.status; set_text(text), remove_css_class(rem), add_css_class(add)); ses.status_row.set_visible(!text.is_empty()); }
    fn set_action_running(ses: &Session, run: bool) { let (ic, tip, al, add, rem, sens) = if run { ("media-playback-stop-symbolic", "Cancel (Esc)", "Cancel inline edit", "destructive-action", "suggested-action", true) } else { ("go-up-symbolic", "Send (Enter)", "Send inline edit", "suggested-action", "destructive-action", !ses.entry.text().trim().is_empty()) }; set!(&ses.action_btn; set_icon_name(ic), set_tooltip_text(Some(tip)), remove_css_class(rem), add_css_class(add), set_sensitive(sens)); a11y(&ses.action_btn, al); }
    pub fn inline_prompt(instruction: &str, file: &str, a: i32, b: i32, empty: bool, generic: bool) -> String { let lines = if a == b { format!("line {a}") } else { format!("lines {a}–{b}") }; let region = if empty { format!("the empty region at {lines} of {file}: insert the new text there") } else { format!("{lines} of {file}, the region attached below as it is now") }; let tool = if generic { "the edit tool of Lemma's MCP server (\"lemma\")" } else { "mcp__lemma__edit" }; format!("{instruction}\n\n(Inline edit of {region}. Change only this region: make the change with {tool} on {file}, taking old_string from the region, and do not edit anything outside it or any other file. Reply with one short sentence.)") }
    pub fn cancel(state: &Rc<WindowState>) { let Some(ses) = current(state) else { return }; if ses.st.running.get() && let Some(c) = state.agent_controller() && panel::is_busy(c) && panel::forward_command(state, &panel::PanelCommand::Cancel) { c.cancel(); } ses.st.running.set(false); ses.popover.set_autohide(true); close(state, &ses, Unparent::Later); }
    fn apply_scope(state: &WindowState, ses: &Session, use_env: bool) { let (Some(ed), Some((_, m))) = (ses.editor.upgrade(), &ses.scope) else { return }; let (ts, te) = if use_env { (&m[2], &m[3]) } else { (&m[0], &m[1]) }; if ses.st.running.get() || [ses.start.is_deleted(), ses.end.is_deleted(), ts.is_deleted(), te.is_deleted()].into_iter().any(|d| d) { return; } let buf = ed.buffer(); if let Some(tag) = buf.tag_table().lookup(REGION_TAG) { buf.remove_tag(&tag, &buf.iter_at_mark(&ses.start), &buf.iter_at_mark(&ses.end)); } let (ns, ne) = (buf.iter_at_mark(ts), buf.iter_at_mark(te)); set!(buf; move_mark(&ses.start, &ns), move_mark(&ses.end, &ne), apply_tag(&region_tag(buf), &ns, &ne)); let (a, b) = line_span(&ns, &ne); ses.heading.set_label(&heading_text(a, b, &ed.document().display_name(), &who(state))); place(ses); ses.entry.grab_focus(); }
    fn recall_prompt(state: &WindowState, ses: &Session, older: bool) -> bool { if ses.st.running.get() { return false; } with_win(state, |w| { let len = w.history.len(); if len == 0 { return false; } let next = match (ses.st.recalled.get(), older) { (None, true) => { ses.st.draft.replace(ses.entry.text().into()); Some(len - 1) } (Some(i), true) if i > 0 => Some(i - 1), (Some(i), false) if i + 1 < len => Some(i + 1), (Some(_), false) => None, _ => return false }; let text = next.and_then(|i| w.history.get(i).cloned()).unwrap_or_else(|| ses.st.draft.borrow().clone()); ses.st.recalled.set(next); ses.st.recalling.set(true); set!(&ses.entry; set_text(&text), set_position(-1)); ses.st.recalling.set(false); true }) }
    fn finish(state: &Rc<WindowState>, ses: &Rc<Session>, error: Option<&str>) { ses.st.running.set(false); ses.popover.set_autohide(true); ses.spinner.set_visible(false); disconnect_events(state, ses); let Some(msg) = error else { close(state, ses, Unparent::Now); return; }; let clean = super::markdown::without_nul(msg); set_status(ses, &clean, true); ses.entry.set_editable(true); ses.chips_row.set_visible(true); if let Some((r, _)) = &ses.scope { r.set_sensitive(true); } set_action_running(ses, false); if !ses.popover.is_visible() { state.toast(&clean); close(state, ses, Unparent::Now); } }
}

pub fn open(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    install_css_once("agent-inline", CSS);
    let Some(ctrl) = state.agent_controller().cloned() else {
        return;
    };
    if let Some(old) = current(state) {
        if old.st.running.get() {
            if !old.popover.is_visible() {
                place(&old);
                old.popover.popup();
            }
            old.entry.grab_focus();
            return;
        }
        close(state, &old, Unparent::Now);
    }
    if panel::is_busy(&ctrl) {
        state.toast(&format!(
            "{} is still working on the last request; wait for it or stop it",
            who(state)
        ));
        return;
    }
    let buf = editor.buffer();
    let (start, end, env_scope) = match buf.selection_bounds() {
        Some((s, e)) => (s, e, None),
        None => {
            let cur = buf.iter_at_mark(&buf.get_insert());
            let (ps, pe) = paragraph_bounds(&cur);
            let doc = editor.document();
            let env = crate::editor::pairs::enclosing_env(editor, doc.byte_offset(&cur))
                .filter(|sp| is_scope_env(&sp.name))
                .and_then(|sp| {
                    Some((
                        sp.name,
                        doc.iter_at_byte(sp.begin.start)?,
                        doc.iter_at_byte(sp.end.end)?,
                    ))
                });
            (ps, pe, env)
        }
    };
    let (start_mark, end_mark) = (
        buf.create_mark(None, &start, true),
        buf.create_mark(None, &end, false),
    );
    buf.apply_tag(&region_tag(buf), &start, &end);

    let (a, b) = line_span(&start, &end);
    let heading = set!(cls(gtk::Label::new(Some(&heading_text(a, b, &editor.document().display_name(), &who(state)))), &["caption-heading", "dim-label"]); set_xalign(0.0));
    let (scope, scope_btns) = match env_scope {
        Some((name, es, ee)) => {
            let (ea, eb) = line_span(&es, &ee);
            let elbl = if ea == eb {
                format!("Enclosing {name} (L{ea})")
            } else {
                format!("Enclosing {name} (L{ea}–{eb})")
            };
            let pb = set!(gtk::ToggleButton::with_label("Paragraph"); set_active(true));
            let eb = set!(gtk::ToggleButton::with_label(&elbl); set_group(Some(&pb)));
            a11y(&pb, "Edit paragraph scope");
            a11y(&eb, &format!("Edit enclosing {name} environment"));
            let row = set!(pack!(cls(gtk::Box::new(O::Horizontal, 0), &["linked", "lemma-inline-scope"]); &pb, &eb); set_halign(A::Start));
            let ms = [
                buf.create_mark(None, &start, true),
                buf.create_mark(None, &end, false),
                buf.create_mark(None, &es, true),
                buf.create_mark(None, &ee, false),
            ];
            (Some((row, ms)), Some((pb, eb)))
        }
        None => (None, None),
    };

    let entry = set!(gtk::Entry::new(); set_placeholder_text(Some("Describe the change, then press Enter")), set_width_chars(38), set_hexpand(true), set_activates_default(false));
    let action_btn = set!(icon_button("go-up-symbolic", "Send (Enter)", &["circular", "suggested-action"]); set_valign(A::Center), set_sensitive(false));
    a11y(&entry, "Inline edit instruction");
    a11y(&action_btn, "Send inline edit");
    let entry_row = pack!(gtk::Box::new(O::Horizontal, 6); &entry, &action_btn);
    let chips_row = set!(cls(adw::WrapBox::new(), &["lemma-inline-chips"]); set_child_spacing(4), set_line_spacing(4));
    let chip_btns: Vec<_> = QUICK_CHIPS
        .iter()
        .map(|&(l, p)| {
            let c = set!(cls(gtk::Button::with_label(l), &["flat", "lemma-inline-chip"]); set_tooltip_text(Some(p)));
            chips_row.append(&c);
            (c, p)
        })
        .collect();
    let spinner = set!(adw::Spinner::new(); set_visible(false));
    let status = set!(cls(gtk::Label::new(None), &["dim-label"]); set_xalign(0.0), set_wrap(true), set_max_width_chars(48));
    let status_row =
        set!(pack!(gtk::Box::new(O::Horizontal, 6); &spinner, &status); set_visible(false));
    let hint = set!(cls(gtk::Label::new(Some("Enter sends · Esc cancels")), &["caption", "dim-label"]); set_xalign(0.0));
    let content = set!(gtk::Box::new(O::Vertical, 6); set_margin_top(6), set_margin_bottom(6), set_margin_start(6), set_margin_end(6));
    content.append(&heading);
    if let Some((r, _)) = &scope {
        content.append(r);
    }
    pack!(&content; &entry_row, &chips_row, &status_row, &hint);
    let popover = set!(cls(gtk::Popover::new(), &[POPOVER_CSS_CLASS]); set_child(Some(&content)), set_position(gtk::PositionType::Bottom));
    let view = editor.view();
    view.adopt_popover(&popover);

    let session = Rc::new(Session {
        editor: Rc::downgrade(editor),
        popover: popover.clone(),
        heading,
        entry: entry.clone(),
        action_btn: action_btn.clone(),
        chips_row,
        scope,
        status_row,
        spinner,
        status,
        start: start_mark,
        end: end_mark,
        st: State::default(),
    });
    with_win(state, |w| w.session = Some(session.clone()));
    wire_session(state, &session, view, scope_btns, chip_btns);
    place(&session);
    popover.popup();
    entry.grab_focus();
}

fn wire_session(
    state: &Rc<WindowState>,
    ses: &Rc<Session>,
    view: &crate::editor::tex_view::TexView,
    scope_btns: Option<(gtk::ToggleButton, gtk::ToggleButton)>,
    chip_btns: Vec<(gtk::Button, &'static str)>,
) {
    if let Some((pb, eb)) = scope_btns {
        for (btn, env) in [(pb, false), (eb, true)] {
            btn.connect_toggled(cb2!(state, ses, |st, s, b| if b.is_active() {
                apply_scope(&st, &s, env);
            }));
        }
    }
    for (chip, prompt) in chip_btns {
        chip.connect_clicked(cb2!(state, ses, |st, s, _b| if !s.st.running.get() {
            set!(&s.entry; set_text(prompt), set_position(-1));
            submit(&st, prompt);
        }));
    }
    ses.entry.connect_changed(weak_cb!(ses, |s, e| {
        if !s.st.recalling.get() {
            s.st.recalled.set(None);
        }
        if !s.st.running.get() {
            s.action_btn.set_sensitive(!e.text().trim().is_empty());
        }
    }));
    ses.entry
        .connect_activate(weak_cb!(state, |s, e| submit(&s, &e.text())));
    ses.action_btn
        .connect_clicked(cb2!(state, ses, |st, s, _b| {
            if s.st.running.get() {
                cancel(&st);
            } else {
                submit(&st, &s.entry.text());
            }
        }));
    let keys =
        set!(gtk::EventControllerKey::new(); set_propagation_phase(gtk::PropagationPhase::Capture));
    let (wst, wses) = (Rc::downgrade(state), Rc::downgrade(ses));
    keys.connect_key_pressed(move |_, k, _, m| {
        use gtk::gdk::{Key, ModifierType as M};
        if k == Key::Escape
            && let Some(st) = wst.upgrade()
        {
            cancel(&st);
            return glib::Propagation::Stop;
        }
        let mods = m.intersects(
            M::SHIFT_MASK | M::CONTROL_MASK | M::ALT_MASK | M::SUPER_MASK | M::META_MASK,
        );
        let older = matches!(k, Key::Up | Key::KP_Up);
        if (older || matches!(k, Key::Down | Key::KP_Down))
            && !mods
            && let (Some(st), Some(s)) = (wst.upgrade(), wses.upgrade())
            && recall_prompt(&st, &s, older)
        {
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    ses.popover.add_controller(keys);
    ses.popover
        .connect_closed(cb2!(state, ses, |st, s, _p| if !s.st.running.get() {
            close(&st, &s, Unparent::Later);
        }));
    if let Some(adj) = view.vadjustment() {
        let id = adj.connect_value_changed(weak_cb!(ses, |s, _a| place(&s)));
        ses.st.signals.borrow_mut().push(&adj, id);
    }
    let id = view.connect_unrealize(cb2!(state, ses, |st, s, _v| close(
        &st,
        &s,
        Unparent::TabGoes
    )));
    ses.st.signals.borrow_mut().push(view, id);
}

pub fn submit(state: &Rc<WindowState>, instruction: &str) {
    let (Some(ses), instr) = (current(state), instruction.trim()) else {
        return;
    };
    if instr.is_empty() || ses.st.running.get() {
        return;
    }
    let (Some(ed), Some(ctrl)) = (ses.editor.upgrade(), state.agent_controller().cloned()) else {
        return;
    };
    let (doc, buf) = (ed.document().clone(), ed.buffer());
    let (s, e) = (buf.iter_at_mark(&ses.start), buf.iter_at_mark(&ses.end));
    let (range, region, (a, b)) = (
        doc.byte_offset(&s)..doc.byte_offset(&e),
        buf.text(&s, &e, false).to_string(),
        line_span(&s, &e),
    );
    let generic =
        super::bridge::acp_flavor(panel::backend(state)) == lemma_agent::AcpFlavor::Generic;
    let text = inline_prompt(
        instr,
        &state.workspace.root().agent_name(doc.path()),
        a,
        b,
        region.is_empty(),
        generic,
    );
    let uri = glib::filename_to_uri(doc.path(), None)
        .map(String::from)
        .unwrap_or_else(|_| format!("file://{}", lemma_core::agent_path(doc.path())));
    let blocks = vec![
        PromptBlock::Text(text),
        PromptBlock::Resource {
            uri: format!("{uri}#L{a}-L{b}"),
            mime: panel::mime_for(doc.path()).into(),
            text: region,
        },
    ];
    follow_turn(state, &ses, &ctrl);
    ses.st.error.replace(None);
    ses.st.running.set(true);
    ses.popover.set_autohide(false);
    ses.entry.set_editable(false);
    ses.chips_row.set_visible(false);
    ses.spinner.set_visible(true);
    if let Some((r, _)) = &ses.scope {
        r.set_sensitive(false);
    }
    set_action_running(&ses, true);
    set_status(&ses, &format!("{} is editing…", who(state)), false);
    if panel::send_prompt(
        state,
        blocks,
        PromptOrigin::Inline {
            path: doc.path().to_path_buf(),
            range,
        },
    ) {
        with_win(state, |w| {
            if w.history.back().is_none_or(|l| l != instr) {
                if w.history.len() == HISTORY_LEN {
                    w.history.pop_front();
                }
                w.history.push_back(instr.to_owned());
            }
        });
    } else {
        finish(
            state,
            &ses,
            Some(&format!(
                "{} is busy; try again when it has finished",
                who(state)
            )),
        );
    }
}

fn follow_turn(state: &Rc<WindowState>, ses: &Rc<Session>, ctrl: &Rc<AgentController>) {
    disconnect_events(state, ses);
    let ev = ctrl.connect_event(cb2!(state, ses, |st, s, event| if s.st.running.get() {
        match event {
            AgentEvent::ToolCall { title, kind, .. } => set_status(
                &s,
                &format!("{}…", panel::tool_display(title, kind).0),
                false,
            ),
            AgentEvent::Permission { .. } => {
                set_status(&s, "Waiting for your answer in the agent panel", false)
            }
            AgentEvent::Error(m) => {
                let m = super::markdown::without_nul(m).into_owned();
                set_status(&s, &m, true);
                s.st.error.replace(Some(m));
            }
            AgentEvent::TurnEnded(r) => {
                let err = s.st.error.take().or_else(|| match r {
                    StopReason::EndTurn => None,
                    StopReason::Cancelled => {
                        Some(format!("{} stopped before finishing the edit", who(&st)))
                    }
                    StopReason::MaxTokens => {
                        Some("Stopped: the answer reached the token limit".into())
                    }
                    StopReason::MaxTurnRequests => {
                        Some("Stopped: the turn reached its request limit".into())
                    }
                    StopReason::Refusal => Some(format!("{} declined the edit", who(&st))),
                });
                finish(&st, &s, err.as_deref());
            }
            AgentEvent::Exited(_) => finish(&st, &s, Some(&format!("{} exited", who(&st)))),
            _ => {}
        }
    }));
    let st = ctrl.connect_state_changed(cb2!(state, ses, |st, s, agent| if s.st.running.get() {
        match agent {
            AgentState::Failed(m) => finish(&st, &s, Some(m)),
            AgentState::Stopped => finish(&st, &s, Some(&format!("{} was stopped", who(&st)))),
            _ => {}
        }
    }));
    ses.st.events.replace(vec![ev, st]);
}

fn close(state: &WindowState, ses: &Rc<Session>, unparent: Unparent) {
    if ses.st.closed.replace(true) {
        return;
    }
    with_win(state, |w| {
        if w.session.as_ref().is_some_and(|s| Rc::ptr_eq(s, ses)) {
            w.session = None;
        }
    });
    disconnect_events(state, ses);
    ses.st.signals.borrow_mut().clear();
    let editor = ses.editor.upgrade();
    if let Some(ed) = &editor {
        let buf = ed.buffer();
        if !ses.start.is_deleted() && !ses.end.is_deleted() {
            if let Some(t) = buf.tag_table().lookup(REGION_TAG) {
                buf.remove_tag(
                    &t,
                    &buf.iter_at_mark(&ses.start),
                    &buf.iter_at_mark(&ses.end),
                );
            }
            set!(buf; delete_mark(&ses.start), delete_mark(&ses.end));
        }
        if let Some((_, ms)) = &ses.scope {
            for m in ms.iter().filter(|m| !m.is_deleted()) {
                buf.delete_mark(m);
            }
        }
    }
    let pop = ses.popover.clone();
    let keep_focus = unparent != Unparent::TabGoes
        && editor
            .as_ref()
            .is_some_and(|e| e.view().is_mapped() && e.view().grab_focus());
    if let Some(root) = pop.root()
        && root.focus().is_some_and(|f| f.is_ancestor(&pop))
        && !keep_focus
    {
        root.set_focus(None::<&gtk::Widget>);
    }
    if unparent != Unparent::TabGoes && pop.is_visible() {
        pop.popdown();
    }
    match unparent {
        Unparent::Now => pop.unparent(),
        Unparent::TabGoes => {
            pop.unparent();
            if let Some(ed) = &editor {
                unparent_popovers(ed.view());
            }
        }
        Unparent::Later => {
            glib::idle_add_local_once(move || {
                if pop.parent().is_some() {
                    pop.unparent();
                }
            });
        }
    }
    if let Some(ed) = editor
        && unparent != Unparent::TabGoes
        && ed.view().is_mapped()
    {
        ed.view().grab_focus();
    }
}

const CSS: &str = "
.lemma-inline-chip { min-height: 22px; padding: 1px 8px; border-radius: 999px; font-size: 0.84em; border: 1px solid var(--border-color); background-color: alpha(currentColor, 0.04); }
.lemma-inline-chip:hover { background-color: alpha(currentColor, 0.10); border-color: color-mix(in srgb, var(--accent-color) 55%, var(--border-color)); }
.lemma-inline-scope button { min-height: 24px; padding: 1px 8px; font-size: 0.84em; }
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[rustfmt::skip]
    fn scope_env_heading_and_prompt() {
        for e in ["proof", "theorem", "lemma", "align", "align*", "equation*"] { assert!(is_scope_env(e)); }
        for e in ["document", "itemize", "figure", "table", "abstract"] { assert!(!is_scope_env(e)); }
        assert_eq!((heading_text(5, 5, "main.tex", "Claude"), heading_text(5, 12, "main.tex", "Claude")), ("Edit line 5 of main.tex with Claude".into(), "Edit lines 5–12 of main.tex with Claude".into()));
        let t = inline_prompt("Make it shorter", "main.tex", 12, 14, false, false);
        assert!(t.starts_with("Make it shorter\n\n(Inline edit of lines 12–14 of main.tex") && t.contains("mcp__lemma__edit") && t.contains("do not edit anything outside it"));
        assert!(inline_prompt("Add a remark", "a.tex", 3, 3, true, false).contains("the empty region at line 3 of a.tex: insert"));
        let g = inline_prompt("Make it shorter", "main.tex", 12, 14, false, true);
        assert!(!g.contains("mcp__lemma__") && g.contains("with the edit tool of Lemma's MCP server (\"lemma\") on main.tex"));
    }
}
