//! Raw bindings to libsynctex 2.0.
#![allow(non_camel_case_types)]

use std::marker::{PhantomData, PhantomPinned};
use std::os::raw::{c_char, c_float, c_int, c_long};

#[repr(C)]
pub struct synctex_scanner_s([u8; 0], PhantomData<(*mut u8, PhantomPinned)>);
#[repr(C)]
pub struct synctex_node_s([u8; 0], PhantomData<(*mut u8, PhantomPinned)>);

pub type synctex_scanner_p = *mut synctex_scanner_s;
pub type synctex_node_p = *mut synctex_node_s;

unsafe extern "C" {
    pub fn synctex_scanner_new_with_output_file(
        o: *const c_char,
        b: *const c_char,
        p: c_int,
    ) -> synctex_scanner_p;
    pub fn synctex_scanner_free(s: synctex_scanner_p) -> c_int;
    pub fn synctex_display_query(
        s: synctex_scanner_p,
        n: *const c_char,
        l: c_int,
        c: c_int,
        h: c_int,
    ) -> c_long;
    pub fn synctex_edit_query(s: synctex_scanner_p, p: c_int, h: c_float, v: c_float) -> c_long;
    pub fn synctex_scanner_next_result(s: synctex_scanner_p) -> synctex_node_p;
    pub fn synctex_scanner_get_name(s: synctex_scanner_p, tag: c_int) -> *const c_char;
    pub fn synctex_scanner_input(s: synctex_scanner_p) -> synctex_node_p;
    pub fn synctex_node_sibling(n: synctex_node_p) -> synctex_node_p;
    pub fn synctex_node_page(n: synctex_node_p) -> c_int;
    pub fn synctex_node_tag(n: synctex_node_p) -> c_int;
    pub fn synctex_node_line(n: synctex_node_p) -> c_int;
    pub fn synctex_node_box_visible_h(n: synctex_node_p) -> c_float;
    pub fn synctex_node_box_visible_v(n: synctex_node_p) -> c_float;
    pub fn synctex_node_box_visible_width(n: synctex_node_p) -> c_float;
    pub fn synctex_node_box_visible_height(n: synctex_node_p) -> c_float;
    pub fn synctex_node_box_visible_depth(n: synctex_node_p) -> c_float;
}
