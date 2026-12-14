//! Command palette (`win.command-palette`, Ctrl+Shift+P) and shared fuzzy [`Picker`] dialog.

use crate::app::{self, ShortcutGroup};
pub(crate) use crate::ui::highlight_markup;
use crate::ui::install_css_once;
use crate::weak_cb;
use crate::window::WindowState;
use adw::prelude::*;
use frizbee::{Config, Matcher, Pattern, Scoring};
use gtk::gdk;
use lemma_config::PromptContext;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::time::Duration;

/// How many recently run commands are remembered.
pub const MAX_RECENT: usize = 20;
const RECENT_BONUS: i32 = 10;
const RECENT_STEP: i32 = 2;
const NAME_PENALTY: i32 = 6;
const KEYWORD_PENALTY: i32 = 12;
const DEFAULT_REASON: &str = "Not available right now";
const SELECTION_REASON: &str = "Select some text first";
const KIND: &str = "palette";

macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let w = $w; $(w.$m($($a),*);)* w }};
}
macro_rules! structs {
    ($($(#[$m:meta])* $vis:vis struct $n:ident { $($fv:vis $f:ident: $t:ty),* $(,)? })*) => {
        $($(#[$m])* $vis struct $n { $($fv $f: $t),* })*
    };
}
macro_rules! one_liners {
    ($($(#[$m:meta])* $vis:vis fn $name:ident($($arg:tt)*) $(-> $ret:ty)? { $($body:tt)* })*) => {
        $($(#[$m])* $vis fn $name($($arg)*) $(-> $ret)? { $($body)* })*
    };
}
macro_rules! body {
    ($($t:tt)*) => {{ $($t)* }};
}
macro_rules! some_or {
    ($e:expr) => {
        match $e {
            Some(v) => v,
            None => return,
        }
    };
    ($e:expr, $r:expr) => {
        match $e {
            Some(v) => v,
            None => return $r,
        }
    };
}

pub(crate) type FilterFn = dyn Fn(&str) -> Vec<PickerRow>;
pub(crate) type ChooseFn = dyn Fn(&Rc<WindowState>, &PickerRow);
type ShowFn = fn(&Rc<WindowState>);

structs! {
    /// One command of the palette.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Command { pub name: String, pub label: String, pub group: ShortcutGroup, pub quick: bool, pub accels: Vec<String>, pub vim: Vec<String>, pub enabled: bool, pub reason: Option<String>, pub state: Option<bool>, pub keywords: &'static [&'static str] }
    /// A matched item, best first.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Ranked { pub index: usize, pub score: i32, pub positions: Vec<usize> }
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct PickerRow { pub key: String, pub title: String, pub title_positions: Vec<usize>, pub subtitle: String, pub subtitle_positions: Vec<usize>, pub accel: String, pub badge: Option<String>, pub checked: bool, pub enabled: bool }
    pub(crate) struct PickerSpec { pub kind: &'static str, pub placeholder: &'static str, pub empty_title: &'static str, pub accessible_label: &'static str, pub filter: Box<FilterFn>, pub choose: Box<ChooseFn> }
    pub(crate) struct Picker { pub kind: &'static str, pub dialog: adw::Dialog, pub entry: gtk::SearchEntry, store: gio::ListStore, selection: gtk::SingleSelection, list: gtk::ListView, stack: gtk::Stack, rows: RefCell<Vec<PickerRow>>, query: RefCell<String>, filter: Box<FilterFn>, choose: Box<ChooseFn>, chosen: RefCell<Option<PickerRow>>, closed: Cell<bool>, previous_focus: glib::WeakRef<gtk::Widget>, state: Weak<WindowState> }
}

thread_local! {
    static RECENT: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
    static RECENT_GEN: Cell<u64> = const { Cell::new(0) };
    static OPEN: RefCell<Vec<(glib::WeakRef<adw::ApplicationWindow>, Rc<Picker>)>> = const { RefCell::new(Vec::new()) };
}

const CSS: &str = "dialog.lemma-picker searchentry{min-height:38px;}\
dialog.lemma-picker .lemma-picker-list{background:none;padding:6px 0;}\
dialog.lemma-picker .lemma-picker-list>row{margin:1px 6px;padding:6px 10px;border-radius:8px;}\
dialog.lemma-picker .lemma-picker-title{font-weight:normal;}\
dialog.lemma-picker .lemma-picker-badge{font-size:0.85em;}\
dialog.lemma-picker .lemma-picker-footer{padding:7px 14px 9px 14px;}\
dialog.lemma-picker shortcut-label{font-size:0.9em;}";

one_liners! {
    fn lookup_action(state: &WindowState, name: &str) -> Option<gio::Action> {
        match name.split_once('.')? { ("win", s) => state.window.lookup_action(s), ("app", s) => state.app.lookup_action(s), _ => None }
    }
    fn label_from_name(short: &str) -> String {
        short.split(['-', '_']).filter(|w| !w.is_empty()).map(|w| match w {
            "pdf" | "Pdf" => "PDF".to_owned(),
            _ => { let mut ch = w.chars(); ch.next().map(|c| c.to_uppercase().chain(ch).collect()).unwrap_or_default() }
        }).collect::<Vec<_>>().join(" ")
    }
    pub(crate) fn matcher(query: &str) -> Option<Matcher> {
        let pats: Vec<Pattern> = Pattern::parse_query(query.trim()).into_iter().map(|p| { let t = u16::from(p.needle.chars().count() >= 5); p.max_typos(Some(t)) }).collect();
        let cfg = Config { scoring: Scoring { matching_case_bonus: 0, ..Scoring::default() }, ..Config::default() };
        (!pats.is_empty()).then(|| Matcher::from_patterns(&pats, &cfg))
    }
    pub(crate) fn char_positions(text: &str, matched: &[u32]) -> Vec<usize> {
        let mut out: Vec<usize> = matched.iter().map(|&i| i as usize).filter(|&i| text.is_char_boundary(i) && i < text.len()).collect();
        out.sort_unstable(); out.dedup(); out
    }
    pub(crate) fn merge_secondary(best: &mut [Option<Ranked>], matcher: &mut Matcher, haystacks: &[String], penalty: i32, allow: impl Fn(usize) -> bool) {
        for m in matcher.match_list(haystacks) {
            let index = m.index as usize;
            if !allow(index) { continue; }
            let score = i32::from(m.score) - penalty;
            match &mut best[index] { Some(b) => b.score = b.score.max(score), None => best[index] = Some(Ranked { index, score, positions: Vec::new() }) }
        }
    }
    fn searchable_name(name: &str) -> String { name.split_once('.').map_or(name, |(_, s)| s).replace(['-', '_'], " ") }
    fn bump_recent_gen() { RECENT_GEN.with(|g| g.set(g.get().wrapping_add(1))); }
    fn recent_file(state: &WindowState) -> Option<PathBuf> { if state.scripted { None } else { state.paths.as_ref().map(|p| p.state_dir.join("palette.json")) } }
    fn parse_recent(text: &str) -> Vec<String> { serde_json::from_str::<Vec<String>>(text).unwrap_or_default().into_iter().filter(|n| app::is_valid_action_name(n)).take(MAX_RECENT).collect() }
    pub fn recent_for(state: &WindowState) -> Vec<String> {
        if let Some(list) = RECENT.with_borrow(Clone::clone) { return list; }
        let list = recent_file(state).and_then(|f| std::fs::read_to_string(f).ok()).map(|t| parse_recent(&t)).unwrap_or_default();
        bump_recent_gen(); RECENT.with_borrow_mut(|r| *r = Some(list.clone())); list
    }
    pub fn recent() -> Vec<String> { RECENT.with_borrow(|r| r.clone().unwrap_or_default()) }
    pub fn forget_recent() { bump_recent_gen(); RECENT.with_borrow_mut(|r| *r = None); }
    pub fn set_recent(list: Vec<String>) { bump_recent_gen(); RECENT.with_borrow_mut(|r| *r = Some(list)); }
    pub fn vim_accelerator(keys: &str) -> Option<String> {
        let names = crate::editor::keys::parse_keys(keys).ok()?;
        let parts: Option<Vec<String>> = names.iter().map(|n| vim_key_accel(n)).collect();
        Some(parts?.join("+"))
    }
    fn char_key(c: char) -> Option<gdk::Key> { gdk::unicode_to_keyval(u32::from(c)).to_value().get::<gdk::Key>().ok() }
    pub fn is_open(state: &WindowState) -> bool { Picker::current(state).is_some_and(|p| p.kind == KIND) }
    pub fn set_query(state: &WindowState, query: &str) { if let Some(p) = Picker::current(state) { p.entry.set_text(query); p.entry.set_position(-1); p.refresh(); } }
    pub fn visible(state: &WindowState) -> Vec<String> { Picker::current(state).map(|p| p.rows.borrow().iter().map(|r| r.key.clone()).collect()).unwrap_or_default() }
    pub fn visible_rows(state: &WindowState) -> Vec<PickerRow> { Picker::current(state).map(|p| p.rows.borrow().clone()).unwrap_or_default() }
    pub fn selected(state: &WindowState) -> Option<String> { let p = Picker::current(state)?; p.rows.borrow().get(p.selection.selected() as usize).map(|r| r.key.clone()) }
    pub fn move_selection(state: &WindowState, delta: i32) { if let Some(p) = Picker::current(state) { p.move_selection(delta); } }
    pub fn activate_selected(state: &WindowState) -> bool { Picker::current(state).is_some_and(|p| p.choose(p.selection.selected() as usize)) }
    pub fn close(state: &WindowState) { if let Some(p) = Picker::current(state) { p.dialog.close(); } }
    pub fn dialog(state: &WindowState) -> Option<adw::Dialog> { Picker::current(state).map(|p| p.dialog.clone()) }
    fn footer_hint(kind: &str) -> &'static str {
        match kind { "quick-open" => "↑↓ Navigate · ↵ Select · @symbol · #label · :line · Esc Close", "recent-projects" => "↑↓ Navigate · ↵ Open · Esc Close", _ => "↑↓ Navigate · ↵ Select · Esc Close" }
    }
    pub(crate) fn accel_matches(state: &WindowState, action: &str, key: gdk::Key, mods: gdk::ModifierType) -> bool {
        let (rel, pressed) = (gtk::accelerator_get_default_mod_mask(), (key.to_lower(), mods & gtk::accelerator_get_default_mod_mask()));
        state.app.accels_for_action(action).iter().any(|a| gtk::accelerator_parse(a.as_str()).is_some_and(|(k, m)| {
            let wanted = (k.to_lower(), m & rel);
            wanted == pressed || (wanted.0 == pressed.0 && (wanted.1 | gdk::ModifierType::SHIFT_MASK) == (pressed.1 | gdk::ModifierType::SHIFT_MASK) && key.to_unicode().is_some_and(|c| !c.is_alphabetic()))
        }))
    }
}

/// Every parameterless `win.*` and `app.*` action of `state`'s window, in registry order.
pub fn commands(state: &WindowState) -> Vec<Command> {
    body! {
        let (bindings, vim_on) = (state.config.vim.normal_bindings(), state.vim_enabled());
        let (mut out, mut seen) = (Vec::new(), HashSet::new());
        let mut push = |name: String, label: String, group, quick, keywords, reason: &str| {
            let act = some_or!(lookup_action(state, &name));
            if act.parameter_type().is_some() || !seen.insert(name.clone()) { return; }
            let enabled = act.is_enabled();
            let accels = state.app.accels_for_action(&name).iter().map(ToString::to_string).collect();
            let vim = if vim_on { bindings.iter().filter(|(_, a)| **a == name).map(|(k, _)| k.clone()).collect() } else { Vec::new() };
            let st = act.state().filter(|v| v.type_() == glib::VariantTy::BOOLEAN).and_then(|v| v.get::<bool>());
            out.push(Command { name, label, group, quick, accels, vim, enabled, reason: (!enabled).then(|| reason.to_owned()), state: st, keywords });
        };
        for d in app::action_descriptions() {
            let r = d.unavailable.as_deref().unwrap_or(DEFAULT_REASON);
            push(d.name, d.label, d.group, false, d.keywords, r);
        }
        let templates = state.prompts();
        for (short, tpl) in crate::agent::quick::actions(state).into_iter().zip(templates.iter().filter(|t| t.context != PromptContext::Diagnostic)) {
            push(format!("win.{short}"), tpl.name.clone(), ShortcutGroup::Agent, true, &[], if tpl.needs_selection { SELECTION_REASON } else { DEFAULT_REASON });
        }
        for (prefix, group) in [("win", state.window.clone().upcast::<gio::ActionGroup>()), ("app", state.app.clone().upcast())] {
            let mut names: Vec<String> = group.list_actions().iter().map(ToString::to_string).collect();
            names.sort();
            for short in names { push(format!("{prefix}.{short}"), label_from_name(&short), ShortcutGroup::General, false, &[], DEFAULT_REASON); }
        }
        out
    }
}

/// Ranks `commands` for `query` using `recent` (most recent first) for tie-breaking / empty query.
pub fn rank(commands: &[Command], query: &str, recent: &[String]) -> Vec<Ranked> {
    body! {
        let recency = |c: &Command| recent.iter().position(|r| *r == c.name);
        let Some(mut m) = matcher(query) else {
            let mut ord: Vec<_> = commands.iter().enumerate().map(|(i, c)| (recency(c).unwrap_or(usize::MAX), i)).collect();
            ord.sort();
            return ord.into_iter().map(|(_, index)| Ranked { index, score: 0, positions: Vec::new() }).collect();
        };
        let labels: Vec<&str> = commands.iter().map(|c| c.label.as_str()).collect();
        let names: Vec<String> = commands.iter().map(|c| searchable_name(&c.name)).collect();
        let kws: Vec<String> = commands.iter().map(|c| if c.keywords.is_empty() { String::new() } else { format!("{} {}", c.label, c.keywords.join(" ")) }).collect();
        let mut best: Vec<Option<Ranked>> = vec![None; commands.len()];
        for hit in m.match_list_indices(&labels) {
            let i = hit.index as usize;
            best[i] = Some(Ranked { index: i, score: i32::from(hit.score), positions: char_positions(labels[i], &hit.indices) });
        }
        merge_secondary(&mut best, &mut m, &names, NAME_PENALTY, |_| true);
        merge_secondary(&mut best, &mut m, &kws, KEYWORD_PENALTY, |i| !commands[i].keywords.is_empty());
        let mut out: Vec<Ranked> = best.into_iter().flatten().map(|mut r| {
            if let Some(age) = recency(&commands[r.index]) { r.score += (RECENT_BONUS - RECENT_STEP * age as i32).max(0); }
            r
        }).collect();
        out.sort_by(|a, b| b.score.cmp(&a.score).then(commands[a.index].label.len().cmp(&commands[b.index].label.len())).then(a.index.cmp(&b.index)));
        out
    }
}

/// Preloads `palette.json` off the main thread after first paint so the first open never blocks.
pub fn preload_recent(state: &WindowState) {
    body! {
        if RECENT.with_borrow(Option::is_some) { return; }
        let file = some_or!(recent_file(state));
        let (generation, launched) = (RECENT_GEN.with(Cell::get), Rc::new(Cell::new(false)));
        let start: Rc<dyn Fn()> = Rc::new(move || {
            if launched.replace(true) || RECENT_GEN.with(Cell::get) != generation || RECENT.with_borrow(Option::is_some) { return; }
            let file = file.clone();
            glib::spawn_future_local(async move {
                let Ok(text) = gio::spawn_blocking(move || std::fs::read_to_string(&file).ok()).await else { return };
                if RECENT_GEN.with(Cell::get) != generation { return; }
                let list = text.as_deref().map(parse_recent).unwrap_or_default();
                RECENT.with_borrow_mut(|r| if r.is_none() { *r = Some(list); });
            });
        });
        let schedule = |f: Rc<dyn Fn()>| { glib::idle_add_local_full(glib::Priority::LOW, move || { f(); glib::ControlFlow::Break }); };
        if state.window.is_mapped() { return schedule(start); }
        let slot: Rc<Cell<Option<glib::SignalHandlerId>>> = Rc::default();
        let h = slot.clone();
        slot.set(Some(state.window.connect_map(move |win| {
            if let Some(id) = h.take() { win.disconnect(id); }
            let start = start.clone();
            if let Some(clock) = win.frame_clock() {
                let ps: Rc<Cell<Option<glib::SignalHandlerId>>> = Rc::default();
                let (ph, clk) = (ps.clone(), clock.clone());
                ps.set(Some(clock.connect_after_paint(move |_| { if let Some(id) = ph.take() { clk.disconnect(id); } schedule(start.clone()); })));
            } else { schedule(start); }
        })));
    }
}

fn remember(state: &WindowState, name: &str) {
    body! {
        let mut list = recent_for(state);
        list.retain(|n| n != name);
        list.insert(0, name.to_owned());
        list.truncate(MAX_RECENT);
        bump_recent_gen();
        RECENT.with_borrow_mut(|r| *r = Some(list.clone()));
        if let Some(file) = recent_file(state) {
            glib::spawn_future_local(async move {
                let res = gio::spawn_blocking(move || crate::fsutil::write_atomic_private(&file, serde_json::to_string(&list).unwrap_or_else(|_| "[]".into()).as_bytes())).await;
                if let Ok(Err(e)) = res { tracing::warn!("could not save the recent commands: {e}"); }
            });
        }
    }
}

fn vim_key_accel(name: &str) -> Option<String> {
    body! {
        let (mut mods, mut key) = match name.strip_prefix('<').and_then(|n| n.strip_suffix('>')) {
            Some(inner) if inner.chars().count() > 1 => {
                let (mut mods, mut rest) = (gdk::ModifierType::empty(), inner);
                while rest.len() > 2 && rest.as_bytes()[1] == b'-' {
                    mods |= match rest.as_bytes()[0] { b'C' => gdk::ModifierType::CONTROL_MASK, b'M' => gdk::ModifierType::ALT_MASK, b'S' => gdk::ModifierType::SHIFT_MASK, _ => break };
                    rest = &rest[2..];
                }
                let key = match rest {
                    "Space" => gdk::Key::space, "Tab" => gdk::Key::Tab, "CR" => gdk::Key::Return, "Esc" => gdk::Key::Escape,
                    "BS" => gdk::Key::BackSpace, "Del" => gdk::Key::Delete, "PageUp" => gdk::Key::Page_Up, "PageDown" => gdk::Key::Page_Down,
                    "lt" => gdk::Key::less, "Bslash" => gdk::Key::backslash, "Bar" => gdk::Key::bar,
                    other => { let mut ch = other.chars(); match (ch.next(), ch.next()) { (Some(c), None) => char_key(c)?, _ => gdk::Key::from_name(other)? } }
                };
                (mods, key)
            }
            _ => (gdk::ModifierType::empty(), char_key(name.chars().next()?)?),
        };
        if key.to_unicode().is_some_and(|c| c.is_uppercase() && c.is_alphabetic()) { key = key.to_lower(); mods |= gdk::ModifierType::SHIFT_MASK; }
        (key != gdk::Key::VoidSymbol && key.name().is_some()).then(|| gtk::accelerator_name(key, mods).to_string())
    }
}

fn command_rows(commands: &[Command], query: &str, recent: &[String]) -> Vec<PickerRow> {
    body! {
        rank(commands, query, recent).into_iter().map(|r| {
            let c = &commands[r.index];
            let base = if c.quick { "Agent quick action" } else { c.group.title() };
            let subtitle = if let Some(reason) = &c.reason { format!("{base} · {reason}") }
                else if !c.vim.is_empty() { format!("{base} · Vim {}", c.vim.join(", ")) }
                else { base.to_owned() };
            PickerRow { key: c.name.clone(), title: c.label.clone(), title_positions: r.positions, subtitle, subtitle_positions: Vec::new(), accel: c.accels.join(" "), badge: recent.contains(&c.name).then(|| "Recent".to_owned()), checked: c.state == Some(true), enabled: c.enabled }
        }).collect()
    }
}

/// `win.command-palette` (Ctrl+Shift+P).
pub fn show(state: &Rc<WindowState>) {
    body! {
        let (cmds, rec) = (Rc::new(commands(state)), Rc::new(recent_for(state)));
        Picker::open(state, PickerSpec {
            kind: KIND, placeholder: "Type a command", empty_title: "No Matching Commands", accessible_label: "Commands",
            filter: Box::new(move |q| command_rows(&cmds, q, &rec)),
            choose: Box::new(|state, row| {
                remember(state, &row.key);
                if WidgetExt::activate_action(&state.window, &row.key, None).is_err() { state.toast(&format!("“{}” cannot run here", row.title)); }
            }),
        });
    }
}

pub async fn run_demo(state: Rc<WindowState>) -> Result<(), String> {
    remember(&state, "win.toggle-pdf");
    show(&state);
    let dlg = dialog(&state).ok_or("the palette did not open")?;
    crate::testmode::wait_until(Duration::from_secs(5), "the palette to be shown", || {
        dlg.is_mapped() && dlg.height() > 0
    })
    .await?;
    crate::testmode::wait_for_frames(&state.window, 1).await;
    set_query(&state, "pdf");
    if visible(&state).is_empty() {
        return Err("no command matches \"pdf\"".into());
    }
    crate::testmode::wait_for_frames(&state.window, 1).await;
    Ok(())
}

impl Picker {
    one_liners! {
        pub fn current(state: &WindowState) -> Option<Rc<Picker>> {
            OPEN.with_borrow_mut(|o| { o.retain(|(w, p)| w.upgrade().is_some() && !p.closed.get()); o.iter().find(|(w, _)| w.upgrade().as_ref() == Some(&state.window)).map(|(_, p)| p.clone()) })
        }
        fn forget(&self) { self.closed.set(true); self.chosen.replace(None); let d = self.dialog.clone(); OPEN.with_borrow_mut(|o| o.retain(|(_, p)| p.dialog != d)); }
        pub fn move_selection(&self, delta: i32) {
            let n = self.store.n_items() as i32;
            if n == 0 { return; }
            let cur = self.selection.selected() as i32;
            let idx = ((if cur >= n { 0 } else { cur }) + delta).clamp(0, n - 1) as u32;
            self.selection.set_selected(idx);
            self.list.scroll_to(idx, gtk::ListScrollFlags::NONE, None::<gtk::ScrollInfo>);
        }
        pub fn choose(&self, index: usize) -> bool {
            let Some(row) = self.rows.borrow().get(index).cloned().filter(|r| r.enabled) else { self.entry.error_bell(); return false; };
            self.chosen.replace(Some(row)); self.dialog.close(); true
        }
    }

    pub fn open(state: &Rc<WindowState>, spec: PickerSpec) -> Rc<Picker> {
        body! {
            let previous_focus = glib::WeakRef::new();
            previous_focus.set(gtk::prelude::GtkWindowExt::focus(&state.window).as_ref());
            if let Some(open) = Self::current(state) {
                if open.kind == spec.kind { open.entry.grab_focus(); open.entry.select_region(0, -1); return open; }
                previous_focus.set(open.previous_focus.upgrade().as_ref());
                open.forget(); open.dialog.force_close();
            }
            install_css_once("lemma-picker", CSS);
            let entry = set! { gtk::SearchEntry::new(); set_placeholder_text(Some(spec.placeholder)), set_search_delay(0), set_hexpand(true), update_property(&[gtk::accessible::Property::Label(spec.placeholder)]) };
            let store = gio::ListStore::new::<glib::BoxedAnyObject>();
            let selection = set! { gtk::SingleSelection::new(Some(store.clone())); set_autoselect(true), set_can_unselect(false) };
            let factory = gtk::SignalListItemFactory::new();
            factory.connect_setup(|_, it| if let Some(it) = it.downcast_ref::<gtk::ListItem>() { let _ = set! { it; set_child(Some(&row_widget())), set_focusable(false) }; });
            let kind = spec.kind;
            factory.connect_bind(move |_, it| {
                if let Some(it) = it.downcast_ref::<gtk::ListItem>() && let Some(obj) = it.item().and_downcast::<glib::BoxedAnyObject>() && let Some(child) = it.child() {
                    let row = obj.borrow::<PickerRow>(); bind_row(&child, &row, kind); it.set_activatable(row.enabled);
                }
            });
            let list = set! { gtk::ListView::new(Some(selection.clone()), Some(factory)); set_single_click_activate(true), set_can_focus(false), set_css_classes(&["navigation-sidebar", "lemma-picker-list"]), update_property(&[gtk::accessible::Property::Label(spec.accessible_label)]) };
            let sc = set! { gtk::ScrolledWindow::new(); set_hscrollbar_policy(gtk::PolicyType::Never), set_vexpand(true), set_child(Some(&list)) };
            let empty = set! { adw::StatusPage::new(); set_icon_name(Some("edit-find-symbolic")), set_title(spec.empty_title), add_css_class("compact"), set_vexpand(true) };
            let stack = set! { gtk::Stack::new(); add_named(&sc, Some("list")), add_named(&empty, Some("empty")) };
            let top = set! { gtk::Box::new(gtk::Orientation::Horizontal, 0); set_margin_top(12), set_margin_bottom(12), set_margin_start(12), set_margin_end(12), append(&entry) };
            let hint = set! { gtk::Label::new(Some(footer_hint(spec.kind))); set_xalign(0.0), set_hexpand(true), set_ellipsize(gtk::pango::EllipsizeMode::End), set_css_classes(&["caption", "dim-label"]) };
            let footer = set! { gtk::Box::new(gtk::Orientation::Horizontal, 0); add_css_class("lemma-picker-footer"), append(&hint) };
            let content = set! { gtk::Box::new(gtk::Orientation::Vertical, 0); append(&top), append(&gtk::Separator::new(gtk::Orientation::Horizontal)), append(&stack), append(&gtk::Separator::new(gtk::Orientation::Horizontal)), append(&footer) };
            let dialog = set! { adw::Dialog::new(); set_content_width(580), set_content_height(440), set_title(spec.accessible_label), set_child(Some(&content)), add_css_class("lemma-picker"), set_focus(Some(&entry)) };
            let picker = Rc::new(Picker { kind: spec.kind, dialog: dialog.clone(), entry: entry.clone(), store, selection, list: list.clone(), stack, rows: RefCell::new(Vec::new()), query: RefCell::new(String::new()), filter: spec.filter, choose: spec.choose, chosen: RefCell::new(None), closed: Cell::new(false), previous_focus, state: Rc::downgrade(state) });
            OPEN.with_borrow_mut(|o| o.push((state.window.downgrade(), picker.clone())));
            entry.connect_search_changed(weak_cb!(&picker, |p, _e| p.refresh()));
            entry.connect_activate(weak_cb!(&picker, |p, _e| { p.choose(p.selection.selected() as usize); }));
            entry.connect_stop_search(weak_cb!(&picker, |p, _e| { p.dialog.close(); }));
            let keys = set! { gtk::EventControllerKey::new(); set_propagation_phase(gtk::PropagationPhase::Capture) };
            let weak = Rc::downgrade(&picker);
            keys.connect_key_pressed(move |_, key, _, mods| {
                let p = some_or!(weak.upgrade(), glib::Propagation::Proceed);
                if let Some(state) = p.state.upgrade() {
                    let pickers: [(&str, ShowFn); 3] = [("win.command-palette", show), ("win.quick-open", crate::quick_open::show), ("win.goto-symbol", crate::quick_open::show_goto_symbol)];
                    for (action, open) in pickers {
                        if accel_matches(&state, action, key, mods) { glib::idle_add_local_once(move || open(&state)); return glib::Propagation::Stop; }
                    }
                }
                let (ctrl, page) = (mods.contains(gdk::ModifierType::CONTROL_MASK), (p.list.height() / 44).max(1));
                let delta = match key {
                    gdk::Key::Up | gdk::Key::KP_Up => -1, gdk::Key::Down | gdk::Key::KP_Down => 1,
                    gdk::Key::Page_Up | gdk::Key::KP_Page_Up => -page, gdk::Key::Page_Down | gdk::Key::KP_Page_Down => page,
                    gdk::Key::n | gdk::Key::j if ctrl => 1, gdk::Key::p | gdk::Key::k if ctrl => -1,
                    _ => return glib::Propagation::Proceed,
                };
                p.move_selection(delta);
                glib::Propagation::Stop
            });
            entry.add_controller(keys);
            list.connect_activate(weak_cb!(&picker, |p, _l, pos| { p.choose(pos as usize); }));
            dialog.connect_closed(weak_cb!(&picker, |p, _d| p.closed_now()));
            picker.refresh(); dialog.present(Some(&state.window)); entry.grab_focus();
            picker
        }
    }

    pub fn refresh(&self) {
        body! {
            let query = self.entry.text().to_string();
            let same = *self.query.borrow() == query;
            let sel = self.rows.borrow().get(self.selection.selected() as usize).map(|r| r.key.clone());
            let rows = (self.filter)(&query);
            let objects: Vec<_> = rows.iter().map(|r| glib::BoxedAnyObject::new(r.clone())).collect();
            let keep = sel.filter(|_| same).and_then(|k| rows.iter().position(|r| r.key == k));
            self.query.replace(query); self.rows.replace(rows);
            self.store.splice(0, self.store.n_items(), &objects);
            self.stack.set_visible_child_name(if objects.is_empty() { "empty" } else { "list" });
            if !objects.is_empty() {
                let idx = keep.unwrap_or(0) as u32;
                self.selection.set_selected(idx);
                self.list.scroll_to(idx, gtk::ListScrollFlags::NONE, None::<gtk::ScrollInfo>);
            }
        }
    }

    pub fn type_query(&self, query: &str) {
        body! {
            self.entry.set_text(query); self.entry.set_position(-1); self.refresh();
            let text = some_or!(self.entry.delegate());
            let all = Some((0, query.chars().count() as i32));
            let handlers: Rc<RefCell<Vec<glib::SignalHandlerId>>> = Rc::default();
            let selected = text.connect_notify_local(Some("selection-bound"), move |t, _| {
                if t.selection_bounds() != all { return; }
                let w = t.downgrade();
                glib::idle_add_local_full(glib::Priority::HIGH, move || { if let Some(t) = w.upgrade() && t.selection_bounds() == all { t.set_position(-1); } glib::ControlFlow::Break });
            });
            let watch = handlers.clone();
            let changed = text.connect_changed(move |t| { for id in watch.borrow_mut().drain(..) { t.disconnect(id); } });
            handlers.borrow_mut().extend([selected, changed]);
        }
    }

    fn closed_now(self: Rc<Self>) {
        body! {
            let (replaced, chosen) = (self.closed.get(), self.chosen.take());
            self.forget();
            let state = some_or!(self.state.upgrade());
            if !replaced && let Some(w) = self.previous_focus.upgrade() && w.root().as_ref() == Some(state.window.upcast_ref::<gtk::Root>()) && w.is_mapped() { w.grab_focus(); }
            if let Some(row) = chosen.filter(|_| !replaced) {
                glib::idle_add_local_once(move || if let Some(state) = self.state.upgrade() { (self.choose)(&state, &row); });
            }
        }
    }
}

fn row_icon(kind: &str, row: &PickerRow) -> Option<&'static str> {
    body! {
        match kind {
            KIND => Some(match row.subtitle.split(" · ").next().unwrap_or("") {
                "Editing" => "document-edit-symbolic", "Navigation" => "go-jump-symbolic", "Review" => "object-select-symbolic",
                "Agent" | "Agent quick action" => "chat-message-new-symbolic", "Build and PDF" => "x-office-document-symbolic",
                "Vim" => "utilities-terminal-symbolic", _ => "system-run-symbolic",
            }),
            "quick-open" => {
                if row.key.is_empty() || (row.key.starts_with("line:") && row.title.starts_with("Go to ")) { return Some("go-jump-symbolic"); }
                if row.key.starts_with("line:") && !row.badge.as_deref().is_some_and(|b| b.starts_with("Line ")) {
                    return Some(if row.subtitle.contains(" · ") { "go-jump-symbolic" } else { "view-list-symbolic" });
                }
                if row.badge.as_deref() == Some("Unsaved") { return Some("document-edit-symbolic"); }
                let raw = row.key.strip_prefix("line:").and_then(|r| r.splitn(3, ':').nth(2)).unwrap_or(&row.key);
                let path = std::path::Path::new(raw);
                Some(match path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() {
                    Some("bib" | "bst") => "x-office-document-symbolic", Some("sty" | "cls" | "def" | "clo") => "package-x-generic-symbolic",
                    _ if path.file_name().is_some_and(|n| n == "latexmkrc") => "system-run-symbolic", _ => "text-x-generic-symbolic",
                })
            }
            "recent-projects" => Some("folder-symbolic"),
            _ => None,
        }
    }
}

fn row_widget() -> gtk::Box {
    let icon = set! { gtk::Image::new(); set_pixel_size(16), set_valign(gtk::Align::Center), add_css_class("dim-label"), set_visible(false) };
    let title = set! { gtk::Label::new(None); set_xalign(0.0), set_ellipsize(gtk::pango::EllipsizeMode::End), set_use_markup(true), add_css_class("lemma-picker-title") };
    let subtitle = set! { gtk::Label::new(None); set_xalign(0.0), set_ellipsize(gtk::pango::EllipsizeMode::Middle), set_use_markup(true), set_css_classes(&["dim-label", "caption"]) };
    let titles = set! { gtk::Box::new(gtk::Orientation::Vertical, 2); set_valign(gtk::Align::Center), set_hexpand(true), append(&title), append(&subtitle) };
    let badge = set! { gtk::Label::new(None); set_valign(gtk::Align::Center), set_css_classes(&["dim-label", "lemma-picker-badge"]) };
    let check = set! { gtk::Image::from_icon_name("object-select-symbolic"); set_valign(gtk::Align::Center), update_property(&[gtk::accessible::Property::Label("On")]) };
    let shortcut = set! { adw::ShortcutLabel::new(""); set_valign(gtk::Align::Center) };
    set! { gtk::Box::new(gtk::Orientation::Horizontal, 12); append(&icon), append(&titles), append(&badge), append(&check), append(&shortcut) }
}

fn bind_row(child: &gtk::Widget, row: &PickerRow, kind: &str) {
    body! {
        let icon = some_or!(child.first_child().and_downcast::<gtk::Image>());
        let ic = row_icon(kind, row);
        let _ = set! { &icon; set_icon_name(ic), set_visible(ic.is_some()) };
        let titles = some_or!(icon.next_sibling());
        if let (Some(t), Some(s)) = (titles.first_child().and_downcast::<gtk::Label>(), titles.last_child().and_downcast::<gtk::Label>()) {
            t.set_markup(&highlight_markup(&row.title, &row.title_positions));
            s.set_markup(&highlight_markup(&row.subtitle, &row.subtitle_positions));
            s.set_visible(!row.subtitle.is_empty());
        }
        let badge = titles.next_sibling();
        if let Some(b) = badge.clone().and_downcast::<gtk::Label>() { let _ = set! { &b; set_label(row.badge.as_deref().unwrap_or("")), set_visible(row.badge.is_some()) }; }
        let check = badge.and_then(|b| b.next_sibling());
        if let Some(c) = &check { c.set_visible(row.checked); }
        if let Some(sc) = check.and_then(|c| c.next_sibling()).and_downcast::<adw::ShortcutLabel>() { let _ = set! { &sc; set_accelerator(&row.accel), set_visible(!row.accel.is_empty()) }; }
        child.set_sensitive(row.enabled);
        let desc = if row.subtitle.is_empty() { row.title.clone() } else { format!("{}, {}", row.title, row.subtitle) };
        child.update_property(&[gtk::accessible::Property::Label(&desc)]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(name: &str, label: &str, keywords: &'static [&'static str]) -> Command {
        Command {
            name: name.into(),
            label: label.into(),
            group: ShortcutGroup::General,
            quick: false,
            accels: Vec::new(),
            vim: Vec::new(),
            enabled: true,
            reason: None,
            state: None,
            keywords,
        }
    }

    #[test]
    fn names_markup_and_recent_parsing() {
        body! {
            assert_eq!(label_from_name("toggle-pdf-sidebar"), "Toggle PDF Sidebar");
            assert_eq!(label_from_name("history_restore"), "History Restore");
            assert_eq!(searchable_name("win.toggle-vim"), "toggle vim");
            for (t, idx, exp) in [("Save & Go", &[][..], "Save &amp; Go"), ("Save", &[0, 1][..], "<b>Sa</b>ve"), ("a<b", &[1, 2][..], "a<b>&lt;b</b>"), ("Open…", &[4, 5][..], "Open<b>…</b>")] {
                assert_eq!(highlight_markup(t, idx), exp);
            }
            assert_eq!(char_positions("Open…", &[4, 5, 6, 9]), [4]);
            let mut raw: Vec<String> = (0..MAX_RECENT + 5).map(|i| format!("win.action-{i}")).collect();
            raw.insert(1, "not an action".into()); raw.insert(2, "missing_dot".into());
            let parsed = parse_recent(&serde_json::to_string(&raw).unwrap());
            assert_eq!((parsed.len(), parsed[0].as_str(), parsed[1].as_str()), (MAX_RECENT, "win.action-0", "win.action-1"));
            assert!(parse_recent("not json").is_empty());
        }
    }

    #[test]
    fn ranking_recent_words_and_keywords() {
        body! {
            let list = [cmd("win.a", "A", &[]), cmd("win.b", "B", &[]), cmd("win.c", "C", &[])];
            let ord = |q, r: &[String]| rank(&list, q, r).iter().map(|x| x.index).collect::<Vec<_>>();
            assert_eq!(ord("", &["win.c".into(), "win.x".into(), "win.b".into()]), [2, 1, 0]);
            assert_eq!(ord("  ", &[]), [0, 1, 2]);
            let list = [cmd("win.toggle-vim", "Vim Mode", &[]), cmd("win.pdf-zoom-in", "Zoom In PDF", &[]), cmd("win.pdf-zoom-out", "Zoom Out PDF", &[])];
            let names = |q| rank(&list, q, &[]).iter().map(|r| list[r.index].name.as_str()).collect::<Vec<_>>();
            assert_eq!(names("pdf in"), ["win.pdf-zoom-in"]);
            assert_eq!(names("toggle vim"), ["win.toggle-vim"]);
            assert_eq!(names("zoom")[..2], ["win.pdf-zoom-in", "win.pdf-zoom-out"]);
            assert!(names("qqq").is_empty());
            assert_eq!(rank(&list, "zoom", &[])[0].positions, [0, 1, 2, 3]);
            let list = [cmd("win.sync-forward", "Show Cursor in PDF", &["synctex", "forward"]), cmd("win.align-columns", "Align Columns", &["ampersand", "matrix"]), cmd("win.toggle-focus-mode", "Focus Mode", &["zen", "focus"]), cmd("win.direct-zen", "Zen", &[])];
            let k = |q| rank(&list, q, &[]).iter().map(|r| list[r.index].name.as_str()).collect::<Vec<_>>();
            assert_eq!(k("synctex"), ["win.sync-forward"]);
            assert_eq!(k("ampersand"), ["win.align-columns"]);
            assert_eq!(k("zen")[0], "win.direct-zen");
            assert!(k("zen").contains(&"win.toggle-focus-mode"));
        }
    }
}
