//! Hyperlinks, document outline, page labels, and `/Rotate` coordinate transforms.

use crate::{Link, LinkDest, OutlineItem, SyncBox};
use glib::translate::{FromGlibPtrFull, ToGlibPtr, ToGlibPtrMut, from_glib_full};
use poppler::ffi;
use std::ffi::CStr;

const MAX_DEPTH: usize = 32;
const MAX_ITEMS: usize = 20_000;

pub(crate) type PageTurn<'a> = dyn FnMut(u32) -> ((f64, f64), Rotation) + 'a;

crate::pub_enums! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Rotation { Upright, Quarter, ThreeQuarters }
}

impl Rotation {
    pub(crate) fn box_to_display(self, b: SyncBox, (dw, dh): (f64, f64)) -> SyncBox {
        let (dw, dh) = (dw as f32, dh as f32);
        let (h, v_top, width, height) = match self {
            Self::Upright => (b.h, b.v_top, b.width, b.height),
            Self::Quarter => (dw - b.v_top - b.height, b.h, b.height, b.width),
            Self::ThreeQuarters => (b.v_top, dh - b.h - b.width, b.height, b.width),
        };
        SyncBox {
            page: b.page,
            h,
            v_top,
            width,
            height,
        }
    }
    pub(crate) fn point_to_display(self, (x, y): (f64, f64), (dw, dh): (f64, f64)) -> (f64, f64) {
        match self {
            Self::Upright => (x, y),
            Self::Quarter => (dw - y, x),
            Self::ThreeQuarters => (y, dh - x),
        }
    }
    pub(crate) fn point_from_display(self, (x, y): (f64, f64), (dw, dh): (f64, f64)) -> (f64, f64) {
        match self {
            Self::Upright => (x, y),
            Self::Quarter => (y, dw - x),
            Self::ThreeQuarters => (dh - y, x),
        }
    }
}

pub(crate) fn is_quarter_turned(page: &poppler::Page, size: (f64, f64)) -> bool {
    let mut c = ffi::PopplerRectangle {
        x1: 0.,
        y1: 0.,
        x2: 0.,
        y2: 0.,
    };
    // SAFETY: `page` is live and `c` is valid to write.
    unsafe { ffi::poppler_page_get_crop_box(page.to_glib_none().0, &mut c) };
    let (cw, ch) = ((c.x2 - c.x1).abs(), (c.y2 - c.y1).abs());
    let eq = |a: f64, b: f64| (a - b).abs() < 1e-3;
    eq(size.0, ch) && eq(size.1, cw) && !(eq(size.0, cw) && eq(size.1, ch))
}

pub(crate) fn quarter_turn(page: &poppler::Page) -> Rotation {
    let (mut down, mut up) = (0usize, 0usize);
    let ext = |r: (f64, f64, f64, f64)| (r.2 - r.0).abs().max((r.3 - r.1).abs());
    for w in crate::text::text_layout(page).windows(2) {
        let (a, b) = (w[0], w[1]);
        let (dx, dy) = (
            0.5 * ((b.0 + b.2) - (a.0 + a.2)),
            0.5 * ((b.1 + b.3) - (a.1 + a.3)),
        );
        if dx.hypot(dy) <= 2.0 * ext(a).max(ext(b)) && dy.abs() > dx.abs() {
            if dy > 0.0 { down += 1 } else { up += 1 }
        }
    }
    if up > down {
        Rotation::ThreeQuarters
    } else {
        Rotation::Quarter
    }
}

pub(crate) fn page_links(
    doc: &poppler::Document,
    page: &poppler::Page,
    turn: &mut PageTurn,
) -> Vec<Link> {
    let (_, ph) = page.size();
    page.link_mapping()
        .iter()
        .map(|m| {
            let raw: *const ffi::PopplerLinkMapping = m.to_glib_none().0;
            // SAFETY: `m` owns the boxed PopplerLinkMapping for this closure.
            let (r, act) = unsafe { ((*raw).area, (*raw).action) };
            let (x0, x1, y0, y1) = (
                r.x1.min(r.x2),
                r.x1.max(r.x2),
                r.y1.min(r.y2),
                r.y1.max(r.y2),
            );
            Link {
                area: (x0, ph - y1, x1 - x0, y1 - y0),
                // SAFETY: `act` belongs to `m`.
                dest: unsafe { action_dest(doc, act, turn) },
            }
        })
        .collect()
}

unsafe fn action_dest(
    doc: &poppler::Document,
    action: *const ffi::PopplerAction,
    turn: &mut PageTurn,
) -> LinkDest {
    if action.is_null() {
        return LinkDest::Other;
    }
    // SAFETY: union tag selects the active variant.
    unsafe {
        match (*action).type_ {
            ffi::POPPLER_ACTION_GOTO_DEST => goto_dest(doc, (*action).goto_dest.dest, turn),
            ffi::POPPLER_ACTION_URI if !(*action).uri.uri.is_null() => LinkDest::Uri(
                CStr::from_ptr((*action).uri.uri)
                    .to_string_lossy()
                    .into_owned(),
            ),
            _ => LinkDest::Other,
        }
    }
}

