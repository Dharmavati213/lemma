#![allow(dead_code)]
//! Shared GTK4/GLib UI primitives, deadline debouncers, signal guards, and single-provider CSS.

use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Connects a GTK/GObject signal or closure holding a weak reference, running the body only
/// while the target `Rc` is alive.
#[macro_export]
macro_rules! weak_cb {
    ($rc:expr, |$v:ident $(, $arg:pat_param)*| $body:expr) => {{
        let weak = ::std::rc::Rc::downgrade($rc);
        move |$($arg),*| {
            if let Some($v) = weak.upgrade() {
                $body
            }
        }
    }};
}

// ── Single-provider CSS registry (replaces 20+ separate CssProviders) ───────────────────────

#[derive(Default)]
struct CssRegistry {
    ids: Vec<&'static str>,
    buf: String,
    provider: Option<gtk::CssProvider>,
    batch_depth: u32,
    dirty: bool,
}

thread_local! {
    static CSS: RefCell<CssRegistry> = RefCell::new(CssRegistry::default());
}

/// Batches `install_css_once` calls within `f` into a single CSS parse and style cascade update.
pub(crate) fn batch_css<R>(f: impl FnOnce() -> R) -> R {
    CSS.with_borrow_mut(|c| c.batch_depth += 1);
    let out = f();
    CSS.with_borrow_mut(|c| {
        c.batch_depth = c.batch_depth.saturating_sub(1);
        if c.batch_depth == 0 && c.dirty {
            flush_css_locked(c);
        }
    });
    out
}

fn add_provider(display: &gdk::Display, css: &str) -> gtk::CssProvider {
    let p = gtk::CssProvider::new();
    p.load_from_string(css);
    gtk::style_context_add_provider_for_display(
        display,
        &p,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    p
}

fn flush_css_locked(c: &mut CssRegistry) {
    let Some(display) = gdk::Display::default() else {
        return;
    };
    if let Some(p) = &c.provider {
        p.load_from_string(&c.buf);
    } else {
        c.provider = Some(add_provider(&display, &c.buf));
    }
    c.dirty = false;
}

/// Installs static `css` once per `id`; calls inside `batch_css` coalesce into one `CssProvider`.
pub(crate) fn install_css_once(id: &'static str, css: &'static str) {
    CSS.with_borrow_mut(|c| {
        if c.ids.contains(&id) {
            return;
        }
        let Some(display) = gdk::Display::default() else {
            return;
        };
        c.ids.push(id);
        if c.batch_depth == 0 && c.provider.is_some() {
            add_provider(&display, css);
            return;
        }
        if !c.buf.is_empty() {
            c.buf.push('\n');
        }
        c.buf.push_str(css);
        c.dirty = true;
        if c.batch_depth == 0 {
            flush_css_locked(c);
        }
    });
}

// ── Deadline-based debouncer (zero GLib timer churn per keystroke) ──────────────────────────

/// Deadline-based debouncer: repeated `trigger()` calls update a `Cell<Instant>` with zero GLib
/// source destroy/recreate overhead until the timer actually fires.
#[derive(Clone, Default)]
pub(crate) struct Debouncer {
    deadline: Rc<Cell<Option<Instant>>>,
    armed: Rc<Cell<bool>>,
    source: Rc<RefCell<Option<glib::SourceId>>>,
}

impl Debouncer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.deadline.set(None);
        self.armed.set(false);
        if let Some(id) = self.source.borrow_mut().take() {
            id.remove();
        }
    }

    pub fn is_pending(&self) -> bool {
        self.deadline.get().is_some()
    }

    /// Schedules `f` to run `delay` after the latest trigger. Subsequent triggers while armed only
    /// push the deadline forward without recreating the GLib timeout source.
    pub fn trigger(&self, delay: Duration, f: impl Fn() + 'static) {
        self.deadline.set(Some(Instant::now() + delay));
        if self.armed.replace(true) {
            return;
        }
        let d = self.clone();
        let cb: Rc<dyn Fn()> = Rc::new(f);
        Self::arm(d, delay, cb);
    }

    fn arm(d: Self, wait: Duration, cb: Rc<dyn Fn()>) {
        let d2 = d.clone();
        let id = glib::timeout_add_local_once(wait, move || {
            d2.source.borrow_mut().take();
            let Some(due) = d2.deadline.get() else {
                d2.armed.set(false);
                return;
            };
            let now = Instant::now();
            if now < due {
                Self::arm(d2, due - now, cb);
            } else {
                d2.deadline.set(None);
                d2.armed.set(false);
                cb();
            }
        });
        *d.source.borrow_mut() = Some(id);
    }
}

