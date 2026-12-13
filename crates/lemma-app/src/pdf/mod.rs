//! The PDF preview pane (ARCHITECTURE §6): [`pdf_view::PdfView`] draws the pages,
//! [`pdf_controller::PdfController`] connects it to the PDF thread, the toolbar and SyncTeX.
//!
//! M3 (WP3.4): [`links`] (hover previews, jumps and Back, web links), [`search`], [`sidebar`]
//! (the strip of thumbnails and bookmarks, drawn with [`page_picture`]) and [`detach`] (a
//! window of its own).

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

use gtk::gdk;
use gtk::prelude::*;

/// The surface scale factor of `widget`'s native surface (1.0 before realization).
fn surface_scale(widget: &impl WidgetExt) -> f64 {
    widget
        .native()
        .and_then(|n| n.surface())
        .map_or(1.0, |s| s.scale())
}

/// Wraps a premultiplied BGRA bitmap from the PDF thread in a `gdk::Texture` without copying,
/// returning the texture and its byte size; `None` if dimensions or stride are malformed.
fn bgra_texture<T: AsRef<[u8]> + Send + 'static>(
    width: i32,
    height: i32,
    stride: i32,
    data: T,
) -> Option<(gdk::Texture, usize)> {
    let expected = usize::try_from(stride)
        .ok()
        .zip(usize::try_from(height).ok())
        .and_then(|(s, h)| s.checked_mul(h));
    if width <= 0 || height <= 0 || expected.is_none_or(|n| data.as_ref().len() < n) {
        return None;
    }
    let bytes = glib::Bytes::from_owned(data);
    let size = bytes.len();
    let texture = gdk::MemoryTexture::new(
        width,
        height,
        gdk::MemoryFormat::B8g8r8a8Premultiplied,
        &bytes,
        stride as usize,
    );
    Some((texture.upcast(), size))
}
