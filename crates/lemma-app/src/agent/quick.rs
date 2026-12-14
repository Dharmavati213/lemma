//! Quick actions (prompt templates from `prompts.toml`) and "Ask agent to fix".

use super::{PromptBlock, PromptOrigin, inline, panel};
use crate::diagnostics_panel::Problem;
use crate::settings::ConfigFile;
use crate::ui::{SignalGroup, add_action};
use crate::weak_cb;
use crate::window::WindowState;
use adw::prelude::*;
use lemma_config::{PromptContext, PromptTemplate, PromptVars, find_prompt};
use std::{cell::RefCell, collections::VecDeque, rc::Rc};

pub const CONTEXT_LINES: u32 = 20;
pub const MAX_SELECTION_CHARS: usize = 50_000;
pub const MAX_CONTEXT_LINE_CHARS: usize = 500;
const MAX_DIAGNOSTIC_CHARS: usize = 4_000;

macro_rules! one_liners {
    ($($vis:vis fn $n:ident($($a:tt)*) $(-> $r:ty)? { $($b:tt)* })*) => {
        $($vis fn $n($($a)*) $(-> $r)? { $($b)* })*
    };
}

#[derive(Default)]
struct Quick {
    actions: RefCell<Vec<(String, bool)>>,
    watch: RefCell<SignalGroup>,
    items: RefCell<Option<gio::Menu>>,
}

thread_local! {
    static WINDOWS: RefCell<Vec<(glib::WeakRef<adw::ApplicationWindow>, Rc<Quick>)>> =
        const { RefCell::new(Vec::new()) };
}

one_liners! {
    fn quick_of(s: &WindowState) -> Option<Rc<Quick>> { WINDOWS.with_borrow_mut(|ws| { ws.retain(|(w, _)| w.upgrade().is_some()); ws.iter().find(|(w, _)| w.upgrade().as_ref() == Some(&s.window)).map(|(_, q)| q.clone()) }) }
    pub fn actions(s: &WindowState) -> Vec<String> { quick_of(s).map(|q| q.actions.borrow().iter().map(|(a, _)| a.clone()).collect()).unwrap_or_default() }
    pub(super) fn menu_items(s: &WindowState) -> Option<gio::Menu> { quick_of(s).and_then(|q| q.items.borrow().clone()) }
    pub(super) fn agent_changed(s: &WindowState) { if let Some(items) = menu_items(s) { fill_editor_menu(s, &items); } }
    fn send(s: &Rc<WindowState>, blocks: Vec<PromptBlock>, origin: PromptOrigin) -> Result<(), String> {
        if s.agent_controller().is_none() { return Err("This window has no agent".into()); }
        if panel::send_prompt(s, blocks, origin) { s.agent.split.set_show_sidebar(true); }
        Ok(())
    }
    pub fn agent_command(s: &Rc<WindowState>, arg: &str) -> Result<(), String> { let arg = arg.trim(); if arg.is_empty() { panel::focus_prompt(s); Ok(()) } else if find_prompt(&s.prompts(), arg).is_some() { run(s, arg) } else { send(s, vec![PromptBlock::Text(arg.to_owned())], PromptOrigin::Panel) } }
    fn truncate_chars(text: &str, max: usize) -> std::borrow::Cow<'_, str> { match text.char_indices().nth(max) { Some((at, _)) => std::borrow::Cow::Owned(format!("{}…", &text[..at])), None => std::borrow::Cow::Borrowed(text) } }
    fn watch_selection(s: &Rc<WindowState>) { let Some(q) = quick_of(s) else { return }; q.watch.borrow_mut().clear(); if let Some(ed) = s.active_editor() { let b = ed.buffer(); let id = b.connect_has_selection_notify(weak_cb!(s, |st, _b| refresh_enabled(&st))); q.watch.borrow_mut().push(b, id); } refresh_enabled(s); }
    fn refresh_enabled(s: &WindowState) { let Some(q) = quick_of(s) else { return }; let sel = s.active_editor().is_some_and(|e| e.buffer().has_selection()); for (name, needs) in q.actions.borrow().iter() { if let Some(a) = s.window.lookup_action(name).and_then(|a| a.downcast::<gio::SimpleAction>().ok()) { a.set_enabled(sel || !needs); } } }
    fn fill_editor_menu(s: &WindowState, items: &gio::Menu) { let name = super::bridge::agent_label(panel::backend(s), &s.config.agent).replace('_', "__"); let (sub, edit) = (gio::Menu::new(), gio::Menu::new()); edit.append(Some(&format!("_Edit with {name}…")), Some("win.agent-inline-edit")); sub.append_section(None, &edit); sub.append_section(None, items); s.editor_menu.remove_all(); s.editor_menu.append_submenu(Some(&format!("_{name}")), &sub); }
}