/// Coalesces repeated `schedule()` calls into a single GLib idle callback.
#[derive(Clone, Default)]
pub(crate) struct IdleCoalescer {
    source: Rc<RefCell<Option<glib::SourceId>>>,
}

impl IdleCoalescer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn schedule(&self, priority: glib::Priority, f: impl FnOnce() + 'static) {
        if self.source.borrow().is_some() {
            return;
        }
        let s = self.source.clone();
        let mut f = Some(f);
        let id = glib::idle_add_local_full(priority, move || {
            s.borrow_mut().take();
            if let Some(cb) = f.take() {
                cb();
            }
            glib::ControlFlow::Break
        });
        *self.source.borrow_mut() = Some(id);
    }

    pub fn cancel(&self) {
        if let Some(id) = self.source.borrow_mut().take() {
            id.remove();
        }
    }
}

// ── Signal disconnect guard ─────────────────────────────────────────────────────────────────

/// Collects GObject signal connections and disconnects them all on `clear()` or `Drop`.
#[derive(Default)]
pub(crate) struct SignalGroup(Vec<(glib::WeakRef<glib::Object>, glib::SignalHandlerId)>);

impl SignalGroup {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, obj: &impl IsA<glib::Object>, id: glib::SignalHandlerId) {
        self.0
            .push((obj.upcast_ref::<glib::Object>().downgrade(), id));
    }

    pub fn clear(&mut self) {
        for (weak, id) in self.0.drain(..) {
            if let Some(obj) = weak.upgrade() {
                obj.disconnect(id);
            }
        }
    }
}

impl Drop for SignalGroup {
    fn drop(&mut self) {
        self.clear();
    }
}

// ── Compact GTK widget & markup helpers ─────────────────────────────────────────────────────

pub(crate) fn icon_button(icon: &str, tooltip: &str, classes: &[&str]) -> gtk::Button {
    let btn = gtk::Button::from_icon_name(icon);
    btn.set_tooltip_text(Some(tooltip));
    btn.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    for c in classes {
        btn.add_css_class(c);
    }
    btn
}

/// Adds a stateless window action (`win.<name>`).
pub(crate) fn add_action(
    map: &impl IsA<gio::ActionMap>,
    name: &str,
    f: impl Fn() + 'static,
) -> gio::SimpleAction {
    let act = gio::SimpleAction::new(name, None);
    act.connect_activate(move |_, _| f());
    map.add_action(&act);
    act
}

/// Highlights matched byte indices of `text` with `<b>…</b>` Pango markup (properly escaped).
pub(crate) fn highlight_markup(text: &str, indices: &[usize]) -> String {
    if indices.is_empty() {
        return glib::markup_escape_text(text).into();
    }
    let mut out = String::with_capacity(text.len() + indices.len() * 8);
    let mut idx_pos = 0;
    let mut in_bold = false;
    for (i, ch) in text.char_indices() {
        while idx_pos < indices.len() && indices[idx_pos] < i {
            idx_pos += 1;
        }
        let matched = idx_pos < indices.len() && indices[idx_pos] == i;
        if matched != in_bold {
            out.push_str(if matched { "<b>" } else { "</b>" });
            in_bold = matched;
        }
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
    if in_bold {
        out.push_str("</b>");
    }
    out
}
