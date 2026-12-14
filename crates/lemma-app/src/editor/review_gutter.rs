//! `ReviewGutter`: baseline-aligned line numbers and green/red/amber hunk markers.

use super::{TexView, review_overlay::Palette};
use gtk::{gdk, glib, graphene, gsk, prelude::*, subclass::prelude::*};
use sourceview5::{prelude::*, subclass::prelude::*};
use std::cell::{Cell, RefCell};
use std::fmt::Write as _;

const LEFT_PAD: i32 = 8;
const GAP: i32 = 6;
const MARK_W: i32 = 3;
const RIGHT_PAD: i32 = 3;
type Colors = (gdk::RGBA, gdk::RGBA, Option<Palette>);

fn fill(s: &gtk::Snapshot, c: &gdk::RGBA, x: f32, y: f32, w: f32, h: f32) {
    s.append_color(c, &graphene::Rect::new(x, y, w, h));
}

#[rustfmt::skip]
mod imp {
    use super::*;
    #[derive(Default)]
    pub struct ReviewGutter {
        digits: Cell<u32>, digit_w: Cell<i32>, digit_cache: Cell<Option<(u32, i32)>>,
        layout: RefCell<Option<pango::Layout>>, num_buf: RefCell<String>,
        colors: Cell<Option<Colors>>, resize_queued: Cell<bool>, last_line: Cell<Option<(u32, u32)>>,
    }
    #[glib::object_subclass]
    impl ObjectSubclass for ReviewGutter {
        const NAME: &'static str = "LemmaReviewGutter";
        type Type = super::ReviewGutter;
        type ParentType = sourceview5::GutterRenderer;
    }
    impl ObjectImpl for ReviewGutter {}
    impl WidgetImpl for ReviewGutter {
        fn measure(&self, ori: gtk::Orientation, _: i32) -> (i32, i32, i32, i32) {
            let w = if ori == gtk::Orientation::Horizontal { self.natural_width() } else { 0 };
            (w, w, -1, -1)
        }
    }
    impl GutterRendererImpl for ReviewGutter {
        fn begin(&self, lines: &sourceview5::GutterLines) {
            let d = digits(lines.buffer().line_count());
            if (d != self.digits.get() || self.measure_digit() != self.digit_w.get()) && !self.resize_queued.replace(true) {
                let w = self.obj().downgrade();
                glib::idle_add_local_once(move || {
                    if let Some(r) = w.upgrade() { r.imp().resize_queued.set(false); r.queue_resize(); }
                });
            }
            self.colors.set(Some(self.colors(lines)));
            self.last_line.set(None);
        }
        fn query_data(&self, _: &sourceview5::GutterLines, _: u32) {}
        fn snapshot_line(&self, snap: &gtk::Snapshot, lines: &sourceview5::GutterLines, line: u32) {
            self.draw_line(snap, lines, line);
        }
    }
    impl ReviewGutter {
        fn layout(&self) -> pango::Layout {
            self.layout.borrow_mut().get_or_insert_with(|| self.obj().create_pango_layout(None)).clone()
        }
        fn measure_digit(&self) -> i32 {
            let serial = self.obj().pango_context().serial();
            if let Some((_, w)) = self.digit_cache.get().filter(|(s, _)| *s == serial) { return w; }
            let l = self.layout();
            l.set_text("0");
            let w = l.pixel_size().0.max(1);
            self.digit_cache.set(Some((serial, w)));
            w
        }
        fn natural_width(&self) -> i32 {
            let n = self.obj().property::<Option<sourceview5::View>>("view").map_or(1, |v| v.buffer().line_count());
            let (d, dw) = (digits(n), self.measure_digit());
            self.digits.set(d); self.digit_w.set(dw);
            LEFT_PAD + d.max(2) as i32 * dw + GAP + MARK_W + RIGHT_PAD
        }
        fn colors(&self, lines: &sourceview5::GutterLines) -> Colors {
            let (view, buf) = (lines.view(), lines.buffer().downcast::<sourceview5::Buffer>().ok());
            let sch = buf.as_ref().and_then(|b| b.style_scheme());
            let fg = |k| sch.as_ref()?.style(k).filter(|s| s.is_foreground_set())?.foreground().and_then(|c| gdk::RGBA::parse(c.as_str()).ok());
            let c = self.obj().color();
            (
                fg("line-numbers").unwrap_or_else(|| gdk::RGBA::new(c.red(), c.green(), c.blue(), 0.45)),
                fg("current-line-number").unwrap_or(c),
                buf.as_ref().map(|b| Palette::new(view.downcast_ref::<TexView>(), b)),
            )
        }
        fn doc_line(&self, doc: &crate::document::Document, it: &gtk::TextIter, line: u32) -> u32 {
            let dl = match self.last_line.get() {
                Some((g, d)) if g == line => d,
                Some((g, d)) if g + 1 == line => { let mut p = *it; d + u32::from(p.backward_char() && p.char() == '\n') }
                _ => doc.line_index().line_of(doc.byte_offset(it)),
            };
            self.last_line.set(Some((line, dl)));
            dl
        }
        fn draw_line(&self, snap: &gtk::Snapshot, lines: &sourceview5::GutterLines, line: u32) {
            let Some((num_c, cur_c, pal)) = self.colors.get() else { return };
            let (view, it) = (lines.view(), lines.iter_at_line(line));
            let (cy, ch) = lines.line_yrange(line, sourceview5::GutterRendererAlignmentMode::Cell);
            let text_top = view.iter_location(&it).y() + (cy - view.line_yrange(&it).0);
            let w = self.obj().width();
            let mark_x = (w - RIGHT_PAD - MARK_W) as f32;
            let l = self.layout();
            { let mut b = self.num_buf.borrow_mut(); b.clear(); let _ = write!(b, "{}", line + 1); l.set_text(&b); }
            let x = (w - RIGHT_PAD - MARK_W - GAP - l.pixel_size().0) as f32;
            snap.save();
            snap.translate(&graphene::Point::new(x, text_top as f32));
            snap.append_layout(&l, if lines.is_cursor(line) { &cur_c } else { &num_c });
            snap.restore();

            let Some(tv) = view.downcast_ref::<TexView>() else { return };
            let (Some(rev), Some(doc), Some(pal)) = (tv.review_state(), tv.document(), pal.as_ref()) else { return };
            if rev.is_empty() { return; }
            let m = rev.gutter_marks(&it, self.doc_line(&doc, &it, line));
            if m.added {
                let c = if m.touched { &pal.touched } else { &pal.added_mark };
                fill(snap, c, mark_x, text_top as f32, MARK_W as f32, (cy + ch - m.below_total - text_top) as f32);
            }
            for b in &m.blocks {
                let top = if b.below { cy + ch - m.below_total + b.offset } else { cy + b.offset };
                fill(snap, &pal.band, 0.0, top as f32, w as f32, b.header as f32);
                let dc = if b.touched { &pal.touched } else { &pal.deleted_mark };
                if b.deleted > 0 {
                    let y = (top + b.header) as f32;
                    fill(snap, &pal.deleted_bg, 0.0, y, w as f32, b.deleted as f32);
                    fill(snap, dc, mark_x, y, MARK_W as f32, b.deleted as f32);
                }
                if b.has_old {
                    let (mid, r) = (top as f32 + b.header as f32 / 2.0, (w - RIGHT_PAD) as f32);
                    let pb = gsk::PathBuilder::new();
                    pb.move_to(r - 6.0, mid - 4.0); pb.line_to(r, mid); pb.line_to(r - 6.0, mid + 4.0); pb.close();
                    snap.append_fill(&pb.to_path(), gsk::FillRule::Winding, dc);
                }
            }
        }
    }
    pub fn digits(n: i32) -> u32 { n.max(1).unsigned_abs().ilog10() + 1 }
}

glib::wrapper! {
    pub struct ReviewGutter(ObjectSubclass<imp::ReviewGutter>)
        @extends sourceview5::GutterRenderer, gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}
impl Default for ReviewGutter {
    fn default() -> Self {
        glib::Object::new()
    }
}
pub fn attach(view: &TexView) {
    view.set_show_line_numbers(false);
    sourceview5::prelude::ViewExt::gutter(view, gtk::TextWindowType::Left)
        .insert(&ReviewGutter::default(), -30);
}

#[cfg(test)]
mod tests {
    #[test]
    fn digit_counts() {
        for (n, d) in [(0, 1), (9, 1), (10, 2), (60_003, 5)] {
            assert_eq!(super::imp::digits(n), d);
        }
    }
}
