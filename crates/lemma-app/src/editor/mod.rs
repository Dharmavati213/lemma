//! Editor tabs: [`TexView`] on an open [`Document`](crate::document::Document), Vim, CSS, and [`TextPoint`].

pub mod align;
pub mod annotations;
pub mod completion;
pub mod editing;
pub mod envtools;
pub mod goto;
pub mod highlight;
pub mod hover;
pub mod keys;
pub mod math_preview;
pub mod pairs;
pub mod review_gutter;
pub mod review_overlay;
pub mod snippets;
pub mod spell;
pub mod tex_view;
pub mod typing;
pub mod vim;

pub use tex_view::TexView;
pub use vim::{Vim, VimMode, VimStatus};

use crate::document::DocRef;
use gtk::{gdk, prelude::*};
use lemma_config::EditorCfg;
use lemma_syntax::{Context, Token, TokenKind};
use sourceview5::prelude::*;
use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;

pub struct Editor {
    doc: DocRef,
    buffer: sourceview5::Buffer,
    view: TexView,
    scroller: gtk::ScrolledWindow,
    vim: RefCell<Option<Vim>>,
    extra_menu: gio::Menu,
    closed: Cell<bool>,
}

#[rustfmt::skip]
impl Editor {
    pub fn new(doc: &DocRef, cfg: &EditorCfg) -> Option<Rc<Self>> {
        let (buffer, view) = (doc.buffer()?, TexView::new(doc, cfg)?);
        let scroller = gtk::ScrolledWindow::builder().child(&view).hexpand(true).vexpand(true).build();
        review_gutter::attach(&view);
        let extra_menu = gio::Menu::new();
        view.set_extra_menu(Some(&extra_menu));
        Some(Rc::new_cyclic(|w: &std::rc::Weak<Editor>| {
            let w = w.clone();
            keys::install(&view, &scroller, move || w.upgrade().and_then(|e| e.vim_status()).map(|s| s.mode));
            Self { doc: doc.clone(), buffer, view, scroller, vim: RefCell::new(None), extra_menu, closed: Cell::new(false) }
        }))
    }
    pub fn extra_menu(&self) -> &gio::Menu { &self.extra_menu }
    pub fn document(&self) -> &DocRef { &self.doc }
    pub fn view(&self) -> &TexView { &self.view }
    pub fn buffer(&self) -> &sourceview5::Buffer { &self.buffer }
    pub fn widget(&self) -> &gtk::ScrolledWindow { &self.scroller }
    pub fn set_style_scheme(&self, s: Option<&sourceview5::StyleScheme>) { self.buffer.set_style_scheme(s); }
    pub fn cursor_offset(&self) -> usize { self.doc.byte_offset(&self.buffer.iter_at_mark(&self.buffer.get_insert())) }
    pub fn vim(&self) -> Option<sourceview5::VimIMContext> { self.vim.borrow().as_ref().map(|v| v.im().clone()) }
    pub fn vim_status(&self) -> Option<VimStatus> { self.vim.borrow().as_ref().map(Vim::status) }
    pub fn vim_blocks_key(&self, k: gdk::Key, s: gdk::ModifierType) -> bool { self.vim.borrow().as_ref().is_some_and(|v| v.blocks_key(k, s)) }
    pub fn disable_vim(&self) { if let Some(v) = self.vim.take() { v.detach(); } }
    pub(crate) fn tab_closed(&self) { self.closed.set(true); }
    pub fn enable_vim(&self) -> Option<sourceview5::VimIMContext> {
        if self.vim.borrow().is_some() { return None; }
        let v = Vim::attach(&self.view);
        let im = v.im().clone();
        self.vim.replace(Some(v));
        Some(im)
    }
    pub fn after_first_frame(self: &Rc<Self>, f: impl FnOnce(&Rc<Editor>) + 'static) {
        let (w, f) = (Rc::downgrade(self), Cell::new(Some(f)));
        let run: Rc<dyn Fn()> = Rc::new(move || { if let (Some(ed), Some(f)) = (w.upgrade(), f.take()) { f(&ed); } });
        if self.view.is_mapped() { return run_after_paint(self.view.upcast_ref(), run); }
        let slot: Rc<Cell<Option<glib::SignalHandlerId>>> = Rc::default();
        let h = slot.clone();
        slot.set(Some(self.view.connect_map(move |v| {
            if let Some(id) = h.take() { v.disconnect(id); }
            run_after_paint(v.upcast_ref(), run.clone());
        })));
    }
    pub fn cursor_position(&self) -> (u32, u32) {
        let it = self.buffer.iter_at_mark(&self.buffer.get_insert());
        (u32::try_from(it.line()).unwrap_or(0) + 1, self.view.visual_column(&it) + 1)
    }
    pub fn place_cursor_at(&self, off: usize) -> bool {
        let Some(it) = self.iter_near(off) else { return false };
        self.buffer.place_cursor(&it);
        true
    }
    pub fn iter_near(&self, offset: usize) -> Option<gtk::TextIter> {
        let mut o = offset.min(self.doc.line_index().text_len());
        loop {
            if let Some(it) = self.doc.iter_at_byte(o) { return Some(it); }
            if o == 0 || self.doc.buffer().is_none() { return None; }
            o -= 1;
        }
    }
    pub fn offset_at_point(&self, x: f64, y: f64) -> Option<usize> {
        let (bx, by) = self.view.window_to_buffer_coords(gtk::TextWindowType::Widget, x as i32, y as i32);
        let (it, _) = self.view.iter_at_position(bx, by)?;
        if it.ends_line() { return None; }
        let r = self.view.iter_location(&it);
        (bx >= r.x() && bx < r.x() + r.width().max(1) && by >= r.y() && by < r.y() + r.height().max(1))
            .then(|| self.doc.byte_offset(&it))
    }
    pub fn range_rect(&self, range: Range<usize>, at: usize) -> Option<gdk::Rectangle> {
        let v = &self.view;
        let ai = self.iter_near(at)?;
        let ar = v.iter_location(&ai);
        let (mut ls, mut le) = (ai, ai);
        if !v.starts_display_line(&ls) { v.backward_display_line_start(&mut ls); }
        if !le.ends_line() { v.forward_display_line_end(&mut le); }
        let (s, e) = (self.iter_near(range.start)?.max(ls), self.iter_near(range.end)?.min(le));
        let (x0, x1) = if e > s { (v.iter_location(&s).x(), v.iter_location(&e).x()) } else { (ar.x(), ar.x() + ar.width()) };
        let (wx, wy) = v.buffer_to_window_coords(gtk::TextWindowType::Widget, x0, ar.y());
        Some(gdk::Rectangle::new(wx, wy, (x1 - x0).max(1), ar.height().max(1)))
    }
    fn release_view(&self) {
        if self.view.parent().is_some() { self.scroller.set_child(None::<&gtk::Widget>); }
        let mut c = self.view.first_child();
        while let Some(w) = c {
            if w.is::<gtk::Popover>() && w.css_classes().iter().any(|k| k.starts_with("lemma-")) {
                tracing::debug!("a closed tab's view still has {}", w.type_().name());
                return;
            }
            c = w.next_sibling();
        }
        unsafe { self.view.run_dispose() };
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        self.disable_vim();
        if self.closed.get() {
            self.release_view();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    Pointer,
    Keyboard,
}

#[derive(Clone)]
pub struct TextPoint {
    pub document: DocRef,
    pub offset: usize,
    pub line: u32,
    pub column: usize,
    pub line_text: String,
    pub context: Context,
    pub token: Option<Token>,
}

impl std::fmt::Debug for TextPoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TextPoint")
            .field("path", &self.document.path())
            .field("offset", &self.offset)
            .field("line", &self.line)
            .field("column", &self.column)
            .field("context", &self.context)
            .field("token", &self.token)
            .finish()
    }
}

