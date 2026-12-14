//! PDF preview pane modules and shared GTK/CSS helpers.

macro_rules! pack {
    ($b:expr, $($c:expr),+ $(,)?) => {{ let b = &$b; $(b.append(&$c);)+ }};
}
macro_rules! build {
    ($ty:ty; $($m:ident : $v:expr),* $(,)?) => { <$ty>::builder()$(.$m($v))*.build() };
}
macro_rules! set {
    ($w:expr => $($m:ident($($a:expr),*)),+ $(,)?) => {{ let w = &$w; $(w.$m($($a),*);)+ }};
}
macro_rules! methods {
    ($($(#[$m:meta])* $vis:vis fn $n:ident $(<$($g:ident $(: $lt:lifetime)?),*>)? ($($p:tt)*) $(-> $rt:ty)? = $b:expr;)*) => {
        $($(#[$m])* $vis fn $n $(<$($g $(: $lt)?),*>)? ($($p)*) $(-> $rt)? { $b })*
    };
}

pub mod detach;
mod geometry;
pub mod links;
pub mod page_picture;
pub mod pdf_controller;
pub mod pdf_view;
pub mod portal;
pub mod search;
pub mod selection;
pub mod sidebar;
pub mod tabs;
mod texture_cache;

use crate::references::annotations::HighlightColor;
use crate::ui::{icon_button, install_css_once};
use crate::window::WindowState;
use adw::prelude::*;
use gtk::{gdk, glib, graphene};
use std::rc::Weak;
use std::time::Duration;

const PDF_CSS: &str = "\
pdfview.lemma-pdf-view{background-color:color-mix(in srgb,var(--window-bg-color) 86%,black);}@media (prefers-color-scheme: dark){pdfview.lemma-pdf-view{background-color:color-mix(in srgb,var(--window-bg-color) 62%,black);}}pdfview.lemma-pdf-view.dark-pages{background-color:#161618;}
.lemma-pdf-toolbar{padding:3px 6px;border-bottom:1px solid var(--border-color);background-color:var(--window-bg-color);}.lemma-pdf-toolbar entry{min-height:26px;min-width:0;padding:0 4px;}.lemma-pdf-toolbar button,.lemma-pdf-content searchbar button{min-height:26px;min-width:26px;padding:2px;}.lemma-pdf-toolbar .zoom-label{min-width:3.2em;}.lemma-pdf-toolbar menubutton.lemma-pdf-zoom-menu>button{min-width:0;padding:2px 3px;}
.lemma-pdf-sync{margin:10px;opacity:.6;transition:opacity 150ms ease;}.lemma-pdf-sync:hover,.lemma-pdf-sync:focus-within{opacity:.96;}.lemma-pdf-sync button{min-height:24px;min-width:0;padding:2px 9px;font-size:.82em;font-weight:500;}.lemma-pdf-sync button image{-gtk-icon-size:12px;}
progressbar.lemma-pdf-build-progress,progressbar.lemma-pdf-build-progress>trough,progressbar.lemma-pdf-build-progress>trough>progress{min-height:2px;}progressbar.lemma-pdf-build-progress>trough{border-radius:0;background:transparent;}.lemma-pdf-content searchbar>revealer>box{padding:4px 6px;}.lemma-pdf-content searchbar entry{min-height:26px;}.lemma-pdf-search-count{min-width:4.5em;}
popover.lemma-pdf-link-preview>contents,popover.lemma-pdf-context-menu>contents{padding:6px;}popover.lemma-pdf-link-preview pagepicture{border-radius:4px;}popover.lemma-pdf-link-preview pagepicture.dark-pages{box-shadow:0 0 0 1px alpha(white,.12);}popover.lemma-pdf-link-preview .lemma-pdf-link-footer{margin-top:4px;}popover.lemma-pdf-link-preview .lemma-pdf-link-caption{margin-top:0;}popover.lemma-pdf-link-preview button.lemma-pdf-link-action,.lemma-portal-card-header button{min-height:22px;min-width:22px;padding:2px;}
.lemma-portal{background-color:var(--window-bg-color);border-bottom:1px solid var(--border-color);}.lemma-portal-header{padding:2px 6px;min-height:26px;}.lemma-portal-toggle{min-height:22px;padding:1px 6px;font-size:.85em;font-weight:600;}.lemma-portal-clear{min-height:22px;padding:1px 8px;font-size:.82em;}.lemma-portal-cards{padding:4px 8px 8px 8px;}
.lemma-portal-card{border:1px solid var(--border-color);border-radius:8px;background-color:var(--card-bg-color);padding:4px 6px 6px 6px;transition:box-shadow 200ms ease,border-color 200ms ease;}.lemma-portal-card.attention{border-color:var(--accent-color);box-shadow:0 0 0 2px color-mix(in srgb,var(--accent-color) 35%,transparent);}.lemma-portal-card-header{margin-bottom:4px;}.lemma-portal-card-title{font-weight:600;font-size:.86em;}.lemma-portal-card-page{margin-left:2px;margin-right:4px;}
.lemma-portal-crop-frame{border-radius:4px;background-color:white;border:1px solid alpha(black,.08);padding:2px;}.lemma-portal.dark-pages .lemma-portal-crop-frame{background-color:#1c1c1e;border:1px solid alpha(white,.12);}.lemma-portal-card pagepicture{border-radius:3px;}
.lemma-pdf-context-box{min-width:190px;}.lemma-pdf-context-item{padding:4px 10px;min-height:28px;border-radius:6px;font-weight:normal;}.lemma-pdf-context-swatch-row{padding:4px 10px;}.lemma-pdf-swatch{min-width:20px;min-height:20px;padding:0;border-radius:999px;border:1px solid color-mix(in srgb,currentColor 25%,transparent);}.lemma-pdf-swatch-yellow{background-color:rgba(250,217,64,.88);}.lemma-pdf-swatch-green{background-color:rgba(92,209,115,.88);}.lemma-pdf-swatch-blue{background-color:rgba(89,166,250,.88);}.lemma-pdf-swatch-pink{background-color:rgba(245,122,173,.88);}.lemma-pdf-swatch:checked{box-shadow:0 0 0 2px var(--accent-bg-color);}
.lemma-pdf-tabs{min-height:30px;padding:2px 4px 0 4px;border-bottom:1px solid var(--border-color);background-color:var(--window-bg-color);}.lemma-pdf-tabs-list{padding:0;}.lemma-pdf-tab{min-height:28px;border-radius:6px 6px 0 0;border-bottom:2px solid transparent;padding:0 2px;transition:background-color 120ms ease,border-color 120ms ease;}.lemma-pdf-tab:hover{background-color:alpha(currentColor,.06);}.lemma-pdf-tab.active{background-color:color-mix(in srgb,var(--accent-bg-color) 14%,var(--window-bg-color));border-bottom-color:var(--accent-color);}.lemma-pdf-tab.active .lemma-pdf-tab-title{font-weight:600;}
.lemma-pdf-tab-main{min-height:24px;min-width:0;padding:0 6px;font-size:.85em;}.lemma-pdf-tab-main:hover,.lemma-pdf-tab-main:active{background:none;}.lemma-pdf-tab-icon{opacity:.78;}.lemma-pdf-tab-dot{min-width:6px;min-height:6px;border-radius:999px;background-color:var(--accent-color);margin-left:2px;}.lemma-pdf-tab-close{min-height:20px;min-width:20px;padding:2px;border-radius:999px;opacity:.65;}.lemma-pdf-tab-close:hover{opacity:1;}.lemma-pdf-tabs-add{min-height:24px;min-width:24px;padding:2px;margin-left:2px;margin-bottom:2px;}
.lemma-pdf-strip{background-color:var(--sidebar-bg-color);}.lemma-pdf-strip .lemma-pdf-strip-switcher{margin:6px 8px;}.lemma-pdf-strip .lemma-pdf-strip-switcher button{min-width:24px;padding-left:4px;padding-right:4px;}.lemma-pdf-strip listview{background:none;}
.lemma-pdf-thumbs>row{padding:6px 12px 4px 12px;border-radius:6px;margin:0 4px;}.lemma-pdf-thumbs>row:selected{background:none;}.lemma-pdf-thumbs>row:hover{background-color:alpha(currentColor,.05);}.lemma-pdf-thumbs pagepicture{box-shadow:0 1px 3px alpha(black,.28);}.lemma-pdf-thumbs pagepicture.dark-pages{box-shadow:0 0 0 1px alpha(white,.12),0 1px 3px alpha(black,.28);}.lemma-pdf-thumbs>row:selected pagepicture,.lemma-pdf-thumbs>row:selected pagepicture.dark-pages{box-shadow:0 0 0 2px var(--accent-color),0 1px 3px alpha(black,.28);}.lemma-pdf-thumbs .lemma-thumb-label{margin-top:5px;padding:0 7px;border-radius:4px;}.lemma-pdf-thumbs>row:selected .lemma-thumb-label{background-color:var(--accent-bg-color);color:var(--accent-fg-color);}
.lemma-pdf-bookmarks.navigation-sidebar>row{margin:0 4px;padding:0 6px;min-height:30px;}.lemma-pdf-bookmarks .lemma-bookmark-page{margin-left:6px;}.lemma-pdf-index-search{margin:0 8px 6px 8px;}.lemma-pdf-index.navigation-sidebar>row{margin:0 4px 2px 4px;padding:5px 6px;border-radius:6px;}.lemma-index-kind{padding:1px 5px;border-radius:4px;font-size:.78em;font-weight:700;background-color:color-mix(in srgb,var(--accent-color) 16%,transparent);color:var(--accent-color);}.lemma-index-title{font-weight:500;}.lemma-index-page{margin-left:4px;}
.lemma-index-pin,.lemma-note-delete{min-height:22px;min-width:22px;padding:2px;opacity:.65;}.lemma-pdf-index>row:hover .lemma-index-pin,.lemma-index-pin:hover,.lemma-index-pin:focus,.lemma-pdf-notes>row:hover .lemma-note-delete,.lemma-note-delete:hover,.lemma-note-delete:focus{opacity:1;}.lemma-index-snippet{font-size:.85em;}.lemma-pdf-notes.navigation-sidebar>row{margin:0 4px 4px 4px;padding:6px 8px;border-radius:6px;}.lemma-note-swatch{min-width:4px;border-radius:2px;margin:2px 0;}.lemma-note-quote{font-size:.9em;}.lemma-note-body{font-weight:600;font-style:italic;}";

methods! {
    pub(super) fn install_pdf_css() = install_css_once("pdf", PDF_CSS);
    pub(super) fn with<T>(o: Option<T>, f: impl FnOnce(T)) = if let Some(v) = o { f(v); };
    pub(super) fn surface_scale(w: &impl WidgetExt) -> f64 = w.native().and_then(|n| n.surface()).map_or(1.0, |s| s.scale());
    pub(super) fn toggle_class(w: &impl WidgetExt, c: &str, on: bool) = if on { w.add_css_class(c) } else { w.remove_css_class(c) };
    pub(super) fn stop_id(slot: &mut Option<glib::SourceId>) = with(slot.take(), glib::SourceId::remove);
    pub(super) fn set_a11y(w: &impl AccessibleExt, l: &str) = w.update_property(&[gtk::accessible::Property::Label(l)]);
    pub(super) fn rgba(r: f32, g: f32, b: f32, a: f32) -> gdk::RGBA = gdk::RGBA::new(r, g, b, a);
    pub(super) fn hbox(sp: i32, cls: &[&str]) -> gtk::Box = { let b = gtk::Box::new(gtk::Orientation::Horizontal, sp); b.set_css_classes(cls); b };
    pub(super) fn vbox(sp: i32, cls: &[&str]) -> gtk::Box = { let b = gtk::Box::new(gtk::Orientation::Vertical, sp); b.set_css_classes(cls); b };
    pub(super) fn lbl(text: &str, cls: &[&str]) -> gtk::Label = { let l = gtk::Label::new(Some(text)); l.set_css_classes(cls); l };
    pub(super) fn ellip_lbl(text: &str, cls: &[&str]) -> gtk::Label = {
        let l = lbl(text, cls);
        set! { l => set_xalign(0.0), set_hexpand(true), set_ellipsize(pango::EllipsizeMode::End) };
        l
    };
    pub(super) fn flat_btn(icon: &str, tip: &str, a11y: &str, cls: &[&str]) -> gtk::Button = {
        let b = icon_button(icon, tip, cls);
        b.set_valign(gtk::Align::Center);
        set_a11y(&b, a11y);
        b
    };
    pub(super) fn act_btn(icon: &str, tip: &str, act: &str) -> gtk::Button = {
        let b = flat_btn(icon, tip, tip.split(" (").next().unwrap_or(tip), &["flat"]);
        set! { b => set_action_name(Some(act)), set_focus_on_click(false) };
        b
    };
    pub(super) fn spinner(sz: i32) -> adw::Spinner = { let s = adw::Spinner::new(); s.set_size_request(sz, sz); s };
    pub(super) fn hscroller(child: &impl IsA<gtk::Widget>, cls: &str) -> gtk::ScrolledWindow = {
        let s = gtk::ScrolledWindow::new();
        set! { s => set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Never), set_propagate_natural_height(true), set_child(Some(child)), add_css_class(cls) };
        s
    };
    pub(super) fn dialog_parent(w: &impl WidgetExt, fallback: &adw::ApplicationWindow) -> gtk::Widget =
        w.root().map_or_else(|| fallback.clone().upcast(), |r| r.upcast());
    pub(super) fn show_pane(s: &WindowState) = if detach::is_detached(s) { detach::present(s); } else { s.pdf_pane.set_visible(true); };
    pub(super) fn send_cmd(state: &Weak<WindowState>, cmd: lemma_pdf::PdfCmd) =
        if let Some(s) = state.upgrade() && let Some(p) = s.pdf.get() { p.send(cmd); };
    pub(super) fn copy_text(fallback: Option<&impl WidgetExt>, text: &str) =
        if let Some(d) = gdk::Display::default() { d.clipboard().set_text(text); }
        else if let Some(w) = fallback { w.clipboard().set_text(text); };
    pub(super) fn add_shortcut(c: &gtk::ShortcutController, trig: &str, f: impl Fn(&gtk::Widget) -> glib::Propagation + 'static) =
        c.add_shortcut(gtk::Shortcut::new(gtk::ShortcutTrigger::parse_string(trig), Some(gtk::CallbackAction::new(move |w, _| f(w)))));
    pub(super) fn fade_alpha(el: Duration, hold: Duration, total: Duration) -> f32 = if el <= hold { 1.0 } else {
        let u = 1.0 - ((el - hold).as_secs_f32() / (total - hold).as_secs_f32()).clamp(0.0, 1.0);
        u * u
    };
    pub(super) fn swatch_css_class(c: HighlightColor) -> &'static str = match c {
        HighlightColor::Yellow => "lemma-pdf-swatch-yellow",
        HighlightColor::Green => "lemma-pdf-swatch-green",
        HighlightColor::Blue => "lemma-pdf-swatch-blue",
        HighlightColor::Pink => "lemma-pdf-swatch-pink",
    };
    pub(super) fn truncate_ellipsis(text: &str, max: usize) -> String = if text.chars().count() <= max { text.to_string() } else {
        format!("{}…", text.chars().take(max.saturating_sub(1)).collect::<String>())
    };
    pub(super) fn status_page(icon: Option<&str>, title: &str, desc: Option<&str>, child: Option<&impl IsA<gtk::Widget>>) -> adw::StatusPage = {
        let p = adw::StatusPage::new();
        set! { p => set_title(title), add_css_class("compact") };
        with(icon, |i| p.set_icon_name(Some(i)));
        with(desc, |d| p.set_description(Some(d)));
        with(child, |c| p.set_child(Some(c)));
        p
    };
    pub(super) fn alert(
        heading: &str, body: Option<&str>, extra: Option<&impl IsA<gtk::Widget>>,
        responses: &[(&str, &str)], default: &str, suggested: &str, destructive: Option<&str>,
    ) -> adw::AlertDialog = {
        let d = adw::AlertDialog::new(Some(heading), body);
        set! { d => set_close_response("cancel"), set_default_response(Some(default)), add_responses(responses), set_response_appearance(suggested, adw::ResponseAppearance::Suggested) };
        with(destructive, |id| d.set_response_appearance(id, adw::ResponseAppearance::Destructive));
        with(extra, |w| d.set_extra_child(Some(w)));
        d
    };
    pub(super) fn scroll_into_view_h(s: &gtk::ScrolledWindow, c: &impl WidgetExt, ch: &impl WidgetExt) = {
        let Some(pt) = ch.compute_point(c, &graphene::Point::zero()) else { return };
        let adj = s.hadjustment();
        let (l, pg) = (f64::from(pt.x()), adj.page_size());
        let r = l + f64::from(ch.width());
        if l < adj.value() { adj.set_value(l); } else if r > adj.value() + pg && pg > 0.0 { adj.set_value((r - pg).max(0.0)); }
    };
}

pub(super) fn bgra_texture<T: AsRef<[u8]> + Send + 'static>(
    w: i32,
    h: i32,
    stride: i32,
    data: T,
) -> Option<(gdk::Texture, usize)> {
    let need = usize::try_from(stride)
        .ok()
        .zip(usize::try_from(h).ok())
        .and_then(|(s, h)| s.checked_mul(h));
    if w <= 0 || h <= 0 || need.is_none_or(|n| data.as_ref().len() < n) {
        return None;
    }
    let bytes = glib::Bytes::from_owned(data);
    let len = bytes.len();
    Some((
        gdk::MemoryTexture::new(
            w,
            h,
            gdk::MemoryFormat::B8g8r8a8Premultiplied,
            &bytes,
            stride as usize,
        )
        .upcast(),
        len,
    ))
}
