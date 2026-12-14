//! Vim emulation via GtkSourceView's `VimIMContext`, capture guard, and ex-command helpers.
pub mod substitute;

use super::TexView;
use crate::ui::IdleCoalescer;
use gtk::gdk::{self, Key, ModifierType as Mod};
use gtk::prelude::*;
use sourceview5::VimIMContext;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

pub struct Vim {
    im: VimIMContext,
    keys: gtk::EventControllerKey,
    guard: gtk::EventControllerKey,
    guard_widget: glib::WeakRef<gtk::Widget>,
    view: glib::WeakRef<TexView>,
    joins: Rc<JoinGuard>,
    buffer: glib::WeakRef<gtk::TextBuffer>,
    changed: Option<glib::SignalHandlerId>,
}
impl Vim {
    pub fn attach(view: &TexView) -> Self {
        let (im, keys, guard) = (
            VimIMContext::new(),
            gtk::EventControllerKey::new(),
            gtk::EventControllerKey::new(),
        );
        keys.set_im_context(Some(&im));
        for c in [&keys, &guard] {
            c.set_propagation_phase(gtk::PropagationPhase::Capture);
        }
        view.add_controller(keys.clone());
        im.set_client_widget(Some(view));
        let joins = Rc::new(JoinGuard::default());
        let (wim, wv, gj) = (im.downgrade(), view.downgrade(), joins.clone());
        guard.connect_key_pressed(move |_, kv, _, st| {
            if let (Some(im), Some(v)) = (wim.upgrade(), wv.upgrade())
                && gj.blocks(&im, &v, kv, st)
            {
                v.error_bell();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        let gw = view.parent().unwrap_or_else(|| view.clone().upcast());
        gw.add_controller(guard.clone());
        let (buf, rec) = (view.buffer(), joins.clone());
        let changed = Some(buf.connect_changed(move |_| rec.on_change()));
        let (guard_widget, view, buffer) = (gw.downgrade(), view.downgrade(), buf.downgrade());
        Self {
            im,
            keys,
            guard,
            guard_widget,
            view,
            joins,
            buffer,
            changed,
        }
    }
    pub fn detach(mut self) {
        self.im.reset();
        self.keys.set_im_context(None::<&gtk::IMContext>);
        self.im.set_client_widget(None::<&gtk::Widget>);
        if let Some(w) = self.guard_widget.upgrade() {
            w.remove_controller(&self.guard);
        }
        if let Some(v) = self.view.upgrade() {
            v.remove_controller(&self.keys);
            v.set_overwrite(false);
        }
        if let (Some(b), Some(id)) = (self.buffer.upgrade(), self.changed.take()) {
            b.disconnect(id);
        }
        self.joins.reset.cancel();
        self.joins.last_join.set(None);
    }
    pub fn blocks_key(&self, kv: Key, st: Mod) -> bool {
        let j = &self.joins;
        self.view
            .upgrade()
            .is_some_and(|v| j.blocks(&self.im, &v, kv, st))
    }
    pub fn im(&self) -> &VimIMContext {
        &self.im
    }
    /// Current Vim mode with zero `String` allocation.
    pub fn mode(&self) -> VimMode {
        mode_from_bar(&self.im.command_bar_text())
    }
    pub fn status(&self) -> VimStatus {
        VimStatus::from_texts(&self.im.command_bar_text(), &self.im.command_text())
    }
}

pub fn feed_key(im: &VimIMContext, view: &TexView, kv: Key, mut st: Mod) -> bool {
    let Some(s) = view.native().and_then(|n| n.surface()) else {
        return false;
    };
    let d = s.display();
    let Some(kb) = d.default_seat().and_then(|x| x.keyboard()) else {
        return false;
    };
    let Some(k) = d
        .map_keyval(kv)
        .and_then(|v| v.into_iter().min_by_key(gdk::KeymapKey::level))
    else {
        return false;
    };
    if k.level() > 0 {
        st |= Mod::SHIFT_MASK;
    }
    let hit = im.filter_key(true, &s, &kb, 0, k.keycode(), st, k.group());
    im.filter_key(false, &s, &kb, 0, k.keycode(), st, k.group());
    hit
}
pub fn cancel_pending(im: &VimIMContext, view: &TexView) {
    if mode_from_bar(&im.command_bar_text()) == VimMode::Normal
        && !im.command_text().trim().is_empty()
    {
        feed_key(im, view, Key::Escape, Mod::empty());
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum KeyRole {
    #[default]
    Idle,
    Join(u32),
    Repeat(Option<u32>),
    Undo,
    Other,
}
#[derive(Default)]
struct JoinGuard {
    role: Cell<KeyRole>,
    last_join: Cell<Option<u32>>,
    typed: RefCell<String>,
    reset: IdleCoalescer,
}
impl JoinGuard {
    fn blocks(self: &Rc<Self>, im: &VimIMContext, view: &TexView, kv: Key, st: Mod) -> bool {
        let (role, blk) = self.classify(im, view, kv, st);
        self.role.set(if blk { KeyRole::Other } else { role });
        let cb = crate::weak_cb!(self, |g| g.role.set(KeyRole::Idle));
        self.reset.schedule(glib::Priority::HIGH, cb);
        if blk {
            cancel_pending(im, view);
        }
        blk
    }
    fn on_change(&self) {
        match self.role.get() {
            KeyRole::Join(n) => self.last_join.set(Some(n)),
            KeyRole::Repeat(c) => {
                if let Some(n) = self.last_join.get() {
                    self.last_join.set(Some(c.unwrap_or(n)));
                }
            }
            KeyRole::Undo | KeyRole::Idle => {}
            KeyRole::Other => self.last_join.set(None),
        }
    }
    fn classify(&self, im: &VimIMContext, view: &TexView, kv: Key, st: Mod) -> (KeyRole, bool) {
        let m = mode_from_bar(&im.command_bar_text());
        let norm = m == VimMode::Normal;
        let vis = matches!(
            m,
            VimMode::Visual | VimMode::VisualLine | VimMode::VisualBlock
        );
        if !(norm || vis) {
            return (KeyRole::Other, false);
        }
        let mods = Mod::CONTROL_MASK | Mod::ALT_MASK | Mod::SUPER_MASK | Mod::META_MASK;
        if st.intersects(mods) {
            let redo = norm && st.contains(Mod::CONTROL_MASK) && matches!(kv, Key::r | Key::R);
            return (if redo { KeyRole::Undo } else { KeyRole::Other }, false);
        }
        let ct = im.command_text();
        let cmd = ct.trim();
        let d = cmd.bytes().take_while(u8::is_ascii_digit).count();
        let cnt = cmd[..d].parse::<u32>().ok().map(|n| n.clamp(1, 99_999));
        let p = &cmd[d..];
        let arg = p == "\""
            || p.ends_with(['f', 'F', 't', 'T', 'r', 'm', '\'', '`', '@', 'q'])
            || (p.is_empty() && super::keys::waits_invisibly(&self.typed.borrow()));
        if norm {
            let mut t = self.typed.borrow_mut();
            t.clear();
            t.push_str(cmd);
            if let Some(c) = kv.to_unicode().filter(|c| !c.is_control()) {
                t.push(c);
            }
        }
        if arg {
            return (KeyRole::Other, false);
        }
        let buf = view.buffer();
        let cur = || buf.iter_at_mark(&buf.get_insert()).line();
        let hangs = |l: i32, n: u32| join_range_would_hang(&buf, l, l.saturating_add_unsigned(n));
        match kv {
            Key::J => {
                let (l, n) = if vis {
                    buf.selection_bounds().map_or_else(
                        || (cur(), 1),
                        |(s, e)| {
                            let (f, le) = (s.line(), e.line());
                            let l = le - i32::from(e.starts_line() && le > f);
                            (f, u32::try_from(l - f).unwrap_or(0).max(1) + 1)
                        },
                    )
                } else {
                    (cur(), cnt.unwrap_or(1))
                };
                (KeyRole::Join(n), hangs(l, n))
            }
            Key::period if norm && p.is_empty() => (
                KeyRole::Repeat(cnt),
                self.last_join
                    .get()
                    .is_some_and(|l| hangs(cur(), cnt.map_or(l, |c| c.max(l)))),
            ),
            Key::u if norm && p.is_empty() => (KeyRole::Undo, false),
            _ => (KeyRole::Other, false),
        }
    }
}

fn trailing_ws(buf: &gtk::TextBuffer) -> Option<(i32, Option<i32>)> {
    let (end, mut it) = (buf.end_iter(), buf.end_iter());
    while it.backward_char() {
        if !it.char().is_whitespace() {
            let l = it.line();
            it.forward_char();
            return (it != end).then_some((it.offset(), Some(l)));
        }
    }
    (end.offset() > 0).then_some((0, None))
}
fn line_tail(buf: &gtk::TextBuffer, line: i32) -> Option<i32> {
    let start = buf.iter_at_line(line)?;
    let mut end = start;
    if !end.ends_line() {
        end.forward_to_line_end();
    }
    while end.offset() > start.offset() {
        let mut p = end;
        p.backward_char();
        if !p.char().is_whitespace() {
            break;
        }
        end = p;
    }
    Some(end.offset())
}
pub fn join_range_would_hang(buffer: &impl IsA<gtk::TextBuffer>, first: i32, last: i32) -> bool {
    let (buf, end) = (buffer.as_ref(), buffer.as_ref().end_iter().offset());
    trailing_ws(buf).is_some_and(|(t, nb)| {
        nb.is_none_or(|l| last > l) || line_tail(buf, first).is_some_and(|o| o >= t && o < end)
    })
}
pub fn join_would_hang(buffer: &impl IsA<gtk::TextBuffer>, line: i32) -> bool {
    let (buf, end) = (buffer.as_ref(), buffer.as_ref().end_iter().offset());
    trailing_ws(buf).is_some_and(|(t, _)| line_tail(buf, line).is_some_and(|o| o >= t && o < end))
}

fn parse_addr(
    s: &str,
    cur: i32,
    last: i32,
    sel: Option<(i32, i32)>,
) -> Option<(Option<i32>, &str)> {
    let dig = |t: &str| t.bytes().take_while(u8::is_ascii_digit).count();
    let (mut line, mut rest) = match s.as_bytes().first()? {
        b'.' => (Some(cur), &s[1..]),
        b'$' => (Some(last), &s[1..]),
        b'0'..=b'9' => {
            let n = dig(s);
            let l = s[..n]
                .parse::<i64>()
                .unwrap_or(i64::MAX)
                .saturating_sub(1)
                .max(0);
            (Some(i32::try_from(l).unwrap_or(i32::MAX)), &s[n..])
        }
        b'\'' => {
            let m = s[1..].chars().next()?;
            let l = sel.and_then(|(a, b)| match m {
                '<' => Some(a),
                '>' => Some(b),
                _ => None,
            });
            (l, &s[1 + m.len_utf8()..])
        }
        &d @ (b'/' | b'?') => {
            let (b, mut i) = (s.as_bytes(), 1);
            while i < b.len() && b[i] != d {
                i += 1 + usize::from(b[i] == b'\\');
            }
            (None, s.get(i + 1..).unwrap_or(""))
        }
        b'\\' => (None, s.get(2..).unwrap_or("")),
        b'+' | b'-' => (Some(cur), s),
        _ => return None,
    };
    while let Some(sign) = rest.chars().next().filter(|c| matches!(c, '+' | '-')) {
        let n = dig(&rest[1..]);
        let by = if n == 0 {
            1
        } else {
            rest[1..=n].parse().unwrap_or(i32::MAX)
        };
        if let Some(l) = &mut line {
            *l = if sign == '+' {
                l.saturating_add(by)
            } else {
                l.saturating_sub(by)
            };
        }
        rest = &rest[1 + n..];
    }
    Some((line, rest))
}
pub fn join_command_lines(
    cmd: &str,
    cur: i32,
    last: i32,
    sel: Option<(i32, i32)>,
) -> Option<(i32, i32)> {
    let s = cmd.trim().trim_start_matches(':').trim_start();
    let res = |a: Option<i32>| a.map_or(last, |l| l.clamp(0, last.max(0)));
    let (range, rest) = if let Some(r) = s.strip_prefix('%') {
        (Some((0, last)), r)
    } else if let Some((a, r)) = parse_addr(s, cur, last, sel) {
        let sep = r.strip_prefix([',', ';']);
        match sep.and_then(|t| parse_addr(t, cur, last, sel)) {
            Some((b, r2)) => (Some((res(a), res(b))), r2),
            None => (Some((res(a), res(a))), sep.unwrap_or(r)),
        }
    } else {
        (None, s)
    };
    let rest = rest.trim_start();
    let n = rest.bytes().take_while(u8::is_ascii_alphabetic).count();
    if !matches!(&rest[..n], "j" | "jo" | "joi" | "join") {
        return None;
    }
    let a = rest[n..].strip_prefix('!').unwrap_or(&rest[n..]).trim();
    let cnt = (!a.is_empty()).then(|| a.parse::<i32>().unwrap_or(i32::MAX));
    let (f, l) = range.map_or((cur, cur), |(a, b)| (a.min(b), a.max(b)));
    let (f, l) = match cnt {
        Some(c) if a.bytes().all(|b| b.is_ascii_digit()) => (l, l.saturating_add(c.max(2) - 1)),
        Some(_) => (l, i32::MAX),
        None => (f, if f == l { f.saturating_add(1) } else { l }),
    };
    Some((f, l.saturating_add(1)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VimMode {
    Normal,
    Insert,
    Replace,
    Visual,
    VisualLine,
    VisualBlock,
    CommandLine,
}
impl VimMode {
    pub fn label(self) -> &'static str {
        [
            "NORMAL", "INSERT", "REPLACE", "VISUAL", "V-LINE", "V-BLOCK", "COMMAND",
        ][self as usize]
    }
}
fn mode_from_bar(bar: &str) -> VimMode {
    let b = bar.trim();
    match b
        .strip_prefix("--")
        .and_then(|s| s.strip_suffix("--"))
        .map(str::trim)
    {
        Some("INSERT") => VimMode::Insert,
        Some("REPLACE") => VimMode::Replace,
        Some("VISUAL") => VimMode::Visual,
        Some("VISUAL LINE") => VimMode::VisualLine,
        Some("VISUAL BLOCK") => VimMode::VisualBlock,
        Some(_) => VimMode::Normal,
        None if b.starts_with([':', '/', '?']) => VimMode::CommandLine,
        None => VimMode::Normal,
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VimStatus {
    pub mode: VimMode,
    pub command: String,
}
impl VimStatus {
    pub fn from_texts(bar: &str, cmd: &str) -> Self {
        let mode = mode_from_bar(bar);
        let c = if mode == VimMode::CommandLine {
            bar
        } else {
            cmd
        };
        Self {
            mode,
            command: c.trim().to_owned(),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileCommand {
    Write {
        path: Option<String>,
        quit: bool,
        force: bool,
    },
    SaveAs {
        path: Option<String>,
        force: bool,
    },
    Edit {
        path: Option<String>,
        force: bool,
    },
    WriteAll {
        quit: bool,
    },
    Quit {
        force: bool,
    },
    QuitAll {
        force: bool,
    },
}
pub fn parse_file_command(command: &str) -> Option<FileCommand> {
    let cmd = command.trim().trim_start_matches(':').trim_start();
    let (name, rest) = cmd.split_once(char::is_whitespace).unwrap_or((cmd, ""));
    let (name, force) = name.strip_suffix('!').map_or((name, false), |n| (n, true));
    let path = Some(rest.trim())
        .filter(|p| !p.is_empty())
        .map(str::to_owned);
    Some(match name {
        "w" | "write" => FileCommand::Write {
            path,
            quit: false,
            force,
        },
        "wq" | "x" | "xit" | "exit" => FileCommand::Write {
            path,
            quit: true,
            force,
        },
        "e" | "edit" => FileCommand::Edit { path, force },
        "sav" | "save" | "savea" | "saveas" => FileCommand::SaveAs { path, force },
        _ if path.is_some() => return None,
        "wa" | "wall" => FileCommand::WriteAll { quit: false },
        "wqa" | "wqall" | "xa" | "xall" => FileCommand::WriteAll { quit: true },
        "q" | "quit" | "clo" | "close" => FileCommand::Quit { force },
        "qa" | "qall" | "quita" | "quitall" => FileCommand::QuitAll { force },
        _ => return None,
    })
}
pub fn unsupported_file_name(name: &str) -> Option<&'static str> {
    if name.starts_with('!') {
        Some("Writing to a command (:w !cmd) is not supported")
    } else if name.starts_with(">>") {
        Some("Appending to a file (:w >> file) is not supported")
    } else if name.contains(['%', '#']) {
        Some("File names with % or # (the current or the alternate file) are not supported")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{FileCommand::*, VimMode::*, *};
    #[test]
    fn vim_parsers() {
        let st = [
            ("", "", Normal, ""),
            ("", "2d", Normal, "2d"),
            ("-- INSERT --", "", Insert, ""),
            ("-- REPLACE --", "", Replace, ""),
            ("-- VISUAL --", "", Visual, ""),
            ("-- VISUAL LINE --", "", VisualLine, ""),
            ("-- VISUAL BLOCK --", "", VisualBlock, ""),
            (":w", "", CommandLine, ":w"),
            ("/needle", "", CommandLine, "/needle"),
        ];
        for (b, c, m, t) in st {
            let s = VimStatus::from_texts(b, c);
            assert_eq!((s.mode, &*s.command), (m, t));
        }
        assert_eq!(VisualLine.label(), "V-LINE");
        let jl = [
            (":j", (4, 6)),
            ("join!", (4, 6)),
            (":j 3", (4, 7)),
            (":j3", (4, 7)),
            (":3j", (2, 4)),
            (":2,5j", (1, 5)),
            (":5,2j", (1, 5)),
            (":%j", (0, 10)),
            (":.,$j", (4, 10)),
            (":.,+2j", (4, 7)),
            (":'<,'>j", (2, 4)),
            (":'a,'bj", (9, 11)),
            (":/x/j", (9, 11)),
            (r":/a\/b/,$j", (9, 11)),
            (":$j", (9, 11)),
            (":j x", (4, i32::MAX)),
        ];
        for (c, w) in jl {
            assert_eq!(join_command_lines(c, 4, 9, Some((2, 3))), Some(w), "{c}");
        }
        for c in ":jumps|:w|:3|:s/a/b/|:Agent join".split('|') {
            assert_eq!(join_command_lines(c, 4, 9, Some((2, 3))), None);
        }
        let p = |s: &str| (!s.is_empty()).then(|| s.to_owned());
        let w = |s, q, f| Write {
            path: p(s),
            quit: q,
            force: f,
        };
        let e = |s, f| Edit {
            path: p(s),
            force: f,
        };
        let sv = |s, f| SaveAs {
            path: p(s),
            force: f,
        };
        let fc = [
            (":w", w("", false, false)),
            ("w", w("", false, false)),
            (":write!", w("", false, true)),
            (":w! a.tex", w("a.tex", false, true)),
            (":w other.tex", w("other.tex", false, false)),
            (":wq", w("", true, false)),
            (":wq b.tex", w("b.tex", true, false)),
            (":x!", w("", true, true)),
            (":x", w("", true, false)),
            (":wa", WriteAll { quit: false }),
            (":xa", WriteAll { quit: true }),
            (":q", Quit { force: false }),
            (":q!", Quit { force: true }),
            (":qa!", QuitAll { force: true }),
            (":quitall", QuitAll { force: false }),
            (":e main.tex", e("main.tex", false)),
            (":e", e("", false)),
            (":e!", e("", true)),
            (":edit! main.tex", e("main.tex", true)),
            (":sav b.tex", sv("b.tex", false)),
            (":saveas! ch/b.tex", sv("ch/b.tex", true)),
            (":savea b.tex", sv("b.tex", false)),
            (":sav", sv("", false)),
        ];
        for (c, want) in fc {
            assert_eq!(parse_file_command(c), Some(want), "{c}");
        }
        for b in ":wall x|:q x|:wn|:s/a/b/|:sa b.tex|:".split('|') {
            assert_eq!(parse_file_command(b), None);
        }
        for b in "!sudo tee %|>> notes.tex|>>notes.tex|%.bak|#|a#b.tex".split('|') {
            assert!(unsupported_file_name(b).is_some());
        }
        for ok in "b.tex|ch/b.tex|a!b.tex|a>b.tex".split('|') {
            assert_eq!(unsupported_file_name(ok), None);
        }
    }
}
