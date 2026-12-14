//! Virtualized `ListModel` + `SectionModel` and group header widgets for the Problems list.

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use lemma_core::DiagSource;
use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum DiagId {
    Build(usize),
    Finding(DiagSource, Rc<Path>, usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Row {
    Item(DiagId),
    More(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Heading {
    pub(super) name: String,
    pub(super) count: usize,
    pub(super) section: Option<(&'static str, usize)>,
}

#[derive(Clone, Debug)]
pub(super) struct Group {
    pub(super) heading: Heading,
    pub(super) rows: Vec<Row>,
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub(in super::super) struct RowsModel {
        pub(super) groups: RefCell<Vec<Rc<Group>>>,
        pub(super) starts: RefCell<Vec<u32>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for RowsModel {
        const NAME: &'static str = "LemmaProblemRows";
        type Type = super::RowsModel;
        type Interfaces = (gio::ListModel, gtk::SectionModel);
    }

    impl ObjectImpl for RowsModel {}

    impl ListModelImpl for RowsModel {
        fn item_type(&self) -> glib::Type {
            glib::BoxedAnyObject::static_type()
        }
        fn n_items(&self) -> u32 {
            self.starts.borrow().last().copied().unwrap_or(0)
        }
        fn item(&self, pos: u32) -> Option<glib::Object> {
            Some(glib::BoxedAnyObject::new(self.obj().row(pos)?).upcast())
        }
    }

    impl SectionModelImpl for RowsModel {
        fn section(&self, pos: u32) -> (u32, u32) {
            let s = self.starts.borrow();
            let n = s.last().copied().unwrap_or(0);
            if pos >= n {
                return (n, u32::MAX);
            }
            let g = s.partition_point(|&x| x <= pos) - 1;
            (s[g], s[g + 1])
        }
    }
}

glib::wrapper! {
    pub(super) struct RowsModel(ObjectSubclass<imp::RowsModel>)
        @implements gio::ListModel, gtk::SectionModel;
}

impl Default for RowsModel {
    fn default() -> Self {
        glib::Object::new()
    }
}

impl RowsModel {
    fn locate(&self, pos: u32) -> Option<(usize, usize)> {
        let s = self.imp().starts.borrow();
        if pos >= s.last().copied().unwrap_or(0) {
            return None;
        }
        let g = s.partition_point(|&x| x <= pos) - 1;
        Some((g, (pos - s[g]) as usize))
    }

    pub(super) fn row(&self, pos: u32) -> Option<Row> {
        let (g, i) = self.locate(pos)?;
        self.imp().groups.borrow()[g].rows.get(i).cloned()
    }

    pub(super) fn heading(&self, pos: u32) -> Option<Heading> {
        Some(
            self.imp().groups.borrow()[self.locate(pos)?.0]
                .heading
                .clone(),
        )
    }

    pub(super) fn replace(&self, groups: Vec<Rc<Group>>) {
        let old = self.n_items();
        let mut starts = Vec::with_capacity(groups.len() + 1);
        let mut at = 0u32;
        for g in &groups {
            starts.push(at);
            at += u32::try_from(g.rows.len()).unwrap_or(u32::MAX);
        }
        starts.push(at);
        self.imp().starts.replace(starts);
        self.imp().groups.replace(groups);
        if old > 0 || at > 0 {
            self.items_changed(0, old, at);
        }
    }
}

/// Recycled group header widgets (optional section banner + file header).
pub(super) struct HeaderWidgets {
    pub(super) root: gtk::Box,
    section: gtk::Box,
    section_title: gtk::Label,
    section_count: gtk::Label,
    name: gtk::Label,
    count: gtk::Label,
}

impl HeaderWidgets {
    pub(super) fn new() -> Rc<Self> {
        let lbl = |cls: &[&str], exp: bool| {
            let l = gtk::Label::new(None);
            l.set_xalign(0.0);
            l.set_hexpand(exp);
            l.set_css_classes(cls);
            l
        };
        let row_box = |cls: &str, kids: &[&gtk::Widget]| {
            let b = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            b.add_css_class(cls);
            kids.iter().for_each(|k| b.append(*k));
            b
        };
        let (section_title, section_count) = (
            lbl(&["caption-heading", "dim-label"], true),
            lbl(&["dim-label", "numeric", "caption"], false),
        );
        section_count.set_margin_end(8);
        let section = row_box(
            "lemma-problems-heading",
            &[section_title.upcast_ref(), section_count.upcast_ref()],
        );
        let icon = gtk::Image::from_icon_name("text-x-generic-symbolic");
        icon.set_pixel_size(14);
        icon.add_css_class("dim-label");
        let (name, count) = (
            lbl(&["heading"], true),
            lbl(&["dim-label", "numeric", "caption"], false),
        );
        name.set_ellipsize(pango::EllipsizeMode::Middle);
        count.set_margin_end(8);
        let file = row_box(
            "lemma-problems-header",
            &[icon.upcast_ref(), name.upcast_ref(), count.upcast_ref()],
        );
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.append(&section);
        root.append(&file);
        Rc::new(Self {
            root,
            section,
            section_title,
            section_count,
            name,
            count,
        })
    }

    pub(super) fn show(&self, h: &Heading, first: bool) {
        self.section.set_visible(h.section.is_some());
        if let Some((t, total)) = h.section {
            self.section_title.set_label(t);
            self.section_count.set_label(&total.to_string());
        }
        if first {
            self.section.add_css_class("first");
        } else {
            self.section.remove_css_class("first");
        }
        self.name.set_label(&h.name);
        self.name.set_tooltip_text(Some(&h.name));
        self.count.set_label(&h.count.to_string());
    }
}