unsafe fn goto_dest(
    doc: &poppler::Document,
    dest: *const ffi::PopplerDest,
    turn: &mut PageTurn,
) -> LinkDest {
    use ffi::*;
    if dest.is_null() {
        return LinkDest::Other;
    }
    // SAFETY: `dest` is valid per caller.
    unsafe {
        let owned: Option<poppler::Dest>;
        let ptr = if (*dest).type_ == POPPLER_DEST_NAMED {
            let name = (*dest).named_dest;
            if name.is_null() {
                return LinkDest::Other;
            }
            owned = from_glib_full(poppler_document_find_dest(doc.to_glib_none().0, name));
            let Some(ref f) = owned else {
                return LinkDest::Other;
            };
            let p: *const PopplerDest = f.to_glib_none().0;
            if (*p).type_ == POPPLER_DEST_NAMED {
                return LinkDest::Other;
            }
            p
        } else {
            dest
        };
        let (kind, pnum, left, top) = ((*ptr).type_, (*ptr).page_num, (*ptr).left, (*ptr).top);
        if pnum < 1 || pnum > doc.n_pages() {
            return LinkDest::Other;
        }
        let page = (pnum - 1) as u32;
        let has_top = top > 0.0
            && matches!(
                kind,
                POPPLER_DEST_XYZ | POPPLER_DEST_FITH | POPPLER_DEST_FITBH | POPPLER_DEST_FITR
            );
        let has_left = left > 0.0
            && matches!(
                kind,
                POPPLER_DEST_XYZ | POPPLER_DEST_FITV | POPPLER_DEST_FITBV | POPPLER_DEST_FITR
            );
        let (size, rot) = turn(page);
        let (given, h) = match rot {
            Rotation::Upright => (has_top, size.1),
            _ => (has_left, size.0),
        };
        let y_bp = given.then(|| {
            rot.point_to_display((left, h - top), size)
                .1
                .clamp(0.0, size.1)
        });
        LinkDest::Page { page, y_bp }
    }
}

pub(crate) fn outline(doc: &poppler::Document, turn: &mut PageTurn) -> Vec<OutlineItem> {
    // SAFETY: `doc` is live; poppler returns an owned iterator or NULL.
    let root: Option<poppler::IndexIter> = unsafe {
        FromGlibPtrFull::from_glib_full(ffi::poppler_index_iter_new(doc.to_glib_none().0))
    };
    root.map_or_else(Vec::new, |it| level(doc, it, 0, &mut { MAX_ITEMS }, turn))
}

fn level(
    doc: &poppler::Document,
    mut iter: poppler::IndexIter,
    depth: usize,
    budget: &mut usize,
    turn: &mut PageTurn,
) -> Vec<OutlineItem> {
    let mut items = Vec::new();
    while *budget > 0 {
        *budget -= 1;
        // SAFETY: `iter` is valid; poppler returns an owned action or NULL.
        let (title, dest) = unsafe {
            let act = ffi::poppler_index_iter_get_action(iter.to_glib_none_mut().0);
            if act.is_null() {
                (String::new(), LinkDest::Other)
            } else {
                let raw = (*act).any.title;
                let title = if raw.is_null() {
                    String::new()
                } else {
                    clean_title(&CStr::from_ptr(raw).to_string_lossy())
                };
                let dest = action_dest(doc, act, turn);
                ffi::poppler_action_free(act);
                (title, dest)
            }
        };
        let children = (depth + 1 < MAX_DEPTH)
            .then(|| iter.child().map(|c| level(doc, c, depth + 1, budget, turn)))
            .flatten()
            .unwrap_or_default();
        items.push(OutlineItem {
            title,
            dest,
            open: iter.is_open(),
            children,
        });
        if !iter.next() {
            break;
        }
    }
    items
}

fn clean_title(t: &str) -> String {
    t.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn page_label(doc: &poppler::Document, i: i32) -> String {
    doc.page(i)
        .and_then(|p| p.label())
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| (i + 1).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_round_trips_and_title_cleaning() {
        let sb = |h, v_top, width, height| SyncBox {
            page: 3,
            h,
            v_top,
            width,
            height,
        };
        let (b, corners) = (
            sb(72., 172., 300., 20.),
            [(72., 172.), (372., 172.), (72., 192.), (372., 192.)],
        );
        macro_rules! chk { ($($r:expr, $disp:expr => $want:expr;)*) => {$({
            let d = $r.box_to_display(b, $disp);
            assert_eq!(d, $want);
            let c = (f64::from(d.h + d.width / 2.0), f64::from(d.v_top + d.height / 2.0));
            assert_eq!(($r.point_from_display(c, $disp), $r.point_to_display((222., 182.), $disp)), ((222., 182.), c));
            assert!(corners.contains(&$r.point_from_display((f64::from(d.h), f64::from(d.v_top)), $disp)));
        })*}; }
        chk! {
            Rotation::Upright, (612., 792.) => b;
            Rotation::Quarter, (792., 612.) => sb(600., 72., 20., 300.);
            Rotation::ThreeQuarters, (792., 612.) => sb(172., 240., 20., 300.);
        }
        assert_eq!(
            (clean_title("  1\u{a0}Intro\nduction  "), clean_title("")),
            ("1 Intro duction".into(), "".into())
        );
    }
}