#[rustfmt::skip]
impl TextPoint {
    pub fn new(doc: &DocRef, offset: usize) -> Option<Self> {
        let (line, col) = {
            let idx = doc.line_index();
            if offset > idx.text_len() { return None; }
            let (l, c) = idx.position(offset);
            (l, c as usize)
        };
        let line_text = doc.line_text(line)?;
        if !line_text.is_char_boundary(col.min(line_text.len())) { return None; }
        let (context, token) = match doc.line_states.borrow().as_ref() {
            Some(st) => {
                let c = col as u32;
                let mut toks = Vec::new();
                st.tokens(line, &line_text, &mut toks);
                let tok = toks.iter().find(|t| t.start <= c && c < t.end).or_else(|| toks.last().filter(|t| t.end <= c)).copied();
                (st.context_at(line, &line_text, c), tok)
            }
            None => (Context::Text, None),
        };
        Some(Self { context, document: doc.clone(), offset, line, column: col, line_text, token })
    }
    pub fn line_start(&self) -> usize { self.offset - self.column }
    pub fn token_kind(&self) -> Option<TokenKind> { self.token.map(|t| t.kind) }
    pub fn token_range(&self) -> Option<Range<usize>> {
        let (t, b) = (self.token?, self.line_start());
        Some(b + t.start as usize..b + t.end as usize)
    }
    pub fn item(&self) -> Option<(Range<usize>, &str)> {
        let t = self.token?;
        if !matches!(t.kind, TokenKind::RefArg | TokenKind::LabelArg | TokenKind::CiteArg | TokenKind::FileArg | TokenKind::PackageArg) {
            return None;
        }
        let (t0, t1, txt) = (t.start as usize, t.end as usize, &self.line_text);
        let c = self.column.clamp(t0, t1);
        let s0 = txt[t0..c].rfind(',').map_or(t0, |i| t0 + i + 1);
        let e0 = txt[c..t1].find(',').map_or(t1, |i| c + i);
        let raw = &txt[s0..e0];
        let (lead, name) = (raw.len() - raw.trim_start().len(), raw.trim());
        let (s, e) = (s0 + lead, s0 + lead + name.len());
        if name.is_empty() || self.column < s || self.column >= e.max(s + 1) { return None; }
        let b = self.line_start();
        Some((b + s..b + e, name))
    }
    pub fn control_word(&self) -> Option<(Range<usize>, &str)> {
        let bs = self.line_text.as_bytes();
        let ok = |b: u8| b.is_ascii_alphabetic() || b == b'@';
        let start = match *bs.get(self.column)? {
            b'\\' => self.column,
            b if ok(b) => {
                let mut i = self.column;
                while i > 0 && ok(bs[i - 1]) { i -= 1; }
                i.checked_sub(1).filter(|&b| bs[b] == b'\\')?
            }
            _ => return None,
        };
        if bs[..=start].iter().rev().take_while(|&&b| b == b'\\').count() % 2 == 0 { return None; }
        let mut end = start + 1;
        while end < bs.len() && ok(bs[end]) { end += 1; }
        (end > start + 1).then(|| { let b = self.line_start(); (b + start..b + end, &self.line_text[start + 1..end]) })
    }
    pub fn anchor(&self) -> Range<usize> {
        if let Some((r, _)) = self.item().or_else(|| self.control_word()) { return r; }
        if let Some(r) = self.token_range() { return r; }
        let n = self.line_text[self.column.min(self.line_text.len())..].chars().next().map_or(0, char::len_utf8);
        self.offset..self.offset + n
    }
}

