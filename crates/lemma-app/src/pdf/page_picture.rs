//! `PagePicture`: one PDF page (or a region of it) drawn from a texture, sized by the page's
//! aspect ratio (height for width). The thumbnails of the PDF strip and the link previews use it.
//!
//! Until a texture is set the page is drawn as blank paper, so a list of thumbnails has its final
//! layout at once. A texture is a light or a dark page ([`PagePicture::set_page_texture`]): the
//! strip and the link preview have their pages rendered in the mode they show, so they are drawn
//! as they are. One of the other mode (just after a toggle, until its replacement arrives) is
//! drawn through the PDF view's dark-mode colour matrix or its inverse, which GTK's cairo renderer
//! runs per pixel on every frame. CSS node: `pagepicture` (the strip and the link popover style
//! it).

use super::geometry;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene, gsk};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// A region of a page in bp, top-left origin: `(x, y, width, height)`.
pub type Region = (f64, f64, f64, f64);

type ResizedFn = dyn Fn(&PagePicture);

mod imp {
    use super::*;

    pub struct PagePicture {
        /// The page size in bp.
        pub(super) page_size: Cell<(f64, f64)>,
        /// The region shown (the whole page when `None`).
        pub(super) region: Cell<Option<Region>>,
        pub(super) texture: RefCell<Option<gdk::Texture>>,
        /// True when `texture` is a dark page already ([`lemma_pdf::PageKey::dark`]).
        pub(super) texture_dark: Cell<bool>,
        pub(super) dark: Cell<bool>,
        /// A fixed width in logical pixels (link previews); `None` fills the width given.
        pub(super) fixed_width: Cell<Option<i32>>,
        pub(super) resized: RefCell<Option<Rc<ResizedFn>>>,
        pub(super) allocated_width: Cell<i32>,
        pub(super) device_scale: Cell<f64>,
        surface_handler: RefCell<Option<(gdk::Surface, glib::SignalHandlerId)>>,
    }