pub fn install(state: &Rc<WindowState>) {
    WINDOWS.with_borrow_mut(|ws| ws.push((state.window.downgrade(), Rc::default())));
    rebuild(state);
    state.connect_config_changed(|s, f| match f {
        ConfigFile::Prompts => rebuild(s),
        ConfigFile::Config => agent_changed(s),
        _ => {}
    });
    state
        .tab_view
        .connect_selected_page_notify(weak_cb!(state, |s, _tv| watch_selection(&s)));
    watch_selection(state);
}

fn action_name(t: &PromptTemplate, taken: &[(String, bool)]) -> String {
    let slug: String = t
        .slug()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    let base = format!("quick-{}", if slug.is_empty() { "action" } else { &slug });
    let (mut name, mut n) = (base.clone(), 2);
    while taken.iter().any(|(a, _)| *a == name) {
        (name, n) = (format!("{base}-{n}"), n + 1);
    }
    name
}

fn rebuild(state: &Rc<WindowState>) {
    let Some(quick) = quick_of(state) else { return };
    for (a, _) in quick.actions.take() {
        state.app.set_accels_for_action(&format!("win.{a}"), &[]);
        state.window.remove_action(&a);
    }
    let (items, mut actions, prompts) = (gio::Menu::new(), Vec::new(), state.prompts());
    let valid_key = |k: &&str| gtk::accelerator_parse(*k).is_some();
    for t in prompts
        .iter()
        .filter(|t| t.context != PromptContext::Diagnostic)
    {
        let (name, title) = (action_name(t, &actions), t.name.clone());
        let cb = weak_cb!(state, |s| if let Err(e) = run(&s, &title) {
            s.toast(&e);
        });
        add_action(&state.window, &name, cb);
        let det = format!("win.{name}");
        if let Some(k) = t.key.as_deref().filter(valid_key) {
            crate::app::set_default_accels(state, &[(det.as_str(), &[k])]);
        }
        match state.config.keys.bindings.get(&det).map(String::as_str) {
            Some("") => state.app.set_accels_for_action(&det, &[]),
            Some(a) if valid_key(&a) => state.app.set_accels_for_action(&det, &[a]),
            _ => {}
        }
        items.append(Some(&t.name), Some(&det));
        actions.push((name, t.needs_selection));
    }
    quick.actions.replace(actions);
    fill_editor_menu(state, &items);
    quick.items.replace(Some(items.clone()));
    panel::sync_quick_menu(state, &items);
    refresh_enabled(state);
}

pub fn run(state: &Rc<WindowState>, name: &str) -> Result<(), String> {
    let t = find_prompt(&state.prompts(), name)
        .ok_or_else(|| format!("There is no quick action “{}”", name.trim()))?
        .clone();
    if t.context == PromptContext::Diagnostic {
        let p = nearest_problem(state).ok_or("There is no build error to fix")?;
        fix_with(state, &t, &p);
        return Ok(());
    }
    let ed = state.active_editor().ok_or("No document is open")?;
    let (buf, file) = (
        ed.buffer(),
        state.workspace.root().agent_name(ed.document().path()),
    );
    let (selection, line) = match t.context {
        PromptContext::File => (
            String::new(),
            buf.iter_at_mark(&buf.get_insert()).line() + 1,
        ),
        _ => {
            let (s, e) = match buf.selection_bounds() {
                Some(b) => b,
                None if t.needs_selection => {
                    return Err(format!("“{}” works on a selection", t.name));
                }
                None => inline::paragraph_bounds(&buf.iter_at_mark(&buf.get_insert())),
            };
            let text = buf.text(&s, &e, false).to_string();
            if text.chars().count() > MAX_SELECTION_CHARS {
                return Err(format!(
                    "The selection is too long for a quick action (at most {MAX_SELECTION_CHARS} characters)"
                ));
            }
            (text, s.line() + 1)
        }
    };
    let vars = PromptVars {
        selection: &selection,
        file: &file,
        line: u32::try_from(line).ok(),
        diagnostic: "",
    };
    send(
        state,
        vec![PromptBlock::Text(t.fill(&vars))],
        PromptOrigin::QuickAction(t.name),
    )
}

fn nearest_problem(state: &Rc<WindowState>) -> Option<Problem> {
    let probs = state.build.get()?.diagnostics().problems_for_agent();
    if let Some(ed) = state.active_editor() {
        let (line, path) = (ed.cursor_position().0, ed.document().path());
        let near = probs
            .iter()
            .filter(|p| p.path == path)
            .filter_map(|p| Some((p.line?.abs_diff(line), p)))
            .min_by_key(|(d, _)| *d);
        if let Some((_, p)) = near {
            return Some(p.clone());
        }
    }
    probs
        .iter()
        .find(|p| p.severity == lemma_core::Severity::Error)
        .or(probs.first())
        .cloned()
}