#[rustfmt::skip]
fn run_after_paint(w: &gtk::Widget, run: Rc<dyn Fn()>) {
    let Some(clk) = w.frame_clock() else { glib::idle_add_local_once(move || run()); return; };
    let slot: Rc<Cell<Option<glib::SignalHandlerId>>> = Rc::default();
    let (h, c) = (slot.clone(), clk.clone());
    slot.set(Some(clk.connect_after_paint(move |_| {
        if let Some(id) = h.take() { c.disconnect(id); }
        let r = run.clone();
        glib::idle_add_local_once(move || r());
    })));
    w.queue_draw();
}

#[rustfmt::skip]
pub(crate) fn rgba_luminance(c: &gdk::RGBA) -> f32 { 0.2126 * c.red() + 0.7152 * c.green() + 0.0722 * c.blue() }
#[rustfmt::skip]
pub(crate) fn rgba_u8(r: u8, g: u8, b: u8, a: f32) -> gdk::RGBA { gdk::RGBA::new(f32::from(r) / 255.0, f32::from(g) / 255.0, f32::from(b) / 255.0, a) }
#[rustfmt::skip]
pub(crate) fn buffer_is_dark(buf: &sourceview5::Buffer) -> bool {
    let bg = buf.style_scheme().and_then(|s| s.style("text")).filter(|s| s.is_background_set())
        .and_then(|s| s.background()).and_then(|c| gdk::RGBA::parse(c.as_str()).ok());
    bg.map_or_else(|| adw::StyleManager::default().is_dark(), |c| rgba_luminance(&c) < 0.5)
}
pub(crate) use lemma_core::ends_with_unescaped_backslash;
#[rustfmt::skip]
pub(crate) fn indent_of(line: &str) -> &str { &line[..line.len() - line.trim_start_matches([' ', '\t']).len()] }
#[rustfmt::skip]
pub(crate) fn clamp_rect_to_view(r: gdk::Rectangle, w: i32, h: i32) -> gdk::Rectangle {
    let (x, y) = (r.x().clamp(0, (w - 1).max(0)), r.y().clamp(0, (h - 1).max(0)));
    gdk::Rectangle::new(x, y, r.width().min(w - x).max(1), r.height().min(h - y).max(1))
}

