//! Auto-save (`off` / `focus` / `idle`), deadline-debounced via `crate::ui::Debouncer`.

use crate::document::{DocRef, ObserverId};
use crate::editor::Editor;
use crate::ui::Debouncer;
use crate::window::WindowState;
use adw::prelude::*;
use lemma_config::Autosave;
use lemma_core::Origin;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::Duration;

pub const IDLE_DELAY: Duration = Duration::from_secs(2);

struct Saver {
    state: Weak<WindowState>,
    debouncer: Debouncer,
    delay: Cell<Duration>,
    deferred: Cell<bool>,
    observers: RefCell<Vec<(Weak<Editor>, DocRef, ObserverId)>>,
}

thread_local! {
    static SAVERS: RefCell<Vec<Rc<Saver>>> = const { RefCell::new(Vec::new()) };
}

fn saver(state: &WindowState) -> Option<Rc<Saver>> {
    SAVERS.with_borrow_mut(|list| {
        list.retain(|s| s.state.strong_count() > 0);
        list.iter()
            .find(|s| std::ptr::eq(s.state.as_ptr(), state))
            .cloned()
    })
}

pub fn install(state: &Rc<WindowState>) {
    let s = Rc::new(Saver {
        state: Rc::downgrade(state),
        debouncer: Debouncer::new(),
        delay: Cell::new(IDLE_DELAY),
        deferred: Cell::new(false),
        observers: RefCell::new(Vec::new()),
    });
    SAVERS.with_borrow_mut(|l| l.push(s.clone()));
    state
        .window
        .connect_is_active_notify(crate::weak_cb!(state, |st, w| {
            if !w.is_active() {
                focus_lost(&st);
            }
        }));
    if let Some(agent) = state.agent_controller() {
        agent.connect_state_changed(crate::weak_cb!(&s, |s, st| {
            let running = matches!(st, crate::agent::AgentState::Running { .. });
            if !running && s.deferred.replace(false) {
                s.turn_ended();
            }
        }));
    }
}

pub fn attach(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    let Some(s) = saver(state) else { return };
    let doc = editor.document().clone();
    let id = doc.connect_edit(crate::weak_cb!(&s, |s, _d, _e, origin| {
        if matches!(origin, Origin::User | Origin::History | Origin::Review)
            && s.state
                .upgrade()
                .is_some_and(|st| st.config.editor.autosave == Autosave::Idle)
        {
            s.schedule();
        }
    }));
    s.observers
        .borrow_mut()
        .push((Rc::downgrade(editor), doc, id));
}

pub fn detach(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    let Some(s) = saver(state) else { return };
    s.observers.borrow_mut().retain(|(e, doc, id)| {
        let same = e.as_ptr() == Rc::as_ptr(editor);
        if same {
            doc.disconnect(*id);
        }
        !same && e.strong_count() > 0
    });
}

pub fn focus_lost(state: &Rc<WindowState>) {
    if state.config.editor.autosave == Autosave::Focus {
        save_now(state);
    }
}

pub fn save_now(state: &Rc<WindowState>) -> usize {
    if state.config.editor.autosave == Autosave::Off || state.is_closing() {
        return 0;
    }
    if state.is_asking() || state.agent_controller().is_some_and(|a| a.is_running()) {
        if let Some(s) = saver(state) {
            s.deferred.set(true);
        }
        return 0;
    }
    let eds = state.editors();
    let dirty: Vec<DocRef> = eds
        .iter()
        .map(|e| e.document().clone())
        .filter(|d| d.is_dirty())
        .collect();
    if !dirty.is_empty() {
        state.save_documents(&dirty);
    }
    dirty.len()
}

pub fn resume(state: &Rc<WindowState>) {
    if let Some(s) = saver(state)
        && s.deferred.replace(false)
    {
        s.turn_ended();
    }
}

pub fn set_idle_delay(state: &WindowState, delay: Duration) {
    if let Some(s) = saver(state) {
        s.delay.set(delay);
    }
}

pub fn is_scheduled(state: &WindowState) -> bool {
    saver(state).is_some_and(|s| s.debouncer.is_pending())
}

pub fn is_deferred(state: &WindowState) -> bool {
    saver(state).is_some_and(|s| s.deferred.get())
}

impl Saver {
    fn schedule(&self) {
        let weak = self.state.clone();
        self.debouncer.trigger(self.delay.get(), move || {
            if let Some(st) = weak.upgrade()
                && st.config.editor.autosave == Autosave::Idle
            {
                save_now(&st);
            }
        });
    }

    fn turn_ended(&self) {
        let Some(st) = self.state.upgrade() else {
            return;
        };
        match st.config.editor.autosave {
            Autosave::Idle => self.schedule(),
            Autosave::Focus if !st.window.is_active() => {
                save_now(&st);
            }
            _ => {}
        }
    }
}