pub fn fix_diagnostic(state: &Rc<WindowState>, problem: &Problem) {
    let ts = state.prompts();
    let is_diag = |t: &&PromptTemplate| t.context == PromptContext::Diagnostic;
    let t = find_prompt(&ts, "Fix this error")
        .filter(is_diag)
        .or_else(|| ts.iter().find(is_diag))
        .cloned()
        .or_else(|| {
            lemma_config::default_prompts()
                .into_iter()
                .find(|t| t.context == PromptContext::Diagnostic)
        });
    match t {
        Some(t) => fix_with(state, &t, problem),
        None => state.toast("There is no “Fix this error” quick action"),
    }
}

fn fix_with(state: &Rc<WindowState>, t: &PromptTemplate, p: &Problem) {
    let (path, st, t, p) = (p.path.clone(), state.clone(), t.clone(), p.clone());
    let go = move |text: Option<String>| {
        let prompt = diagnostic_prompt(&st, &t, &p, text.as_deref());
        if panel::send_prompt(
            &st,
            vec![PromptBlock::Text(prompt)],
            PromptOrigin::FixDiagnostic,
        ) {
            st.agent.split.set_show_sidebar(true);
        }
    };
    match state.workspace.get(&path) {
        Some(doc) => go(Some(doc.text())),
        None => {
            glib::spawn_future_local(async move {
                let text = crate::workspace::load_file(&path)
                    .await
                    .ok()
                    .map(|(b, _)| String::from_utf8_lossy(&b).into_owned());
                go(text);
            });
        }
    }
}

pub fn diagnostic_prompt(
    state: &WindowState,
    t: &PromptTemplate,
    p: &Problem,
    text: Option<&str>,
) -> String {
    let file = state.workspace.root().agent_name(&p.path);
    let ctx = match (text, p.line) {
        (Some(tx), Some(l)) => numbered_context(tx, l, CONTEXT_LINES),
        _ => String::new(),
    };
    let msg = crate::diagnostics_panel::display_message(&p.message);
    let diag = p
        .context
        .as_ref()
        .map_or_else(|| msg.to_owned(), |c| format!("{msg}\n{c}"));
    let diag = truncate_chars(&diag, MAX_DIAGNOSTIC_CHARS);
    t.fill(&PromptVars {
        selection: &ctx,
        file: &file,
        line: p.line,
        diagnostic: &diag,
    })
}

pub fn numbered_context(text: &str, line: u32, around: u32) -> String {
    let (first, last) = (
        line.saturating_sub(around).max(1),
        line.saturating_add(around),
    );
    let mut lines: VecDeque<(u32, String)> = VecDeque::new();
    for (i, c) in text.split('\n').enumerate() {
        let n = u32::try_from(i + 1).unwrap_or(u32::MAX);
        if n < first {
            continue;
        }
        if n > last {
            break;
        }
        let m = if n == line { '>' } else { ' ' };
        let c = truncate_chars(c.strip_suffix('\r').unwrap_or(c), MAX_CONTEXT_LINE_CHARS);
        lines.push_back((n, format!("{m}{n:>5}  {c}\n")));
    }
    let mut total: usize = lines.iter().map(|(_, l)| l.chars().count()).sum();
    while total > MAX_SELECTION_CHARS && lines.len() > 1 {
        let front = lines[0].0.abs_diff(line) >= lines[lines.len() - 1].0.abs_diff(line);
        if let Some((_, l)) = if front {
            lines.pop_front()
        } else {
            lines.pop_back()
        } {
            total -= l.chars().count();
        }
    }
    lines.into_iter().map(|(_, l)| l).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[rustfmt::skip]
    fn numbered_context_and_action_names() {
        let tx = "a\nb\nc\nd\ne\n";
        assert_eq!(numbered_context(tx, 3, 1), "     2  b\n>    3  c\n     4  d\n");
        assert_eq!(numbered_context(tx, 1, 1), ">    1  a\n     2  b\n");
        assert_eq!(numbered_context("x\r\ny", 2, 5), "     1  x\n>    2  y\n");
        assert_eq!(numbered_context("x", 9, 2), "");
        let long = "é".repeat(MAX_CONTEXT_LINE_CHARS + 10);
        let mk = numbered_context(&format!("a\n{long}\nb\n"), 2, 1).lines().nth(1).unwrap().to_owned();
        assert!(mk.ends_with('…') && mk.chars().count() == 8 + MAX_CONTEXT_LINE_CHARS + 1);
        let ctx = numbered_context(&format!("{long}\n").repeat(400), 200, 300);
        assert!(ctx.chars().count() <= MAX_SELECTION_CHARS && ctx.contains(">  200  "));
        let mut t = lemma_config::default_prompts()[2].clone();
        assert_eq!(action_name(&t, &[]), "quick-proofread");
        assert_eq!(action_name(&t, &[("quick-proofread".into(), true)]), "quick-proofread-2");
        t.name = "Übersetzen ins Deutsche".into();
        assert_eq!(action_name(&t, &[]), "quick-bersetzen-ins-deutsche");
        t.name = "ÄÖÜ".into();
        assert_eq!(action_name(&t, &[]), "quick-action");
    }
}
