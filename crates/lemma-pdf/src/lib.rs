//! PDF render + SyncTeX worker, page layout math, and byte-bounded LRU.

macro_rules! pub_structs {
    ($($(#[$m:meta])* $v:vis struct $n:ident $(<$lt:lifetime>)? { $($fv:vis $f:ident : $t:ty),* $(,)? })*) => {$(
        $(#[$m])* $v struct $n $(<$lt>)? { $($fv $f: $t),* }
    )*};
}
macro_rules! pub_enums {
    ($($(#[$m:meta])* $v:vis enum $n:ident { $($body:tt)* })*) => {$(
        $(#[$m])* $v enum $n { $($body)* }
    )*};
}
pub(crate) use {pub_enums, pub_structs};

pub mod dark;
mod layout;
mod links;
mod lru;
pub mod math_index;
mod render;
mod search;
pub mod text;
mod worker;

pub use layout::{Anchor, PageLayout, SpreadMode};
pub use lemma_synctex::{SyncBox, SyncTarget};
pub use lru::ByteLru;
pub use math_index::{
    DetectedRef, MathIndex, MathItem, MathItemKind, find_reference_at, scan_page_items,
};
pub use render::{
    SCALE_STEPS, page_pixels, scale_of, scale_q, tile_grid, tile_rect, tile_size, tiles_covering,
};
pub use text::{PageText, PdfMetadata, TextLine, compute_content_margins, detect_identifiers};
pub use worker::{PdfHandle, spawn};

use std::{path::PathBuf, sync::Arc};

pub type SearchMatch = Vec<(f64, f64, f64, f64)>;

macro_rules! bitmap_type {
    ($($ty:ident { $id:ident : $id_ty:ty }),* $(,)?) => {$(
        pub struct $ty { pub $id: $id_ty, pub width: i32, pub height: i32, pub stride: i32, pub data: cairo::ImageSurfaceDataOwned }
        impl std::fmt::Debug for $ty {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct(stringify!($ty)).field(stringify!($id), &self.$id)
                    .field("width", &self.width).field("height", &self.height)
                    .field("stride", &self.stride).field("data_len", &self.data.len()).finish()
            }
        }
    )*};
}

pub_structs! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub struct PageKey { pub generation: u64, pub page: u32, pub scale_q: u16, pub tile: Option<(u16, u16)>, pub dark: bool }
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct RenderReq { pub key: PageKey }
    #[derive(Clone, Debug, PartialEq)]
    pub struct Link { pub area: (f64, f64, f64, f64), pub dest: LinkDest }
    #[derive(Clone, Debug, PartialEq)]
    pub struct OutlineItem { pub title: String, pub dest: LinkDest, pub open: bool, pub children: Vec<OutlineItem> }
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct SearchOptions { pub case_sensitive: bool, pub whole_words: bool }
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub struct ThumbReq { pub generation: u64, pub page: u32, pub width: u16, pub dark: bool }
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct CropReq { pub id: u64, pub generation: u64, pub page: u32, pub region_bp: (f64, f64, f64, f64), pub scale: f64, pub dark: bool }
}

bitmap_type!(
    Thumbnail { req: ThumbReq },
    RenderedCrop { req: CropReq },
    Rendered { key: PageKey }
);

pub_enums! {
    #[derive(Clone, Debug, PartialEq)]
    pub enum LinkDest { Page { page: u32, y_bp: Option<f64> }, Uri(String), Other }

    #[derive(Debug)]
    pub enum PdfEvent {
        Opened { generation: u64, page_sizes: Vec<(f64, f64)> },
        PageSizes { generation: u64, page_sizes: Vec<(f64, f64)> },
        OpenFailed { generation: u64, error: String },
        Rendered(Rendered),
        Forward { generation: u64, file: PathBuf, line: u32, boxes: Vec<SyncBox> },
        Inverse { target: Option<SyncTarget> },
        Links { generation: u64, page: u32, links: Vec<Link> },
        SearchPage { id: u64, generation: u64, page: u32, matches: Vec<SearchMatch> },
        SearchDone { id: u64, generation: u64 },
        Thumbnail(Thumbnail),
        Outline { generation: u64, items: Vec<OutlineItem> },
        PageLabels { generation: u64, labels: Vec<String> },
        PageText { generation: u64, page: u32, text: PageText },
        RenderedCrop(RenderedCrop),
        MathIndex { generation: u64, index: Arc<MathIndex> },
        ContentMargins { generation: u64, crop: Option<(f64, f64, f64, f64)> },
        Metadata { generation: u64, info: PdfMetadata },
    }

    #[derive(Debug)]
    pub enum PdfCmd {
        Open { generation: u64, pdf: PathBuf },
        Reload { generation: u64, pdf: PathBuf },
        Want(Vec<RenderReq>),
        Forward { file: PathBuf, line: u32 },
        Inverse { page: u32, x_bp: f64, y_bp: f64 },
        InversePoints { points: Vec<(u32, f64, f64)> },
        Links { page: u32 },
        Search { id: u64, query: String, options: SearchOptions, start: u32 },
        CancelSearch,
        WantThumbnails(Vec<ThumbReq>),
        Outline, PageLabels,
        PageText { page: u32 },
        RenderCrop(CropReq),
        MathIndex, ContentMargins, Metadata, Trim, Shutdown,
    }
}
