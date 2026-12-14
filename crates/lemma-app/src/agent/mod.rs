//! Agent controller (one per window in `state.agent.controller`), delegating process work to [`bridge`].

pub mod attach;
pub mod bridge;
pub mod history;
pub mod inline;
pub mod install;
pub mod markdown;
pub mod panel;
pub mod quick;
pub mod tools;
pub mod watcher;

use crate::hooks::{HookId, Hooks};
use crate::ui::SignalGroup;
use crate::window::WindowState;
use adw::prelude::*;
use std::{
    cell::{Cell, RefCell},
    future::Future,
    ops::Range,
    path::PathBuf,
    rc::{Rc, Weak},
};

pub use lemma_agent::{AgentEvent, PromptBlock, StopReason};
pub type SignalId = HookId;

macro_rules! def_types { ($($item:item)*) => { $($item)* }; }
macro_rules! one_liners {
    ($($it:item)*) => { $($it)* };
}
macro_rules! bridge_fwd {
    ($($name:ident($($arg:ident: $ty:ty),*);)*) => {
        $(pub fn $name(&self $(, $arg: $ty)*) { bridge::$name(self $(, $arg)*); })*
    };
}
macro_rules! hook_methods {
    ($($conn:ident, $emit:ident, $field:ident: $ty:ty;)*) => {$(
        pub fn $conn(&self, f: impl Fn(&$ty) + 'static) -> SignalId { self.$field.add(Rc::new(f)) }
        pub fn $emit(&self, v: &$ty) { for f in self.$field.snapshot() { f(v); } }
    )*};
}

def_types! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum AgentState { Stopped, Starting, Idle, Running { turn: u32 }, Failed(String) }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum PromptOrigin { Panel, Inline { path: PathBuf, range: Range<usize> }, QuickAction(String), FixDiagnostic }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct SentPrompt { pub turn: u32, pub origin: PromptOrigin, pub blocks: Vec<PromptBlock> }
    pub struct AgentController {
        window: Weak<WindowState>, state: RefCell<AgentState>, turn: Cell<u32>,
        scenario: RefCell<Option<PathBuf>>, events: Hooks<dyn Fn(&AgentEvent)>,
        states: Hooks<dyn Fn(&AgentState)>, prompts: Hooks<dyn Fn(&SentPrompt)>,
        bridge: bridge::Bridge, signals: RefCell<SignalGroup>,
    }
}

impl AgentController {
    pub fn new(state: &Rc<WindowState>) -> Rc<Self> {
        let c = Rc::new(Self {
            window: Rc::downgrade(state),
            state: RefCell::new(AgentState::Stopped),
            turn: Cell::new(0),
            scenario: RefCell::default(),
            events: Hooks::default(),
            states: Hooks::default(),
            prompts: Hooks::default(),
            bridge: bridge::Bridge::default(),
            signals: RefCell::new(SignalGroup::new()),
        });
        let (weak, win) = (Rc::downgrade(&c), state.window.downgrade());
        let id = state.app.connect_window_removed(move |_, rem| {
            if win
                .upgrade()
                .is_some_and(|w| w.upcast_ref::<gtk::Window>() == rem)
                && let Some(c) = weak.upgrade()
            {
                c.stop();
            }
        });
        c.signals.borrow_mut().push(&state.app, id);
        c
    }

    one_liners! {
        pub fn window(&self) -> Option<Rc<WindowState>> { self.window.upgrade() }
        pub fn bridge(&self) -> &bridge::Bridge { &self.bridge }
        pub fn ensure_started(self: &Rc<Self>) -> impl Future<Output = Result<(), String>> + use<> { bridge::ensure_started(self) }
        pub fn prompt(self: &Rc<Self>, blocks: Vec<PromptBlock>, origin: PromptOrigin) { bridge::prompt(self, blocks, origin) }
        pub fn state(&self) -> AgentState { self.state.borrow().clone() }
        pub fn is_running(&self) -> bool { matches!(*self.state.borrow(), AgentState::Running { .. }) }
        pub fn turn_id(&self) -> u32 { self.turn.get() }
        pub fn scenario(&self) -> Option<PathBuf> { self.scenario.borrow().clone() }
        pub fn set_scenario(&self, scenario: Option<PathBuf>) { self.scenario.replace(scenario); }
        pub fn connect_state_changed(&self, f: impl Fn(&AgentState) + 'static) -> SignalId { self.states.add(Rc::new(f)) }
        pub fn disconnect(&self, id: SignalId) { let _ = self.events.remove(id) || self.states.remove(id) || self.prompts.remove(id); }
        pub fn set_state(&self, state: AgentState) { if *self.state.borrow() != state { self.state.replace(state.clone()); for f in self.states.snapshot() { f(&state); } } }
        pub fn begin_turn(&self) -> u32 { let t = self.turn.get() + 1; self.turn.set(t); t }
    }

    bridge_fwd! {
        cancel();
        permission(request: u64, option_id: Option<String>);
        set_mode(mode: &str);
        set_config(id: &str, value: &str);
        stop();
    }

    hook_methods! {
        connect_event, emit_event, events: AgentEvent;
        connect_prompt, emit_prompt, prompts: SentPrompt;
    }
}

impl Drop for AgentController {
    fn drop(&mut self) {
        self.signals.borrow_mut().clear();
        bridge::stop(self);
    }
}

impl std::fmt::Debug for AgentController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentController")
            .field("state", &self.state.borrow())
            .field("turn", &self.turn.get())
            .finish_non_exhaustive()
    }
}
