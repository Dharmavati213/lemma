//! Ctrl+K inline edit (WP2.5; QoL P1).
//!
//! # Contract
//!
//! [`install`] (once per window) adds the action `win.agent-inline-edit` with the default
//! accelerator Ctrl+K ([`crate::app::set_default_accels`]); it runs [`open`] on the active editor.
//!
//! [`open`] marks the region (the selection, or the paragraph at the cursor without one) with a
//! light tint and shows a popover below it with a one-line entry. Enter ([`submit`]) sends a
//! prompt with `PromptOrigin::Inline { path, range }` (UTF-8 byte offsets of the region at that
//! moment) whose text is the user's instruction followed by a note that tells the agent to
//! change **only** that region of that file, with `mcp__lemma__edit` (the edit tool of Lemma's
//! MCP server, for the agents that name it otherwise); the region itself goes
//! along as a resource (`file://…#L<a>-L<b>`). The popover then shows progress (the tool the
//! agent is running, or that it waits for a permission answer in the panel) and closes when the
//! turn ends; its hunks are ordinary hunks. An error the agent reports shows at once, and the
//! popover stays open with it when the turn ends (an `Error` comes before the `TurnEnded` of a
//! prompt the agent answered with an error), ready for another try; an error alone does not end
//! the edit (it may be about something else: a refused model, another prompt), so Esc still
//! cancels the turn. A start of the agent that fails (its state becomes `Failed`), a stop, and a
//! turn that ends other than by itself (Stop in the pane, an agent that died, a token limit, a
//! refusal) end it with the reason. Esc ([`cancel`]) cancels the turn, also while the prompt still waits
//! for the agent to start, or just closes the popover before anything was sent. The popover
//! follows the region when the view scrolls.

use super::{AgentController, AgentState, PromptBlock, PromptOrigin, panel};
use crate::editor::Editor;
use crate::window::WindowState;
use adw::prelude::*;
use lemma_agent::{AgentEvent, StopReason};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::{Rc, Weak};

/// The tag that tints the region being edited.
pub const REGION_TAG: &str = "lemma-inline-region";
/// The CSS class of the inline-edit popover.
const POPOVER_CSS_CLASS: &str = "lemma-inline-edit";
/// Prompts remembered per window for Up/Down recall in the inline-edit entry.
const HISTORY_LEN: usize = 20;
/// One-click mathematician prompt chips shown below the inline-edit entry.
const QUICK_CHIPS: &[(&str, &str)] = &[
    (
        "Check proof",
        "Check this proof for logical gaps, missing hypotheses, or edge cases",
    ),
    (
        "Tighten prose",
        "Tighten the prose for clarity while keeping mathematical notation intact",
    ),
    (
        "Convert to align*",
        "Convert the math in this region into an align* environment",
    ),
    (
        "Expand steps",
        "Expand the intermediate steps so the derivation is easier to follow",
    ),
];

/// Alternate marks for the Paragraph vs Enclosing `<env>` scope toggle.
struct ScopeMarks {
    para_start: gtk::TextMark,
    para_end: gtk::TextMark,
    env_start: gtk::TextMark,
    env_end: gtk::TextMark,
}

/// One open inline edit.
struct Session {
    editor: Weak<Editor>,
    popover: gtk::Popover,
    heading: gtk::Label,
    entry: gtk::Entry,
    action_button: gtk::Button,
    chips_row: adw::WrapBox,
    scope_row: Option<gtk::Box>,
    scope_marks: Option<ScopeMarks>,
    status_row: gtk::Box,
    spinner: adw::Spinner,
    status: gtk::Label,
    start: gtk::TextMark,
    end: gtk::TextMark,
    /// The prompt was sent and its turn has not ended.
    running: Cell<bool>,
    /// The last error the agent reported while the turn ran.
    error: RefCell<Option<String>>,
    /// [`close`] ran.
    closed: Cell<bool>,
    /// Controller callbacks (events, state changes) and view handlers to disconnect.
    events: RefCell<Vec<super::SignalId>>,
    scroll: RefCell<Option<(glib::WeakRef<gtk::Adjustment>, glib::SignalHandlerId)>>,
    unrealize: RefCell<Option<glib::SignalHandlerId>>,
    /// Currently recalled index into this window's inline prompt history.
    recalled: Cell<Option<usize>>,
    /// Draft text saved before stepping into history with Up.
    draft: RefCell<String>,
    /// True while Up/Down recall sets the entry text.
    recalling: Cell<bool>,
}

thread_local! {
    static SESSIONS: RefCell<Vec<(glib::WeakRef<adw::ApplicationWindow>, Rc<Session>)>> =
        const { RefCell::new(Vec::new()) };
    static HISTORIES: RefCell<Vec<(glib::WeakRef<adw::ApplicationWindow>, VecDeque<String>)>> =
        const { RefCell::new(Vec::new()) };
}

