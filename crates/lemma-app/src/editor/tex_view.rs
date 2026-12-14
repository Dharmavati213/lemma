//! `TexView`: `sourceview5::View` subclass used by every editor tab.

use crate::document::{DocRef, Document};
use crate::editor::{keys::KeyLayer, review_overlay::ViewReview};
use gtk::{glib, subclass::prelude::*};
use lemma_config::EditorCfg;
use sourceview5::{prelude::*, subclass::prelude::*};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

mod imp {
    use super::*;
    #[derive(Default)]
    pub struct TexView {
        pub document: RefCell<Weak<Document>>,
        pub review: RefCell<Option<Rc<ViewReview>>>,
        pub keys: RefCell<Option<Rc<KeyLayer>>>,
        pub popovers: RefCell<Vec<glib::WeakRef<gtk::Popover>>>,
        pub offset_stuck: Cell<bool>,
    }
    #[glib::object_subclass]
    impl ObjectSubclass for TexView {
        const NAME: &'static str = "LemmaTexView";
        type Type = super::TexView;
        type ParentType = sourceview5::View;
    }
    impl ObjectImpl for TexView {
        fn dispose(&self) {
            let v = self.obj();
            let w = v.upcast_ref::<gtk::Widget>();
            for p in self.popovers.take() {
                if let Some(p) = p.upgrade().filter(|p| p.parent().as_ref() == Some(w)) {
                    p.unparent();
                }
            }
        }
    }
    impl WidgetImpl for TexView {
        fn size_allocate(&self, w: i32, h: i32, b: i32) {
            self.parent_size_allocate(w, h, b);
            self.obj().follow_adjustment();
        }
    }
    impl TextViewImpl for TexView {
        fn snapshot_layer(&self, layer: gtk::TextViewLayer, snap: gtk::Snapshot) {
            self.parent_snapshot_layer(layer, snap.clone());
            if layer == gtk::TextViewLayer::AboveText {
                crate::editor::review_overlay::paint(&self.obj(), &snap);
            }
        }
    }
    impl ViewImpl for TexView {}
}

glib::wrapper! {
    pub struct TexView(ObjectSubclass<imp::TexView>)
        @extends sourceview5::View, gtk::TextView, gtk::Widget,
        @implements gtk::Accessible, gtk::AccessibleText, gtk::Buildable, gtk::ConstraintTarget, gtk::Scrollable;
}

#[rustfmt::skip]
impl TexView {
    pub fn new(doc: &DocRef, cfg: &EditorCfg) -> Option<Self> {
        let v: Self = glib::Object::builder().property("buffer", &doc.buffer()?).build();
        v.imp().document.replace(Rc::downgrade(doc));
        v.configure(cfg);
        Some(v)
    }
    pub fn document(&self) -> Option<DocRef> { self.imp().document.borrow().upgrade() }
    pub fn review_state(&self) -> Option<Rc<ViewReview>> { self.imp().review.borrow().clone() }
    pub fn set_review_state(&self, state: Option<Rc<ViewReview>>) { self.imp().review.replace(state); }
    pub fn key_layer(&self) -> Option<Rc<KeyLayer>> { self.imp().keys.borrow().clone() }
    pub fn set_key_layer(&self, layer: Option<Rc<KeyLayer>>) { drop(self.imp().keys.replace(layer)); }
    pub fn adopt_popover(&self, pop: &gtk::Popover) {
        pop.set_parent(self);
        let w = self.upcast_ref::<gtk::Widget>();
        let mut ps = self.imp().popovers.borrow_mut();
        ps.retain(|p| p.upgrade().is_some_and(|p| p.parent().as_ref() == Some(w)));
        ps.push(pop.downgrade());
    }
    fn follow_adjustment(&self) {
        let imp = self.imp();
        let Some(adj) = self.vadjustment().filter(|a| a.upper() - a.page_size() < 1.0) else { return };
        let apart = || (f64::from(self.visible_rect().y() + self.top_margin()) - adj.value()).abs() >= 1.0;
        if imp.offset_stuck.get() || !apart() { return; }
        adj.emit_by_name::<()>("value-changed", &[]);
        if apart() {
            imp.offset_stuck.set(true);
            tracing::warn!("the editor's view does not follow its scroll adjustment");
        }
    }
    pub fn configure(&self, cfg: &EditorCfg) {
        self.add_css_class("lemma-editor");
        self.set_monospace(true); self.set_show_line_numbers(true); self.set_highlight_current_line(true);
        self.set_auto_indent(true); self.set_indent_on_tab(true); self.set_tab_width(2); self.set_indent_width(2);
        self.set_insert_spaces_instead_of_tabs(true); self.set_smart_backspace(true);
        self.set_smart_home_end(sourceview5::SmartHomeEndType::Before);
        self.set_wrap_mode(if cfg.wrap { gtk::WrapMode::WordChar } else { gtk::WrapMode::None });
        self.set_left_margin(10); self.set_right_margin(16); self.set_top_margin(8); self.set_bottom_margin(160);
        self.apply_editor_layout(0, false, 80);
    }
    pub fn apply_editor_layout(&self, spacing: u8, show_rm: bool, rm_pos: u32) {
        let s = i32::from(spacing);
        self.set_pixels_above_lines(0); self.set_pixels_below_lines(s); self.set_pixels_inside_wrap(s);
        self.set_show_right_margin(show_rm); self.set_right_margin_position(rm_pos);
    }
}
