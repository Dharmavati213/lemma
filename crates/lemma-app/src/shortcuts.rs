//! Keyboard shortcuts dialog (`win.shortcuts`, Ctrl+?), generated from the palette and key tables.

use crate::app::{self, ShortcutGroup};
use crate::window::WindowState;
use adw::prelude::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

macro_rules! defs { ($($it:item)*) => { $($it)* }; }

const MODS: &[(&str, &str, Option<&str>)] = &[
    ("Ctrl", "<Control>", Some("Control_L")),
    ("Control", "<Control>", Some("Control_L")),
    ("Shift", "<Shift>", Some("Shift_L")),
    ("Alt", "<Alt>", Some("Alt_L")),
    ("Super", "<Super>", None),
];

type DialogPair = (
    glib::WeakRef<adw::ApplicationWindow>,
    glib::WeakRef<adw::ShortcutsDialog>,
);
thread_local! { static OPEN: RefCell<Vec<DialogPair>> = const { RefCell::new(Vec::new()) }; }

defs! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ShortcutEntry { pub title: String, pub subtitle: String, pub accel: String }

    /// Converts a [`app::KEY_LAYER_SHORTCUTS`] description to `adw::ShortcutLabel` syntax.
    pub fn key_accelerator(label: &str) -> Option<(String, bool)> {
        let (mut alts, mut click) = (Vec::new(), false);
        let keys = if label.contains("Click") { label.split_whitespace().next()? } else { label };
        for alt in keys.split(" / ") {
            let parts: Vec<&str> = alt.split('+').collect();
            let (&key, mods) = parts.split_last()?;
            if key == "Click" {
                click = true;
                alts.push(MODS.iter().find(|m| m.0 == *mods.first().unwrap_or(&""))?.2?.into());
                continue;
            }
            let mut accel = String::new();
            for &m in mods { accel.push_str(MODS.iter().find(|x| x.0 == m)?.1); }
            let name = match key {
                "Space" => "space".into(), "Plus" => "plus".into(), "Minus" => "minus".into(),
                "Tab" | "Return" | "Escape" | "BackSpace" | "Delete" | "Left" | "Right" | "Up" | "Down" | "Home" | "End" => key.into(),
                k if k.chars().count() == 1 => {
                    let c = k.chars().next()?;
                    let mut ak = crate::palette::vim_accelerator(&c.to_lowercase().to_string())?;
                    if c.is_uppercase() && mods.is_empty() { ak.insert_str(0, "<Shift>"); }
                    ak
                }
                k if k.starts_with('F') && k[1..].parse::<u8>().is_ok() => k.into(),
                _ => return None,
            };
            accel.push_str(&name);
            alts.push(accel);
        }
        Some((alts.join(" "), click))
    }

    pub fn sections(state: &WindowState) -> Vec<(ShortcutGroup, Vec<ShortcutEntry>)> {
        let mut out: Vec<_> = ShortcutGroup::ALL.iter().map(|&g| (g, Vec::new())).collect();
        let push = |out: &mut [(ShortcutGroup, Vec<ShortcutEntry>)], g: ShortcutGroup, title, sub: &str, accel| {
            out[g as usize].1.push(ShortcutEntry { title, subtitle: sub.into(), accel });
        };
        let cmds = crate::palette::commands(state);
        let mut idx: HashMap<&str, (usize, &str)> = HashMap::with_capacity(cmds.len());
        for (i, c) in cmds.iter().enumerate() {
            idx.entry(&c.name).or_insert((i, &c.label));
            if !c.accels.is_empty() { push(&mut out, c.group, c.label.clone(), if c.quick { "Agent quick action" } else { "" }, c.accels.join(" ")); }
        }
        let mut vim: Vec<_> = state.config.vim.normal_bindings().into_iter().collect();
        vim.sort_by_key(|(k, a)| (idx.get(a.as_str()).map_or(usize::MAX, |v| v.0), k.clone()));
        for (keys, act) in vim {
            if let Some(accel) = crate::palette::vim_accelerator(&keys) {
                let title = idx.get(act.as_str()).map(|v| v.1.into()).or_else(|| app::action_info(&act).map(|d| d.label)).unwrap_or(act);
                push(&mut out, ShortcutGroup::Vim, title, "Normal mode", accel);
            }
        }
        for &(keys, what, group) in app::KEY_LAYER_SHORTCUTS {
            if let Some((accel, click)) = key_accelerator(keys) {
                let mut ch = what.chars();
                let title = ch.next().map(|c| c.to_uppercase().chain(ch).collect()).unwrap_or_default();
                push(&mut out, group, title, if click { keys } else { "" }, accel);
            } else { tracing::warn!("shortcuts: cannot show {keys:?}"); }
        }
        out
    }

    fn search_empty(dialog: &adw::ShortcutsDialog) -> bool {
        let mut stack = vec![dialog.clone().upcast::<gtk::Widget>()];
        while let Some(w) = stack.pop() {
            if let Some(e) = w.downcast_ref::<gtk::SearchEntry>() { return e.text().is_empty(); }
            let mut c = w.first_child();
            while let Some(child) = c { c = child.next_sibling(); stack.push(child); }
        }
        true
    }

    pub fn dialog(state: &WindowState) -> Option<adw::ShortcutsDialog> {
        OPEN.with_borrow_mut(|open| {
            open.retain(|(w, d)| w.upgrade().is_some() && d.upgrade().is_some());
            open.iter().find(|(w, _)| w.upgrade().as_ref() == Some(&state.window)).and_then(|(_, d)| d.upgrade())
        })
    }

    pub fn show(state: &Rc<WindowState>) {
        if dialog(state).is_some() { return; }
        let dlg = adw::ShortcutsDialog::new();
        for (group, entries) in sections(state).into_iter().filter(|(_, e)| !e.is_empty()) {
            let sec = adw::ShortcutsSection::new(Some(group.title()));
            for e in entries {
                let item = adw::ShortcutsItem::new(&e.title, &e.accel);
                if !e.subtitle.is_empty() { item.set_subtitle(&e.subtitle); }
                sec.add(item);
            }
            dlg.add(sec);
        }
        let (esc, weak) = (gtk::EventControllerKey::new(), dlg.downgrade());
        esc.set_propagation_phase(gtk::PropagationPhase::Capture);
        esc.connect_key_pressed(move |_, key, _, mods| {
            let plain = (mods & gtk::accelerator_get_default_mod_mask()).is_empty();
            if key == gtk::gdk::Key::Escape && plain && let Some(d) = weak.upgrade() && search_empty(&d) { d.close(); return glib::Propagation::Stop; }
            glib::Propagation::Proceed
        });
        dlg.add_controller(esc);
        OPEN.with_borrow_mut(|o| o.push((state.window.downgrade(), dlg.downgrade())));
        dlg.connect_closed(|d| OPEN.with_borrow_mut(|o| o.retain(|(_, x)| x.upgrade().is_some_and(|x| x != *d))));
        dlg.present(Some(&state.window));
    }
}