fn remember_prompt(state: &WindowState, text: &str) {
    if text.is_empty() {
        return;
    }
    HISTORIES.with_borrow_mut(|histories| {
        histories.retain(|(w, _)| w.upgrade().is_some());
        let list = if let Some((_, list)) = histories
            .iter_mut()
            .find(|(w, _)| w.upgrade().as_ref() == Some(&state.window))
        {
            list
        } else {
            histories.push((state.window.downgrade(), VecDeque::new()));
            &mut histories.last_mut().expect("just pushed").1
        };
        if list.back().is_some_and(|last| last == text) {
            return;
        }
        if list.len() == HISTORY_LEN {
            list.pop_front();
        }
        list.push_back(text.to_owned());
    });
}

fn recall_prompt(state: &WindowState, session: &Session, older: bool) -> bool {
    if session.running.get() {
        return false;
    }
    HISTORIES.with_borrow_mut(|histories| {
        histories.retain(|(w, _)| w.upgrade().is_some());
        let Some((_, list)) = histories
            .iter()
            .find(|(w, _)| w.upgrade().as_ref() == Some(&state.window))
        else {
            return false;
        };
        let len = list.len();
        if len == 0 {
            return false;
        }
        let recalled = session.recalled.get();
        let next = match (recalled, older) {
            (None, true) => {
                session.draft.replace(session.entry.text().to_string());
                Some(len - 1)
            }
            (Some(i), true) if i > 0 => Some(i - 1),
            (Some(i), false) if i + 1 < len => Some(i + 1),
            (Some(_), false) => None,
            _ => return false,
        };
        let text = match next {
            Some(i) => list.get(i).cloned().unwrap_or_default(),
            None => session.draft.borrow().clone(),
        };
        session.recalled.set(next);
        session.recalling.set(true);
        session.entry.set_text(&text);
        session.entry.set_position(-1);
        session.recalling.set(false);
        true
    })
}

fn current(state: &WindowState) -> Option<Rc<Session>> {
    SESSIONS.with_borrow_mut(|sessions| {
        sessions.retain(|(w, _)| w.upgrade().is_some());
        sessions
            .iter()
            .find(|(w, _)| w.upgrade().as_ref() == Some(&state.window))
            .map(|(_, s)| s.clone())
    })
}

fn set_session(state: &WindowState, session: Option<Rc<Session>>) {
    SESSIONS.with_borrow_mut(|sessions| {
        sessions.retain(|(w, _)| w.upgrade().is_some_and(|w| w != state.window));
        if let Some(session) = session {
            sessions.push((state.window.downgrade(), session));
        }
    });
}

/// Adds `win.agent-inline-edit` (see the module docs).
pub fn install(state: &Rc<WindowState>) {
    crate::build_ui::install_css_once("agent-inline", CSS);
    let action = gio::SimpleAction::new("agent-inline-edit", None);
    let weak = Rc::downgrade(state);
    action.connect_activate(move |_, _| {
        let Some(state) = weak.upgrade() else {
            return;
        };
        match state.active_editor() {
            Some(editor) => open(&state, &editor),
            None => state.toast(&format!("Open a document to edit it with {}", who(&state))),
        }
    });
    state.window.add_action(&action);
    crate::app::set_default_accels(state, &[("win.agent-inline-edit", &["<Control>k"])]);
}

/// The tab of `editor` closes: its session goes, and so does every inline-edit popover still
/// on its view. A session closed with Esc (or by a click elsewhere) unparents its popover from
/// an idle callback; when the tab closed before that ran, with no session left to take the
/// popover along, it stayed on the view, and a GtkTextView disposed with a popover still
/// parented prints "GtkPopover is not a child of …" without end.
pub fn detach(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    if let Some(session) = current(state)
        && session
            .editor
            .upgrade()
            .is_some_and(|e| Rc::ptr_eq(&e, editor))
    {
        close(state, &session, Unparent::TabGoes);
    }
    let mut child = editor.view().first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        if widget.is::<gtk::Popover>() && widget.has_css_class(POPOVER_CSS_CLASS) {
            widget.unparent();
        }
    }
}

/// The paragraph around `at`: from the line after the previous blank line to the end of the
/// line before the next one (both iters on `at`'s buffer). On a blank line, the empty range at
/// its start.
pub fn paragraph_bounds(at: &gtk::TextIter) -> (gtk::TextIter, gtk::TextIter) {
    let blank = |iter: &gtk::TextIter| {
        let mut end = *iter;
        if !end.ends_line() {
            end.forward_to_line_end();
        }
        let mut start = *iter;
        start.set_line_offset(0);
        start.slice(&end).trim().is_empty()
    };
    let mut start = *at;
    start.set_line_offset(0);
    if blank(&start) {
        return (start, start);
    }
    loop {
        let mut prev = start;
        if !prev.backward_line() || blank(&prev) {
            break;
        }
        start = prev;
    }
    let mut end = *at;
    end.set_line_offset(0);
    loop {
        let mut next = end;
        if !next.forward_line() || blank(&next) {
            break;
        }
        end = next;
    }
    if !end.ends_line() {
        end.forward_to_line_end();
    }
    (start, end)
}