    impl Default for PagePicture {
        fn default() -> Self {
            Self {
                page_size: Cell::new((612.0, 792.0)),
                region: Cell::new(None),
                texture: RefCell::new(None),
                texture_dark: Cell::new(false),
                dark: Cell::new(false),
                fixed_width: Cell::new(None),
                resized: RefCell::new(None),
                allocated_width: Cell::new(0),
                device_scale: Cell::new(1.0),
                surface_handler: RefCell::new(None),
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for PagePicture {
        const NAME: &'static str = "LemmaPagePicture";
        type Type = super::PagePicture;
        type ParentType = gtk::Widget;

        fn class_init(klass: &mut Self::Class) {
            klass.set_css_name("pagepicture");
            klass.set_accessible_role(gtk::AccessibleRole::Img);
        }
    }

    impl ObjectImpl for PagePicture {
        fn constructed(&self) {
            self.parent_constructed();
            self.obj().set_overflow(gtk::Overflow::Hidden);
        }
    }

    impl WidgetImpl for PagePicture {
        fn realize(&self) {
            self.parent_realize();
            let obj = self.obj();
            let Some(surface) = obj.native().and_then(|n| n.surface()) else {
                return;
            };
            self.device_scale.set(surface.scale());
            let weak = obj.downgrade();
            let handler = surface.connect_scale_notify(move |surface| {
                if let Some(picture) = weak.upgrade() {
                    picture.imp().device_scale.set(surface.scale());
                    picture.queue_draw();
                }
            });
            self.surface_handler.replace(Some((surface, handler)));
        }

        fn unrealize(&self) {
            if let Some((surface, handler)) = self.surface_handler.take() {
                surface.disconnect(handler);
            }
            self.parent_unrealize();
        }

        fn request_mode(&self) -> gtk::SizeRequestMode {
            gtk::SizeRequestMode::HeightForWidth
        }

        fn measure(&self, orientation: gtk::Orientation, for_size: i32) -> (i32, i32, i32, i32) {
            let aspect = self.aspect();
            match orientation {
                gtk::Orientation::Horizontal => match self.fixed_width.get() {
                    Some(w) => (w, w, -1, -1),
                    None => {
                        let natural = if for_size > 0 {
                            (f64::from(for_size) / aspect).round() as i32
                        } else {
                            120
                        };
                        (16, natural.max(16), -1, -1)
                    }
                },
                _ => {
                    let width = if for_size > 0 {
                        for_size
                    } else {
                        self.fixed_width.get().unwrap_or(120)
                    };
                    let h = (f64::from(width) * aspect).round().max(1.0) as i32;
                    (h, h, -1, -1)
                }
            }
        }

        fn size_allocate(&self, width: i32, _height: i32, _baseline: i32) {
            if self.allocated_width.replace(width) != width {
                let resized = self.resized.borrow().clone();
                if let Some(resized) = resized {
                    resized(&self.obj());
                }
            }
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let obj = self.obj();
            let (w, h) = (f64::from(obj.width()), f64::from(obj.height()));
            if w <= 0.0 || h <= 0.0 {
                return;
            }
            let bounds = graphene::Rect::new(0.0, 0.0, w as f32, h as f32);
            let dark = self.dark.get();
            let (pw, ph) = self.page_size.get();
            let region = self.region.get();
            let (rx, ry, rw, _) = region.unwrap_or((0.0, 0.0, pw, ph));
            if let Some(texture) = self.texture.borrow().as_ref()
                && rw > 0.0
                && pw > 0.0
            {
                let s = w / rw;
                let (target, clip) = match region {
                    None => (bounds, false),
                    Some(_) => (
                        graphene::Rect::new(
                            (-rx * s) as f32,
                            (-ry * s) as f32,
                            (pw * s) as f32,
                            (ph * s) as f32,
                        ),
                        true,
                    ),
                };
                // A texture of the other mode than the one shown is recoloured.
                let recolour = (dark != self.texture_dark.get()).then(|| {
                    if dark {
                        geometry::dark_color_transform()
                    } else {
                        geometry::light_color_transform()
                    }
                });
                if let Some((matrix, offset)) = recolour {
                    snapshot.push_color_matrix(
                        &graphene::Matrix::from_float(matrix),
                        &graphene::Vec4::from_float(offset),
                    );
                }
                let scale = self.device_scale.get().max(1.0);
                let shrink = f64::from(texture.width()) > pw * s * scale * 1.25;
                let filter = if shrink {
                    gsk::ScalingFilter::Trilinear
                } else {
                    gsk::ScalingFilter::Linear
                };
                if clip {
                    snapshot.push_clip(&bounds);
                }
                snapshot.append_scaled_texture(texture, filter, &target);
                if clip {
                    snapshot.pop();
                }
                if recolour.is_some() {
                    snapshot.pop();
                }
            } else {
                let paper = if dark {
                    let paper = lemma_pdf::dark::PAPER;
                    gdk::RGBA::new(paper, paper, paper, 1.0)
                } else {
                    gdk::RGBA::WHITE
                };
                snapshot.append_color(&paper, &bounds);
            }
        }
    }

    impl PagePicture {
        /// Height over width of what is shown.
        fn aspect(&self) -> f64 {
            let (pw, ph) = self.page_size.get();
            let (_, _, w, h) = self.region.get().unwrap_or((0.0, 0.0, pw, ph));
            if w > 0.0 && h > 0.0 { h / w } else { 1.294 }
        }
    }
}

glib::wrapper! {
    /// A page (or a region of it) drawn from a texture (see the module documentation).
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
    pub fn new() -> Self {
        glib::Object::new()
    }

    /// Sets the size of the page in bp (decides the aspect ratio).
    pub fn set_page_size(&self, size: (f64, f64)) {
        let imp = self.imp();
        if imp.page_size.replace(size) != size {
            self.queue_resize();
        }
    }

    pub fn page_size(&self) -> (f64, f64) {
        self.imp().page_size.get()
    }

    /// Shows only `region` of the page (bp), or the whole page.
    pub fn set_region(&self, region: Option<Region>) {
        if self.imp().region.replace(region) != region {
            self.queue_resize();
        }
    }

    /// The texture of the whole light page (any resolution), or `None` for a blank page.
    pub fn set_texture(&self, texture: Option<&gdk::Texture>) {
        self.set_page_texture(texture, false);
    }

    /// The texture of the whole page (any resolution), and whether it is the dark page (see
    /// [`PagePicture::set_dark`]), or `None` for a blank page.
    pub fn set_page_texture(&self, texture: Option<&gdk::Texture>, dark: bool) {
        let imp = self.imp();
        imp.texture.replace(texture.cloned());
        imp.texture_dark.set(dark);
        self.queue_draw();
    }

    pub fn texture(&self) -> Option<gdk::Texture> {
        self.imp().texture.borrow().clone()
    }

    /// Shows the page in dark mode, as the PDF view does.
    pub fn set_dark(&self, dark: bool) {
        if self.imp().dark.replace(dark) != dark {
            if dark {
                self.add_css_class("dark-pages");
            } else {
                self.remove_css_class("dark-pages");
            }
            self.queue_draw();
        }
    }

    /// A fixed width in logical pixels, or `None` to fill the width the parent gives.
    pub fn set_fixed_width(&self, width: Option<i32>) {
        if self.imp().fixed_width.replace(width) != width {
            self.queue_resize();
        }
    }

    /// Calls `f` whenever the allocated width changes (to render at the new width).
    pub fn connect_resized(&self, f: impl Fn(&PagePicture) + 'static) {
        self.imp().resized.replace(Some(Rc::new(f)));
    }
}