#[rustfmt::skip]
pub fn remove_tag_everywhere(buf: &impl IsA<gtk::TextBuffer>, tag: &gtk::TextTag) {
    let b = buf.as_ref();
    let (mut rs, mut it) = (Vec::new(), b.start_iter());
    while it.starts_tag(Some(tag)) || it.forward_to_tag_toggle(Some(tag)) {
        let s = it.offset();
        it.forward_to_tag_toggle(Some(tag));
        rs.push((s, it.offset()));
        if it.is_end() { break; }
    }
    for (s, e) in rs { b.remove_tag(tag, &b.iter_at_offset(s), &b.iter_at_offset(e)); }
}

#[rustfmt::skip]
pub fn remove_spacing_tag(buf: &impl IsA<gtk::TextBuffer>, tag: &gtk::TextTag) {
    remove_tag_everywhere(buf, tag);
    tag.set_property("pixels-above-lines-set", false);
    tag.set_property("pixels-below-lines-set", false);
    buf.as_ref().tag_table().remove(tag);
}

#[rustfmt::skip]
pub fn style_scheme(cfg: &EditorCfg, dark: bool) -> Option<sourceview5::StyleScheme> {
    let m = sourceview5::StyleSchemeManager::default();
    let (w, fb) = if dark { (cfg.scheme_dark.as_str(), "Adwaita-dark") } else { (cfg.scheme_light.as_str(), "Adwaita") };
    m.scheme(w).or_else(|| { tracing::warn!("style scheme {w:?} is not installed; using {fb}"); m.scheme(fb) })
}

#[rustfmt::skip]
pub fn guard_input_methods() {
    thread_local! { static GUARDED: Cell<bool> = const { Cell::new(false) }; }
    if !cfg!(windows) || GUARDED.replace(true) { return; }
    let guard = |wins: &gio::ListModel, r: Range<u32>| {
        for at in r {
            if let Some(w) = wins.item(at).and_downcast::<gtk::Window>() {
                type FocusGuard = Rc<RefCell<Option<(glib::WeakRef<gtk::Widget>, glib::SignalHandlerId)>>>;
                let g: FocusGuard = Rc::default();
                let follow = move |w: &gtk::Window| {
                    if let Some((o, id)) = g.take() && let Some(o) = o.upgrade() { o.disconnect(id); }
                    let Some(f) = GtkWindowExt::focus(w).filter(|f| f.is::<gtk::Text>() || f.is::<gtk::TextView>()) else { return };
                    let id = f.connect_unrealize(|w| {
                        let cs = w.observe_controllers();
                        for i in 0..cs.n_items() {
                            if let Some(m) = cs.item(i).and_downcast::<gtk::EventControllerKey>().and_then(|k| k.im_context()).filter(|m| m.is::<gtk::IMMulticontext>()) {
                                m.focus_out();
                            }
                        }
                    });
                    g.replace(Some((f.downgrade(), id)));
                };
                follow(&w);
                w.connect_focus_widget_notify(follow);
            }
        }
    };
    let wins = gtk::Window::toplevels();
    guard(&wins, 0..wins.n_items());
    wins.connect_items_changed(move |w, p, _, a| guard(w, p..p + a));
}

