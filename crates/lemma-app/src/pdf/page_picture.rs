//! `PagePicture`: draws one PDF page (or bp region) from a texture with height-for-width aspect.

use super::{geometry, rgba, toggle_class, with};
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene, gsk};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

pub type Region = (f64, f64, f64, f64);
type ResizeCb = Rc<dyn Fn(&PagePicture)>;

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct PagePicture {
        pub(super) page_size: Cell<(f64, f64)>,
        pub(super) region: Cell<Option<Region>>,
        pub(super) texture: RefCell<Option<gdk::Texture>>,
        pub(super) texture_dark: Cell<bool>,
        pub(super) dark: Cell<bool>,
        pub(super) fixed_width: Cell<Option<i32>>,
        pub(super) resized: RefCell<Option<ResizeCb>>,
        allocated_width: Cell<i32>,
        device_scale: Cell<f64>,
        surface_handler: RefCell<Option<(gdk::Surface, glib::SignalHandlerId)>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for PagePicture {
        const NAME: &'static str = "LemmaPagePicture";
        type Type = super::PagePicture;
        type ParentType = gtk::Widget;
        fn class_init(k: &mut Self::Class) {
            k.set_css_name("pagepicture");
            k.set_accessible_role(gtk::AccessibleRole::Img);
        }
    }

    impl ObjectImpl for PagePicture {
        fn constructed(&self) {
            self.parent_constructed();
            self.page_size.set((612.0, 792.0));
            self.device_scale.set(1.0);
            self.obj().set_overflow(gtk::Overflow::Hidden);
        }
    }

    impl WidgetImpl for PagePicture {
        fn realize(&self) {
            self.parent_realize();
            let o = self.obj();
            let Some(s) = o.native().and_then(|n| n.surface()) else {
                return;
            };
            self.device_scale.set(s.scale());
            let w = o.downgrade();
            let id = s.connect_scale_notify(move |s| {
                with(w.upgrade(), |p| {
                    p.imp().device_scale.set(s.scale());
                    p.queue_draw();
                })
            });
            self.surface_handler.replace(Some((s, id)));
        }
        fn unrealize(&self) {
            with(self.surface_handler.take(), |(s, id)| s.disconnect(id));
            self.parent_unrealize();
        }
        fn request_mode(&self) -> gtk::SizeRequestMode {
            gtk::SizeRequestMode::HeightForWidth
        }
        fn measure(&self, orient: gtk::Orientation, for_size: i32) -> (i32, i32, i32, i32) {
            let (pw, ph) = self.page_size.get();
            let (_, _, rw, rh) = self.region.get().unwrap_or((0.0, 0.0, pw, ph));
            let asp = if rw > 0.0 && rh > 0.0 { rh / rw } else { 1.294 };
            if orient == gtk::Orientation::Horizontal {
                if let Some(w) = self.fixed_width.get() {
                    return (w, w, -1, -1);
                }
                let nat = if for_size > 0 {
                    (f64::from(for_size) / asp).round() as i32
                } else {
                    120
                };
                (16, nat.max(16), -1, -1)
            } else {
                let w = if for_size > 0 {
                    for_size
                } else {
                    self.fixed_width.get().unwrap_or(120)
                };
                let h = (f64::from(w) * asp).round().max(1.0) as i32;
                (h, h, -1, -1)
            }
        }
        fn size_allocate(&self, w: i32, _: i32, _: i32) {
            if self.allocated_width.replace(w) != w {
                let cb = self.resized.borrow().clone();
                with(cb, |f| f(&self.obj()));
            }
        }
        fn snapshot(&self, snap: &gtk::Snapshot) {
            let o = self.obj();
            let (w, h) = (f64::from(o.width()), f64::from(o.height()));
            if w <= 0.0 || h <= 0.0 {
                return;
            }
            let bounds = graphene::Rect::new(0.0, 0.0, w as f32, h as f32);
            let (dark, (pw, ph), reg) = (self.dark.get(), self.page_size.get(), self.region.get());
            let (rx, ry, rw, _) = reg.unwrap_or((0.0, 0.0, pw, ph));
            let tex = self.texture.borrow();
            let Some(tex) = tex.as_ref().filter(|_| rw > 0.0 && pw > 0.0) else {
                let p = if dark { lemma_pdf::dark::PAPER } else { 1.0 };
                snap.append_color(&rgba(p, p, p, 1.0), &bounds);
                return;
            };
            let s = w / rw;
            let dst = reg.map_or(bounds, |_| {
                graphene::Rect::new(
                    (-rx * s) as f32,
                    (-ry * s) as f32,
                    (pw * s) as f32,
                    (ph * s) as f32,
                )
            });
            let rec = dark != self.texture_dark.get();
            if rec {
                geometry::push_color_transform(snap, dark);
            }
            let flt = if f64::from(tex.width()) > pw * s * self.device_scale.get().max(1.0) * 1.25 {
                gsk::ScalingFilter::Trilinear
            } else {
                gsk::ScalingFilter::Linear
            };
            if reg.is_some() {
                snap.push_clip(&bounds);
            }
            snap.append_scaled_texture(tex, flt, &dst);
            if reg.is_some() {
                snap.pop();
            }
            if rec {
                snap.pop();
            }
        }
    }
}

glib::wrapper! {
    pub struct PagePicture(ObjectSubclass<imp::PagePicture>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}
impl Default for PagePicture {
    fn default() -> Self {
        Self::new()
    }
}

impl PagePicture {
    methods! {
        pub fn new() -> Self = glib::Object::new();
        pub fn page_size(&self) -> (f64, f64) = self.imp().page_size.get();
        pub fn texture(&self) -> Option<gdk::Texture> = self.imp().texture.borrow().clone();
        pub fn set_texture(&self, t: Option<&gdk::Texture>) = self.set_page_texture(t, false);
        pub fn set_page_size(&self, s: (f64, f64)) = if self.imp().page_size.replace(s) != s { self.queue_resize(); };
        pub fn set_region(&self, r: Option<Region>) = if self.imp().region.replace(r) != r { self.queue_resize(); };
        pub fn set_fixed_width(&self, w: Option<i32>) = if self.imp().fixed_width.replace(w) != w { self.queue_resize(); };
        pub fn set_page_texture(&self, t: Option<&gdk::Texture>, dark: bool) = {
            let imp = self.imp();
            imp.texture.replace(t.cloned());
            imp.texture_dark.set(dark);
            self.queue_draw();
        };
        pub fn set_dark(&self, dark: bool) = if self.imp().dark.replace(dark) != dark { toggle_class(self, "dark-pages", dark); self.queue_draw(); };
        pub fn connect_resized(&self, f: impl Fn(&PagePicture) + 'static) = { self.imp().resized.replace(Some(Rc::new(f))); };
    }
}