/// Opens the inline-edit popover in `editor` (see the module docs).
pub fn open(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    crate::build_ui::install_css_once("agent-inline", CSS);
    let Some(controller) = state.agent_controller().cloned() else {
        return;
    };
    if let Some(old) = current(state) {
        if old.running.get() {
            if !old.popover.is_visible() {
                place(&old);
                old.popover.popup();
            }
            old.entry.grab_focus();
            return;
        }
        close(state, &old, Unparent::Now);
    }
    if panel::is_busy(&controller) {
        state.toast(&format!(
            "{} is still working on the last request; wait for it or stop it",
            who(state)
        ));
        return;
    }
    let buffer = editor.buffer();
    let selection = buffer.selection_bounds();
    let (start, end, env_scope) = match selection {
        Some((s, e)) => (s, e, None),
        None => {
            let cursor = buffer.iter_at_mark(&buffer.get_insert());
            let (ps, pe) = paragraph_bounds(&cursor);
            let doc = editor.document();
            let env_scope = crate::editor::pairs::enclosing_env(editor, doc.byte_offset(&cursor))
                .filter(|span| is_scope_env(&span.name))
                .and_then(|span| {
                    let es = doc.iter_at_byte(span.begin.start)?;
                    let ee = doc.iter_at_byte(span.end.end)?;
                    Some((span.name, es, ee))
                });
            (ps, pe, env_scope)
        }
    };
    let start_mark = buffer.create_mark(None, &start, true);
    let end_mark = buffer.create_mark(None, &end, false);
    let tag = region_tag(buffer);
    buffer.apply_tag(&tag, &start, &end);

    let (a, b) = line_span(&start, &end);
    let name = editor.document().display_name();
    let heading = gtk::Label::builder()
        .label(heading_text(a, b, &name, &who(state)))
        .xalign(0.0)
        .build();
    heading.add_css_class("caption-heading");
    heading.add_css_class("dim-label");

    let (scope_row, scope_buttons, scope_marks) =
        if let Some((env_name, env_start, env_end)) = env_scope {
            let (ea, eb) = line_span(&env_start, &env_end);
            let env_label = if ea == eb {
                format!("Enclosing {env_name} (L{ea})")
            } else {
                format!("Enclosing {env_name} (L{ea}–{eb})")
            };
            let para_btn = gtk::ToggleButton::builder()
                .label("Paragraph")
                .active(true)
                .build();
            para_btn.update_property(&[gtk::accessible::Property::Label("Edit paragraph scope")]);
            let env_btn = gtk::ToggleButton::builder()
                .label(&env_label)
                .group(&para_btn)
                .build();
            env_btn.update_property(&[gtk::accessible::Property::Label(&format!(
                "Edit enclosing {env_name} environment"
            ))]);
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            row.add_css_class("linked");
            row.add_css_class("lemma-inline-scope");
            row.set_halign(gtk::Align::Start);
            row.append(&para_btn);
            row.append(&env_btn);
            let marks = ScopeMarks {
                para_start: buffer.create_mark(None, &start, true),
                para_end: buffer.create_mark(None, &end, false),
                env_start: buffer.create_mark(None, &env_start, true),
                env_end: buffer.create_mark(None, &env_end, false),
            };
            (Some(row), Some((para_btn, env_btn)), Some(marks))
        } else {
            (None, None, None)
        };

    let entry = gtk::Entry::builder()
        .placeholder_text("Describe the change, then press Enter")
        .width_chars(38)
        .hexpand(true)
        .activates_default(false)
        .build();
    entry.update_property(&[gtk::accessible::Property::Label("Inline edit instruction")]);
    let action_button = gtk::Button::builder()
        .icon_name("go-up-symbolic")
        .tooltip_text("Send (Enter)")
        .valign(gtk::Align::Center)
        .sensitive(false)
        .build();
    action_button.add_css_class("circular");
    action_button.add_css_class("suggested-action");
    action_button.update_property(&[gtk::accessible::Property::Label("Send inline edit")]);
    let entry_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    entry_row.append(&entry);
    entry_row.append(&action_button);

    let chips_row = adw::WrapBox::builder()
        .child_spacing(4)
        .line_spacing(4)
        .build();
    chips_row.add_css_class("lemma-inline-chips");
    let mut chip_buttons: Vec<(gtk::Button, &'static str)> = Vec::with_capacity(QUICK_CHIPS.len());
    for &(label, prompt) in QUICK_CHIPS {
        let chip = gtk::Button::builder()
            .label(label)
            .tooltip_text(prompt)
            .build();
        chip.add_css_class("flat");
        chip.add_css_class("lemma-inline-chip");
        chips_row.append(&chip);
        chip_buttons.push((chip, prompt));
    }

    let spinner = adw::Spinner::new();
    spinner.set_visible(false);
    let status = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .max_width_chars(48)
        .build();
    status.add_css_class("dim-label");
    let status_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    status_row.append(&spinner);
    status_row.append(&status);
    status_row.set_visible(false);
    let hint = gtk::Label::builder()
        .label("Enter sends · Esc cancels")
        .xalign(0.0)
        .build();
    hint.add_css_class("caption");
    hint.add_css_class("dim-label");
    let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
    content.set_margin_top(6);
    content.set_margin_bottom(6);
    content.set_margin_start(6);
    content.set_margin_end(6);
    content.append(&heading);
    if let Some(scope_row) = &scope_row {
        content.append(scope_row);
    }
    content.append(&entry_row);
    content.append(&chips_row);
    content.append(&status_row);
    content.append(&hint);
    let popover = gtk::Popover::builder()
        .child(&content)
        .position(gtk::PositionType::Bottom)
        .autohide(true)
        .has_arrow(true)
        .build();
    popover.add_css_class(POPOVER_CSS_CLASS);
    let view = editor.view();
    view.adopt_popover(&popover);

    let session = Rc::new(Session {
        editor: Rc::downgrade(editor),
        popover: popover.clone(),
        heading,
        entry: entry.clone(),
        action_button: action_button.clone(),
        chips_row,
        scope_row,
        scope_marks,
        status_row,
        spinner,
        status,
        start: start_mark,
        end: end_mark,
        running: Cell::new(false),
        error: RefCell::new(None),
        closed: Cell::new(false),
        events: RefCell::new(Vec::new()),
        scroll: RefCell::new(None),
        unrealize: RefCell::new(None),
        recalled: Cell::new(None),
        draft: RefCell::new(String::new()),
        recalling: Cell::new(false),
    });
    set_session(state, Some(session.clone()));

    if let Some((para_btn, env_btn)) = scope_buttons {
        let (weak, ses) = (Rc::downgrade(state), Rc::downgrade(&session));
        para_btn.connect_toggled(move |btn| {
            if btn.is_active()
                && let (Some(state), Some(session)) = (weak.upgrade(), ses.upgrade())
            {
                apply_scope(&state, &session, false);
            }
        });
        let (weak, ses) = (Rc::downgrade(state), Rc::downgrade(&session));
        env_btn.connect_toggled(move |btn| {
            if btn.is_active()
                && let (Some(state), Some(session)) = (weak.upgrade(), ses.upgrade())
            {
                apply_scope(&state, &session, true);
            }
        });
    }
    for (chip, prompt) in chip_buttons {
        let (weak, ses) = (Rc::downgrade(state), Rc::downgrade(&session));
        chip.connect_clicked(move |_| {
            let (Some(state), Some(session)) = (weak.upgrade(), ses.upgrade()) else {
                return;
            };
            if session.running.get() {
                return;
            }
            session.entry.set_text(prompt);
            session.entry.set_position(-1);
            submit(&state, prompt);
        });
    }

    let ses = Rc::downgrade(&session);
    entry.connect_changed(move |entry| {
        if let Some(session) = ses.upgrade() {
            if !session.recalling.get() {
                session.recalled.set(None);
            }
            if !session.running.get() {
                session
                    .action_button
                    .set_sensitive(!entry.text().trim().is_empty());
            }
        }
    });
    let weak = Rc::downgrade(state);
    entry.connect_activate(move |entry| {
        if let Some(state) = weak.upgrade() {
            submit(&state, &entry.text());
        }
    });
    let (weak, ses) = (Rc::downgrade(state), Rc::downgrade(&session));
    action_button.connect_clicked(move |_| {
        let (Some(state), Some(session)) = (weak.upgrade(), ses.upgrade()) else {
            return;
        };
        if session.running.get() {
            cancel(&state);
        } else {
            submit(&state, &session.entry.text());
        }
    });
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let (weak, ses) = (Rc::downgrade(state), Rc::downgrade(&session));
    keys.connect_key_pressed(move |_, keyval, _, mods| {
        use gtk::gdk::{Key, ModifierType as M};
        if keyval == Key::Escape
            && let Some(state) = weak.upgrade()
        {
            cancel(&state);
            return glib::Propagation::Stop;
        }
        let modified = mods.intersects(
            M::SHIFT_MASK | M::CONTROL_MASK | M::ALT_MASK | M::SUPER_MASK | M::META_MASK,
        );
        let older = matches!(keyval, Key::Up | Key::KP_Up);
        if (older || matches!(keyval, Key::Down | Key::KP_Down))
            && !modified
            && let (Some(state), Some(session)) = (weak.upgrade(), ses.upgrade())
            && recall_prompt(&state, &session, older)
        {
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    popover.add_controller(keys);
    let (weak, ses) = (Rc::downgrade(state), Rc::downgrade(&session));
    popover.connect_closed(move |_| {
        // Closed by a click elsewhere: a running turn goes on (the panel shows it); otherwise
        // the edit is over.
        if let (Some(state), Some(session)) = (weak.upgrade(), ses.upgrade())
            && !session.running.get()
        {
            close(&state, &session, Unparent::Later);
        }
    });
    let adjustment = view.vadjustment();
    if let Some(adjustment) = &adjustment {
        let ses = Rc::downgrade(&session);
        let handler = adjustment.connect_value_changed(move |_| {
            if let Some(session) = ses.upgrade() {
                place(&session);
            }
        });
        session
            .scroll
            .replace(Some((adjustment.downgrade(), handler)));
    }
    // The view going (its tab closed) takes the popover with it.
    let (weak, ses) = (Rc::downgrade(state), Rc::downgrade(&session));
    let handler = view.connect_unrealize(move |_| {
        if let (Some(state), Some(session)) = (weak.upgrade(), ses.upgrade()) {
            close(&state, &session, Unparent::TabGoes);
        }
    });
    session.unrealize.replace(Some(handler));

    place(&session);
    popover.popup();
    entry.grab_focus();
}

/// Environments that merit a one-click scope toggle ("Paragraph" vs "Enclosing <env>")
/// when Ctrl+K opens without an explicit selection.
fn is_scope_env(name: &str) -> bool {
    let base = name.strip_suffix('*').unwrap_or(name);
    matches!(
        base,
        "proof"
            | "theorem"
            | "thm"
            | "lemma"
            | "lem"
            | "proposition"
            | "prop"
            | "corollary"
            | "cor"
            | "conjecture"
            | "conj"
            | "definition"
            | "defn"
            | "def"
            | "remark"
            | "rem"
            | "example"
            | "ex"
            | "exercise"
            | "claim"
            | "fact"
            | "assumption"
            | "axiom"
            | "notation"
            | "observation"
            | "problem"
            | "solution"
            | "question"
            | "align"
            | "alignat"
            | "equation"
            | "gather"
            | "multline"
            | "flalign"
            | "eqnarray"
            | "subequations"
    )
}

fn heading_text(a: i32, b: i32, name: &str, agent: &str) -> String {
    if a == b {
        format!("Edit line {a} of {name} with {agent}")
    } else {
        format!("Edit lines {a}–{b} of {name} with {agent}")
    }
}

/// Switches the active inline-edit region between the cursor's paragraph and the enclosing
/// theorem/proof/math environment, keeping keyboard focus in the instruction entry.
fn apply_scope(state: &WindowState, session: &Session, use_env: bool) {
    if session.running.get() {
        return;
    }
    let (Some(editor), Some(marks)) = (session.editor.upgrade(), &session.scope_marks) else {
        return;
    };
    let buffer = editor.buffer();
    let (target_start_mark, target_end_mark) = if use_env {
        (&marks.env_start, &marks.env_end)
    } else {
        (&marks.para_start, &marks.para_end)
    };
    if session.start.is_deleted()
        || session.end.is_deleted()
        || target_start_mark.is_deleted()
        || target_end_mark.is_deleted()
    {
        return;
    }
    let old_start = buffer.iter_at_mark(&session.start);
    let old_end = buffer.iter_at_mark(&session.end);
    if let Some(tag) = buffer.tag_table().lookup(REGION_TAG) {
        buffer.remove_tag(&tag, &old_start, &old_end);
    }
    let new_start = buffer.iter_at_mark(target_start_mark);
    let new_end = buffer.iter_at_mark(target_end_mark);
    buffer.move_mark(&session.start, &new_start);
    buffer.move_mark(&session.end, &new_end);
    let tag = region_tag(buffer);
    buffer.apply_tag(&tag, &new_start, &new_end);
    let (a, b) = line_span(&new_start, &new_end);
    let name = editor.document().display_name();
    session
        .heading
        .set_label(&heading_text(a, b, &name, &who(state)));
    place(session);
    session.entry.grab_focus();
}

/// Points the popover at the region's last line.
fn place(session: &Session) {
    let Some(editor) = session.editor.upgrade() else {
        return;
    };
    let view = editor.view();
    let buffer = editor.buffer();
    let start = buffer.iter_at_mark(&session.start);
    let end = buffer.iter_at_mark(&session.end);
    let first = view.iter_location(&start);
    let last = view.iter_location(&end);
    let (x, y) = view.buffer_to_window_coords(gtk::TextWindowType::Widget, first.x(), last.y());
    let height = last.height().max(1);
    let visible = view.visible_rect();
    let width = view.width();
    let x = x.clamp(0, (width - 1).max(0));
    // Keep the arrow inside the view while the region is scrolled away.
    let y = y.clamp(0, (visible.height() - height).max(0));
    session
        .popover
        .set_pointing_to(Some(&gtk::gdk::Rectangle::new(x, y, 1, height)));
}

fn region_tag(buffer: &sourceview5::Buffer) -> gtk::TextTag {
    let accent = adw::StyleManager::default().accent_color_rgba();
    let bg = gtk::gdk::RGBA::new(accent.red(), accent.green(), accent.blue(), 0.16);
    let para_bg = gtk::gdk::RGBA::new(accent.red(), accent.green(), accent.blue(), 0.08);
    let table = buffer.tag_table();
    if let Some(tag) = table.lookup(REGION_TAG) {
        tag.set_background_rgba(Some(&bg));
        tag.set_paragraph_background_rgba(Some(&para_bg));
        return tag;
    }
    let tag = gtk::TextTag::builder()
        .name(REGION_TAG)
        .background_rgba(&bg)
        .paragraph_background_rgba(&para_bg)
        .build();
    table.add(&tag);
    tag
}

fn set_status(session: &Session, text: &str, is_error: bool) {
    session.status.set_text(text);
    if is_error {
        session.status.remove_css_class("dim-label");
        session.status.add_css_class("error");
    } else {
        session.status.remove_css_class("error");
        session.status.add_css_class("dim-label");
    }
    session.status_row.set_visible(!text.is_empty());
}

fn set_action_running(session: &Session, running: bool) {
    if running {
        session
            .action_button
            .set_icon_name("media-playback-stop-symbolic");
        session.action_button.set_tooltip_text(Some("Cancel (Esc)"));
        session
            .action_button
            .update_property(&[gtk::accessible::Property::Label("Cancel inline edit")]);
        session.action_button.remove_css_class("suggested-action");
        session.action_button.add_css_class("destructive-action");
        session.action_button.set_sensitive(true);
    } else {
        session.action_button.set_icon_name("go-up-symbolic");
        session.action_button.set_tooltip_text(Some("Send (Enter)"));
        session
            .action_button
            .update_property(&[gtk::accessible::Property::Label("Send inline edit")]);
        session.action_button.remove_css_class("destructive-action");
        session.action_button.add_css_class("suggested-action");
        session
            .action_button
            .set_sensitive(!session.entry.text().trim().is_empty());
    }
}

/// 1-based first and last line of `[start, end)` (a region ending at a line start does not
/// include that line).
fn line_span(start: &gtk::TextIter, end: &gtk::TextIter) -> (i32, i32) {
    let a = start.line() + 1;
    let mut b = end.line() + 1;
    if end.starts_line() && end.offset() > start.offset() {
        b -= 1;
    }
    (a, b.max(a))
}

/// The popover of the open inline edit, if any.
pub fn popover(state: &WindowState) -> Option<gtk::Popover> {
    current(state).map(|s| s.popover.clone())
}

/// The entry of the open inline edit, if any.
pub fn entry(state: &WindowState) -> Option<gtk::Entry> {
    current(state).map(|s| s.entry.clone())
}

/// The progress text of the open inline edit, if any.
pub fn status(state: &WindowState) -> Option<String> {
    current(state).map(|s| s.status.text().to_string())
}

/// Sends `instruction` for the open inline edit, as Enter does (see the module docs).
pub fn submit(state: &Rc<WindowState>, instruction: &str) {
    let Some(session) = current(state) else {
        return;
    };
    let instruction = instruction.trim();
    if instruction.is_empty() || session.running.get() {
        return;
    }
    let (Some(editor), Some(controller)) =
        (session.editor.upgrade(), state.agent_controller().cloned())
    else {
        return;
    };
    let doc = editor.document().clone();
    let buffer = editor.buffer();
    let start = buffer.iter_at_mark(&session.start);
    let end = buffer.iter_at_mark(&session.end);
    let range = doc.byte_offset(&start)..doc.byte_offset(&end);
    let region = buffer.text(&start, &end, false).to_string();
    let (a, b) = line_span(&start, &end);
    // In the prompt, so named as the agent is shown every file: with `/` on every system.
    let file = state.workspace.root().agent_name(doc.path());
    // The other ACP agents name Lemma's MCP tools their own way (see `bridge::GENERIC_APPEND`).
    // The agent that runs gets the prompt, also when `config.toml` names another one by now.
    let generic =
        super::bridge::acp_flavor(panel::backend(state)) == lemma_agent::AcpFlavor::Generic;
    let text = inline_prompt(instruction, &file, a, b, region.is_empty(), generic);
    let uri = glib::filename_to_uri(doc.path(), None)
        .map(|u| u.to_string())
        .unwrap_or_else(|_| format!("file://{}", lemma_core::agent_path(doc.path())));
    let blocks = vec![
        PromptBlock::Text(text),
        PromptBlock::Resource {
            uri: format!("{uri}#L{a}-L{b}"),
            mime: panel::mime_for(doc.path()).into(),
            text: region,
        },
    ];
    let origin = PromptOrigin::Inline {
        path: doc.path().to_path_buf(),
        range,
    };
    // Follow the turn before sending: the stub bridge answers at once.
    follow_turn(state, &session, &controller);
    session.error.replace(None);
    session.running.set(true);
    session.popover.set_autohide(false);
    // Read-only rather than insensitive: an insensitive entry loses the focus without a
    // focus-out, and GtkText then warns from its cursor blink ("did not receive a focus-out
    // event"); the entry also keeps the focus, so Esc still reaches the popover.
    session.entry.set_editable(false);
    session.chips_row.set_visible(false);
    if let Some(scope_row) = &session.scope_row {
        scope_row.set_sensitive(false);
    }
    set_action_running(&session, true);
    session.spinner.set_visible(true);
    set_status(&session, &format!("{} is editing…", who(state)), false);
    if panel::send_prompt(state, blocks, origin) {
        remember_prompt(state, instruction);
    } else {
        let busy = format!("{} is busy; try again when it has finished", who(state));
        finish(state, &session, Some(&busy));
    }
}

/// What messages call the window's agent ("Claude", "Pi", "Codex", …).
fn who(state: &WindowState) -> String {
    super::bridge::agent_label(panel::backend(state), &state.config.agent)
}

/// The prompt text of an inline edit of lines `a`–`b` of `file`. `generic`: the agent is not
/// Claude Code (nor the API backend), whose name for Lemma's edit tool is `mcp__lemma__edit`.
pub fn inline_prompt(
    instruction: &str,
    file: &str,
    a: i32,
    b: i32,
    empty: bool,
    generic: bool,
) -> String {
    let lines = if a == b {
        format!("line {a}")
    } else {
        format!("lines {a}–{b}")
    };
    let region = if empty {
        format!("the empty region at {lines} of {file}: insert the new text there")
    } else {
        format!("{lines} of {file}, the region attached below as it is now")
    };
    let tool = if generic {
        "the edit tool of Lemma's MCP server (\"lemma\")"
    } else {
        "mcp__lemma__edit"
    };
    format!(
        "{instruction}\n\n(Inline edit of {region}. Change only this region: make the change \
         with {tool} on {file}, taking old_string from the region, and do not edit anything \
         outside it or any other file. Reply with one short sentence.)"
    )
}

fn follow_turn(state: &Rc<WindowState>, session: &Rc<Session>, controller: &Rc<AgentController>) {
    for id in session.events.take() {
        controller.disconnect(id);
    }
    let (weak, ses) = (Rc::downgrade(state), Rc::downgrade(session));
    let events = controller.connect_event(move |event| {
        let (Some(state), Some(session)) = (weak.upgrade(), ses.upgrade()) else {
            return;
        };
        if !session.running.get() {
            return;
        }
        // An `Error` is not this turn's end: it may be about anything else (another prompt
        // that was refused, a model the agent did not accept). It shows now, and stays when
        // the turn ends. A failed start shows in the agent's state.
        match event {
            AgentEvent::ToolCall { title, kind, .. } => {
                let (name, _) = panel::tool_display(title, kind);
                set_status(&session, &format!("{name}…"), false);
            }
            AgentEvent::Permission { .. } => {
                set_status(
                    &session,
                    "Waiting for your answer in the agent panel",
                    false,
                );
            }
            AgentEvent::Error(message) => {
                let message = super::markdown::without_nul(message).into_owned();
                set_status(&session, &message, true);
                session.error.replace(Some(message));
            }
            AgentEvent::TurnEnded(reason) => {
                // A turn that did not end by itself (Stop in the pane, an agent that died, a
                // token limit) is not a finished edit: the popover says so and stays.
                let error = session.error.take().or_else(|| match reason {
                    StopReason::EndTurn => None,
                    StopReason::Cancelled => {
                        Some(format!("{} stopped before finishing the edit", who(&state)))
                    }
                    StopReason::MaxTokens => {
                        Some("Stopped: the answer reached the token limit".to_owned())
                    }
                    StopReason::MaxTurnRequests => {
                        Some("Stopped: the turn reached its request limit".to_owned())
                    }
                    StopReason::Refusal => Some(format!("{} declined the edit", who(&state))),
                });
                finish(&state, &session, error.as_deref());
            }
            AgentEvent::Exited(_) => {
                finish(&state, &session, Some(&format!("{} exited", who(&state))));
            }
            _ => {}
        }
    });
    let (weak, ses) = (Rc::downgrade(state), Rc::downgrade(session));
    let states = controller.connect_state_changed(move |agent| {
        let (Some(state), Some(session)) = (weak.upgrade(), ses.upgrade()) else {
            return;
        };
        if !session.running.get() {
            return;
        }
        match agent {
            AgentState::Failed(message) => finish(&state, &session, Some(message)),
            AgentState::Stopped => {
                let stopped = format!("{} was stopped", who(&state));
                finish(&state, &session, Some(&stopped));
            }
            _ => {}
        }
    });
    session.events.replace(vec![events, states]);
}

/// Ends the turn's part of the session: closes the popover, or (with `error`) shows the error
/// and lets the user try again.
fn finish(state: &Rc<WindowState>, session: &Rc<Session>, error: Option<&str>) {
    session.running.set(false);
    session.popover.set_autohide(true);
    session.spinner.set_visible(false);
    if let Some(controller) = state.agent_controller() {
        for id in session.events.take() {
            controller.disconnect(id);
        }
    }
    match error {
        Some(message) => {
            let clean = super::markdown::without_nul(message);
            set_status(session, &clean, true);
            session.entry.set_editable(true);
            session.chips_row.set_visible(true);
            if let Some(scope_row) = &session.scope_row {
                scope_row.set_sensitive(true);
            }
            set_action_running(session, false);
            if !session.popover.is_visible() {
                state.toast(&clean);
                close(state, session, Unparent::Now);
            }
        }
        None => close(state, session, Unparent::Now),
    }
}

/// Esc: cancels the turn (also a prompt that still waits for the agent to start), then
/// closes.
pub fn cancel(state: &Rc<WindowState>) {
    let Some(session) = current(state) else {
        return;
    };
    if session.running.get()
        && let Some(controller) = state.agent_controller()
        && panel::is_busy(controller)
        && panel::get(state).is_none_or(|p| p.command(&panel::PanelCommand::Cancel))
    {
        controller.cancel();
    }
    session.running.set(false);
    session.popover.set_autohide(true);
    // Esc arrives inside the popover's key handling: unparent it afterwards.
    close(state, &session, Unparent::Later);
}

/// When [`close`] unparents the popover.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unparent {
    /// Right away (the view may be about to go).
    Now,
    /// From an idle callback (inside the popover's own signal or event handling).
    Later,
    /// Right away, because the view leaves the window (its tab closes): no focus for the view,
    /// and a shown popover is not popped down (see [`close`]).
    TabGoes,
}

/// Removes the session: popover, tint, marks and handlers. Runs once per session.
fn close(state: &WindowState, session: &Rc<Session>, unparent: Unparent) {
    if session.closed.replace(true) {
        return;
    }
    if current(state).is_some_and(|s| Rc::ptr_eq(&s, session)) {
        set_session(state, None);
    }
    if let Some(controller) = state.agent_controller() {
        for id in session.events.take() {
            controller.disconnect(id);
        }
    }
    if let Some((adjustment, handler)) = session.scroll.take()
        && let Some(adjustment) = adjustment.upgrade()
    {
        adjustment.disconnect(handler);
    }
    let editor = session.editor.upgrade();
    if let Some(editor) = &editor {
        if let Some(handler) = session.unrealize.take() {
            editor.view().disconnect(handler);
        }
        let buffer = editor.buffer();
        if !session.start.is_deleted() && !session.end.is_deleted() {
            let (start, end) = (
                buffer.iter_at_mark(&session.start),
                buffer.iter_at_mark(&session.end),
            );
            if let Some(tag) = buffer.tag_table().lookup(REGION_TAG) {
                buffer.remove_tag(&tag, &start, &end);
            }
            buffer.delete_mark(&session.start);
            buffer.delete_mark(&session.end);
        }
        if let Some(marks) = &session.scope_marks {
            for mark in [
                &marks.para_start,
                &marks.para_end,
                &marks.env_start,
                &marks.env_end,
            ] {
                if !mark.is_deleted() {
                    buffer.delete_mark(mark);
                }
            }
        }
    }
    let popover = session.popover.clone();
    // Take the focus out of the popover before it goes: GtkText warns ("did not receive a
    // focus-out event") when it is unrealized while it still has the focus, as when the window
    // closes with the popover open.
    if let Some(root) = popover.root()
        && root.focus().is_some_and(|f| f.is_ancestor(&popover))
    {
        let view_took_it = unparent != Unparent::TabGoes
            && editor
                .as_ref()
                .is_some_and(|e| e.view().is_mapped() && e.view().grab_focus());
        if !view_took_it {
            root.set_focus(None::<&gtk::Widget>);
        }
    }
    // Popping a popover down while its view leaves the window makes GTK queue a draw on the
    // view later, when it is gone (a Gtk-CRITICAL when the window closes): unparenting it is
    // enough then.
    if unparent != Unparent::TabGoes && popover.is_visible() {
        popover.popdown();
    }
    match unparent {
        Unparent::Now => popover.unparent(),
        Unparent::TabGoes => {
            popover.unparent();
            // Earlier sessions' popovers whose deferred unparent has not run yet go too: a
            // GtkTextView disposed with a popover still parented loops forever.
            if let Some(editor) = &editor {
                let mut child = editor.view().first_child();
                while let Some(widget) = child {
                    child = widget.next_sibling();
                    if widget.is::<gtk::Popover>() && widget.has_css_class(POPOVER_CSS_CLASS) {
                        widget.unparent();
                    }
                }
            }
        }
        Unparent::Later => {
            glib::idle_add_local_once(move || {
                if popover.parent().is_some() {
                    popover.unparent();
                }
            });
        }
    }
    if let Some(editor) = editor
        && unparent != Unparent::TabGoes
        && editor.view().is_mapped()
    {
        editor.view().grab_focus();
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
    fn scope_env_detection_and_heading() {
        for env in ["proof", "theorem", "lemma", "align", "align*", "equation*"] {
            assert!(is_scope_env(env), "{env}");
        }
        for env in ["document", "itemize", "figure", "table", "abstract"] {
            assert!(!is_scope_env(env), "{env}");
        }
        assert_eq!(
            heading_text(5, 5, "main.tex", "Claude"),
            "Edit line 5 of main.tex with Claude"
        );
        assert_eq!(
            heading_text(5, 12, "main.tex", "Claude"),
            "Edit lines 5–12 of main.tex with Claude"
        );
    }

    #[test]
    fn prompt_text() {
        let text = inline_prompt("Make it shorter", "main.tex", 12, 14, false, false);
        assert!(text.starts_with("Make it shorter\n\n(Inline edit of lines 12–14 of main.tex"));
        assert!(text.contains("mcp__lemma__edit"));
        assert!(text.contains("do not edit anything outside it"));
        assert!(text.contains("region"));
        let text = inline_prompt("Add a remark", "a.tex", 3, 3, true, false);
        assert!(text.contains("the empty region at line 3 of a.tex: insert"));
        // The other ACP agents have no tool of that name.
        let text = inline_prompt("Make it shorter", "main.tex", 12, 14, false, true);
        assert!(!text.contains("mcp__lemma__"), "{text}");
        assert!(
            text.contains("with the edit tool of Lemma's MCP server (\"lemma\") on main.tex"),
            "{text}"
        );
    }
}