#[rustfmt::skip]
pub fn install_css(display: &gdk::Display, cfg: &EditorCfg) {
    thread_local! { static PROV: RefCell<Option<(gdk::Display, gtk::CssProvider)>> = const { RefCell::new(None) }; }
    let css = format!("{}\n{SHELL_CSS}", font_css(&cfg.font));
    if PROV.with_borrow(|p| matches!(p, Some((d, pr)) if d == display && { pr.load_from_string(&css); true })) { return; }
    let pr = gtk::CssProvider::new();
    pr.load_from_string(&css);
    gtk::style_context_add_provider_for_display(display, &pr, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    PROV.with_borrow_mut(|p| *p = Some((display.clone(), pr)));
}

const SHELL_CSS: &str = "\
.lemma-statusbar { padding: 3px 10px; min-height: 22px; font-size: 0.86em; border-top: 1px solid var(--border-color); }
.lemma-statusbar .mode { font-weight: bold; padding: 0 6px; border-radius: 4px; background-color: color-mix(in srgb, var(--accent-bg-color) 18%, transparent); }
.lemma-statusbar .mode.insert { background-color: color-mix(in srgb, var(--success-color) 25%, transparent); }
.lemma-statusbar .mode.visual { background-color: color-mix(in srgb, var(--warning-color) 25%, transparent); }
.lemma-statusbar .lemma-status-clickable { padding: 1px 5px; border-radius: 4px; transition: background-color 120ms ease; }
.lemma-statusbar .lemma-status-clickable:hover { background-color: color-mix(in srgb, var(--window-fg-color) 8%, transparent); }
.lemma-sidebar .lemma-sidebar-switcher { margin: 6px 8px; }
popover.lemma-hover > contents, popover.lemma-change-env > contents { padding: 10px 12px; }
.lemma-hover-text { line-height: 1.4; }
.lemma-math-live { border-left: 3px solid color-mix(in srgb, var(--accent-bg-color) 65%, transparent); }
.lemma-math-live.has-error { border-left-color: var(--warning-color); }
.lemma-math-live-picture { transition: opacity 140ms ease; }
.lemma-pair-peek { padding: 3px 9px; border-radius: 6px; font-size: 0.85em; box-shadow: 0 1px 4px rgba(0, 0, 0, 0.14); }
.lemma-pair-peek:not(.osd) { background-color: color-mix(in srgb, var(--card-bg-color) 94%, var(--window-bg-color)); color: var(--window-fg-color); border: 1px solid var(--border-color); }";

#[rustfmt::skip]
fn font_css(font: &str) -> String {
    let d = pango::FontDescription::from_string(font);
    let raw = d.family().map(|f| f.to_string()).filter(|f| !f.is_empty()).unwrap_or_else(|| "monospace".into());
    let fams: Vec<_> = raw.split(',').map(str::trim).filter(|f| !f.is_empty()).map(|f| format!("\"{}\"", f.replace(['"', '\\'], ""))).collect();
    let sz = if d.size() > 0 { format!("{}{}", f64::from(d.size()) / f64::from(pango::SCALE), if d.is_size_absolute() { "px" } else { "pt" }) } else { "11pt".into() };
    let wt = match d.weight() {
        pango::Weight::Thin => 100, pango::Weight::Ultralight => 200, pango::Weight::Light | pango::Weight::Semilight => 300,
        pango::Weight::Medium => 500, pango::Weight::Semibold => 600, pango::Weight::Bold => 700,
        pango::Weight::Ultrabold => 800, pango::Weight::Heavy | pango::Weight::Ultraheavy => 900, _ => 400,
    };
    let st = match d.style() { pango::Style::Italic => "italic", pango::Style::Oblique => "oblique", _ => "normal" };
    format!("textview.lemma-editor {{ font-family: {}; font-size: {sz}; font-weight: {wt}; font-style: {st}; }}", fams.join(", "))
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::{clamp_rect_to_view, ends_with_unescaped_backslash, font_css, indent_of, rgba_luminance, rgba_u8};
    use gtk::gdk;
    #[test]
    fn shared_editor_helpers() {
        assert!((rgba_luminance(&rgba_u8(0, 0, 0, 1.0)) - 0.0).abs() < 1e-6);
        let w = rgba_u8(255, 255, 255, 0.5);
        assert!((rgba_luminance(&w) - 1.0).abs() < 1e-5 && (w.alpha() - 0.5).abs() < 1e-6);
        for (s, e) in [("", false), ("\\", true), ("\\\\", false), ("abc\\\\\\", true)] { assert_eq!(ends_with_unescaped_backslash(s), e); }
        assert_eq!((indent_of("  \t\\item"), indent_of("text")), ("  \t", ""));
        let r = gdk::Rectangle::new;
        for (a, w, h, e) in [(r(-10, 595, 50, 20), 800, 600, r(0, 595, 50, 5)), (r(900, 700, 30, 18), 800, 600, r(799, 599, 1, 1)), (r(10, 20, 30, 18), 0, 0, r(0, 0, 1, 1))] {
            assert_eq!(clamp_rect_to_view(a, w, h), e);
        }
    }
    #[test]
    fn font_descriptions_become_css() {
        assert_eq!(font_css("Monospace 11"), "textview.lemma-editor { font-family: \"Monospace\"; font-size: 11pt; font-weight: 400; font-style: normal; }");
        let c = font_css("Fira Code, Monospace Bold Italic 12.5");
        for n in ["font-family: \"Fira Code\", \"Monospace\";", "font-size: 12.5pt;", "font-weight: 700;", "font-style: italic;"] { assert!(c.contains(n), "{c}"); }
        let e = font_css("");
        assert!(e.contains("font-family: \"monospace\";") && e.contains("font-size: 11pt;"));
    }
}
