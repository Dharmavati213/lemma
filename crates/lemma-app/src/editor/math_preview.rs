//! Math hover preview and live insert-mode preview backed by `lemma-preview`.

use super::{
    Editor, TexView, Trigger, VimMode,
    hover::{self, HoverContent, HoverCtx, ProviderId},
};
use crate::document::{DocRef, Document, ObserverId};
use crate::ui::{Debouncer, SignalGroup, icon_button};
use crate::{settings::ConfigFile, weak_cb, window::WindowState};
use gtk::{gdk, graphene, gsk, prelude::*, subclass::prelude::*};
use lemma_core::TextEdit;
use lemma_preview::{
    DEFAULT_PREAMBLE, EditWatch, Formula, Job, Lru, Outcome, Point, PreambleSource, PreviewError,
    Previewer, cache_key, doc_parts, find_formula, preamble_hash,
};
use lemma_syntax::Lines;
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const LIVE_DELAY: Duration = Duration::from_millis(400);
pub const CACHE_BYTES: usize = 16 << 20;
pub const MAX_WIDTH: f64 = 620.0;
pub const LIVE_TAG: &str = "lemma-math-live";
pub const LIVE_CSS_CLASS: &str = "lemma-math-live";
const COPY_GAP: i32 = 6;
const LIVE_GAP: i32 = 6;

pub type Delivered = Rc<Result<Rc<Picture>, PreviewError>>;

macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let w = $w; $(w.$m($($a),*);)* w }};
}

#[derive(Debug)]
#[rustfmt::skip]
pub struct Picture { pub texture: gdk::Texture, pub width: u32, pub height: u32, pub device_scale: f64, pub mask: bool }
#[rustfmt::skip]
impl Picture {
    fn new(img: lemma_preview::Image, device_scale: f64) -> Self {
        let (width, height, stride, mask) = (img.width, img.height, img.stride(), img.is_mask());
        let (fmt, bytes) = match img.pixels {
            lemma_preview::Pixels::Alpha(p) => (gdk::MemoryFormat::A8, p),
            lemma_preview::Pixels::Bgra(p) => (gdk::MemoryFormat::B8g8r8a8Premultiplied, p),
        };
        let tex = gdk::MemoryTexture::new(width as i32, height as i32, fmt, &glib::Bytes::from_owned(bytes), stride);
        Self { texture: tex.upcast(), width, height, device_scale: device_scale.max(0.5), mask }
    }
    pub fn byte_size(&self) -> usize { self.width as usize * self.height as usize * if self.mask { 1 } else { 4 } }
    pub fn logical_size(&self) -> (f64, f64) {
        let (w, h) = (f64::from(self.width) / self.device_scale, f64::from(self.height) / self.device_scale);
        let s = (MAX_WIDTH / w).min(1.0);
        (w * s, h * s)
    }
}

struct Req(u64, Job, Option<PathBuf>, f64);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[rustfmt::skip]
pub struct Stats {
    pub renders: u64, pub cache_hits: u64, pub cache_entries: usize, pub cache_bytes: usize,
    pub format_builds: u64, pub running: bool, pub queued: bool, pub doc_reads: u64,
}

#[derive(Default)]
#[rustfmt::skip]
struct PipeState {
    running: Option<u64>, waiters: Vec<(u64, async_channel::Sender<Delivered>)>, queued: Option<Req>,
    disk_hashes: HashMap<PathBuf, u64>, renders: u64, hits: u64, last: Option<Outcome>,
}
#[rustfmt::skip]
struct Pipeline { previewer: Arc<Previewer>, temp_dir: Option<PathBuf>, cache: RefCell<Lru<u64, Delivered>>, st: RefCell<PipeState> }

thread_local! {
    static PIPELINE: RefCell<Option<Rc<Pipeline>>> = const { RefCell::new(None) };
    static CACHE_DIR: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    static ATTACHED: RefCell<Vec<Rc<Attached>>> = const { RefCell::new(Vec::new()) };
    static DOCS: RefCell<HashMap<PathBuf, Remembered>> = RefCell::new(HashMap::new());
    static DOC_READS: Cell<u64> = const { Cell::new(0) };
}

#[rustfmt::skip]
pub fn set_cache_dir(dir: Option<PathBuf>) { CACHE_DIR.with_borrow_mut(|d| *d = dir); PIPELINE.with_borrow_mut(|p| *p = None); DOC_READS.set(0); }
#[rustfmt::skip]
pub fn is_loaded() -> bool { PIPELINE.with_borrow(Option::is_some) }
#[rustfmt::skip]
pub fn last_outcome() -> Option<Outcome> { PIPELINE.with_borrow(|p| p.as_ref().and_then(|p| p.st.borrow().last.clone())) }
#[rustfmt::skip]
pub fn stats() -> Stats {
    let doc_reads = DOC_READS.get();
    PIPELINE.with_borrow(|p| match p {
        None => Stats { doc_reads, ..Stats::default() },
        Some(p) => {
            let (c, s) = (p.cache.borrow(), p.st.borrow());
            Stats {
                renders: s.renders, cache_hits: s.hits, cache_entries: c.len(), cache_bytes: c.bytes(),
                format_builds: p.previewer.format_builds(), running: s.running.is_some(), queued: s.queued.is_some(), doc_reads,
            }
        }
    })
}

#[rustfmt::skip]
fn pipeline(state: &WindowState) -> Rc<Pipeline> {
    let cfg = &state.config.build;
    let desired = match cfg.compiler {
        lemma_config::BuildCompiler::Latexmk => None,
        lemma_config::BuildCompiler::Auto => lemma_build::resolve_rstex(&cfg.rstex),
        lemma_config::BuildCompiler::Rstex => Some(lemma_build::resolve_rstex(&cfg.rstex).unwrap_or_else(|| cfg.rstex.clone())),
    };
    if let Some(p) = PIPELINE.with_borrow(Clone::clone) {
        if p.previewer.rstex == desired { return p; }
        PIPELINE.with_borrow_mut(|s| *s = None);
    }
    let (dir, temp) = match CACHE_DIR.with_borrow(Clone::clone) {
        Some(d) => (d, false),
        None => match &state.paths {
            Some(p) if !state.scripted => (p.preview_cache_dir(), false),
            _ => (crate::fsutil::private_temp_dir("lemma-preview-").unwrap_or_else(|e| {
                tracing::warn!("math preview: no temporary directory: {e}");
                glib::user_runtime_dir().join(format!("lemma-preview-{}", std::process::id()))
            }), true),
        },
    };
    if temp {
        crate::fsutil::remove_at_exit(&dir);
        let dir = dir.clone();
        state.window.connect_destroy(move |_| {
            if drop_temp_pipeline(&dir) {
                let d = dir.clone();
                gio::spawn_blocking(move || { let _ = std::fs::remove_dir_all(d); });
            }
        });
    }
    on_quit(&state.app);
    tracing::debug!("math preview: formats in {}", dir.display());
    let p = Rc::new(Pipeline {
        previewer: Arc::new(Previewer::new(dir.clone()).with_rstex(desired)),
        temp_dir: temp.then_some(dir), cache: RefCell::new(Lru::new(64, CACHE_BYTES)), st: RefCell::default(),
    });
    PIPELINE.with_borrow_mut(|s| *s = Some(p.clone()));
    p
}
#[rustfmt::skip]
fn on_quit(app: &adw::Application) {
    thread_local! { static CONNECTED: Cell<bool> = const { Cell::new(false) }; }
    if CONNECTED.replace(true) { return; }
    app.connect_shutdown(|_| {
        if !lemma_preview::stop_all(Duration::from_secs(2)) { tracing::warn!("math preview: a render did not end at the quit"); }
        if let Some(dir) = PIPELINE.with_borrow(|p| p.as_ref().and_then(|p| p.temp_dir.clone())) && drop_temp_pipeline(&dir) {
            let _ = std::fs::remove_dir_all(&dir);
        }
    });
}
#[rustfmt::skip]
fn drop_temp_pipeline(dir: &Path) -> bool {
    PIPELINE.with_borrow_mut(|p| { let ours = p.as_ref().is_some_and(|p| p.temp_dir.as_deref() == Some(dir)); if ours { *p = None; } ours })
}

#[rustfmt::skip]
impl Pipeline {
    fn lookup(&self, key: u64, bound: usize) -> Option<Delivered> {
        let hit = {
            let mut c = self.cache.borrow_mut();
            if c.max_entries() != bound { c.set_bounds(bound, CACHE_BYTES); }
            c.get(&key).cloned()
        };
        if hit.is_some() { self.st.borrow_mut().hits += 1; }
        hit
    }
    fn request(self: &Rc<Self>, req: Req) -> async_channel::Receiver<Delivered> {
        let (tx, rx) = async_channel::bounded(1);
        let mut s = self.st.borrow_mut();
        s.waiters.push((req.0, tx));
        match s.running {
            Some(k) if k == req.0 => {}
            Some(_) => {
                let k = req.0;
                if let Some(old) = s.queued.replace(req) && old.0 != k { s.waiters.retain(|(wk, _)| *wk != old.0); }
            }
            None => { drop(s); self.start(req); }
        }
        rx
    }
    fn start(self: &Rc<Self>, req: Req) {
        { let mut s = self.st.borrow_mut(); (s.running, s.renders) = (Some(req.0), s.renders + 1); }
        let (prev, job, weak) = (self.previewer.clone(), req.1.clone(), Rc::downgrade(self));
        glib::spawn_future_local(async move {
            let out = gio::spawn_blocking(move || prev.render(&job)).await;
            if let Some(p) = weak.upgrade() { p.finish(req, out.ok()); }
        });
    }
    fn finish(self: &Rc<Self>, req: Req, outcome: Option<Outcome>) {
        self.st.borrow_mut().running = None;
        let mut fkey = req.0;
        let delivered: Delivered = match outcome {
            Some(mut o) => {
                if let Some(root) = &req.2 {
                    self.st.borrow_mut().disk_hashes.insert(root.clone(), o.preamble_hash);
                    let j = &req.1;
                    fkey = cache_key(o.preamble_hash, &j.definitions, &j.kind, &j.formula, j.scale);
                }
                let res = std::mem::replace(&mut o.result, Err(PreviewError::Failed("shown".into())));
                self.st.borrow_mut().last = Some(o);
                Rc::new(res.map(|img| Rc::new(Picture::new(img, req.3))))
            }
            None => Rc::new(Err(PreviewError::Failed("the preview stopped unexpectedly".into()))),
        };
        if delivered.as_ref().as_ref().map_or_else(PreviewError::is_cacheable, |_| true) {
            let bytes = delivered.as_ref().as_ref().map_or(256, |p| p.byte_size());
            self.cache.borrow_mut().insert(fkey, delivered.clone(), bytes);
        }
        self.deliver(&[req.0, fkey], &delivered);
        let next = self.st.borrow_mut().queued.take();
        if let Some(next) = next {
            let cached = self.cache.borrow_mut().get(&next.0).cloned();
            match cached {
                Some(d) => self.deliver(&[next.0], &d),
                None => self.start(next),
            }
        }
    }
    fn deliver(&self, keys: &[u64], delivered: &Delivered) {
        let mine: Vec<_> = {
            let w = &mut self.st.borrow_mut().waiters;
            let (m, rest) = w.drain(..).partition(|(k, _)| keys.contains(k));
            *w = rest; m
        };
        mine.into_iter().for_each(|(_, tx)| { let _ = tx.try_send(delivered.clone()); });
    }
}

struct DocLines<'a>(&'a Document);
#[rustfmt::skip]
impl Lines for DocLines<'_> {
    fn line_count(&self) -> u32 { self.0.line_index().line_count() }
    fn line(&self, i: u32) -> Cow<'_, str> { Cow::Owned(self.0.line_text(i).unwrap_or_default()) }
}
#[rustfmt::skip]
pub fn find_at(doc: &Document, offset: usize, envs: &[String]) -> Option<(Range<usize>, Formula)> {
    let states = doc.line_states.borrow();
    let (line, col) = doc.line_index().position(offset);
    let f = find_formula(states.as_ref()?, &DocLines(doc), Point::new(line, col), envs)?;
    let idx = doc.line_index();
    Some((idx.offset(f.start.line, f.start.col)..idx.offset(f.end.line, f.end.col), f))
}

struct DocInfo(Option<Arc<str>>, u64, String, bool);
struct Remembered(Weak<Document>, u64, Rc<DocInfo>, EditWatch);

#[rustfmt::skip]
fn doc_info(doc: &DocRef) -> Rc<DocInfo> {
    let ver = doc.version();
    if let Some(info) = DOCS.with_borrow(|d| d.get(doc.path()).filter(|r| std::ptr::eq(r.0.as_ptr(), doc.as_ref()) && r.1 == ver).map(|r| r.2.clone())) {
        return info;
    }
    DOC_READS.set(DOC_READS.get() + 1);
    let (info, watch) = doc.with_text(|t| {
        let (p, w) = doc_parts(t);
        let (h, ok) = (p.preamble.map_or(0, preamble_hash), p.preamble.is_some());
        (Rc::new(DocInfo(p.preamble.map(Arc::from), h, p.definitions, ok)), w)
    });
    DOCS.with_borrow_mut(|d| {
        if d.len() >= 32 { d.clear(); }
        d.insert(doc.path().to_path_buf(), Remembered(Rc::downgrade(doc), ver, info.clone(), watch));
    });
    info
}
#[rustfmt::skip]
fn follow_edit(doc: &Document, edit: &TextEdit) {
    if !doc.gtk_lines_match() { return; }
    DOCS.with_borrow_mut(|docs| {
        let Some(k) = docs.get_mut(doc.path()).filter(|r| std::ptr::eq(r.0.as_ptr(), doc) && r.1 == doc.version()) else { return };
        let (l, ls) = { let idx = doc.line_index(); let l = idx.line_of(edit.range.start); (l, idx.line_start(l)) };
        if let Some(t) = doc.line_text(l) && k.3.keeps(&t, ls, edit.range.clone(), &edit.text) {
            k.1 = doc.version() + 1; k.3.follow(edit.range.clone(), edit.text.len());
        }
    });
}
#[rustfmt::skip]
pub(crate) fn parse_doc_magic(doc: &Document) -> lemma_syntax::Magic {
    if let Some(buf) = doc.buffer() && doc.gtk_lines_match() {
        let end = buf.iter_at_line(64).unwrap_or_else(|| buf.end_iter());
        return lemma_syntax::parse_magic(&buf.slice(&buf.start_iter(), &end, true));
    }
    doc.with_text(|t| lemma_syntax::parse_magic(&t[..t.match_indices('\n').nth(63).map_or(t.len(), |(i, _)| i + 1)]))
}
#[rustfmt::skip]
pub fn root_for(state: &WindowState, doc: &DocRef) -> Option<PathBuf> {
    let (path, dir) = (doc.path(), doc.path().parent().unwrap_or(Path::new("/")));
    let index = state.workspace.index.borrow();
    let indexed = index.files.get(path);
    let magic = indexed.map_or_else(|| parse_doc_magic(doc), |f| f.magic.clone());
    if let Some(root) = magic.root.or(magic.subfiles_parent) {
        let mut p = crate::workspace::normalize(&dir.join(root));
        if p.extension().is_none_or(|e| e != "tex") && !p.is_file() {
            let mut s = p.into_os_string(); s.push(".tex"); p = PathBuf::from(s);
        }
        return Some(p);
    }
    if indexed.is_some_and(|f| f.has_documentclass && f.has_begin_document) || doc_info(doc).3 { return Some(path.to_path_buf()); }
    let mut roots: Vec<_> = index.files.iter()
        .filter(|(p, f)| f.has_documentclass && f.has_begin_document && p.as_path() != path)
        .map(|(p, _)| p).filter(|r| index.project_files(r).iter().any(|p| p == path)).collect();
    roots.sort();
    if let Some(r) = roots.first() { return Some((*r).clone()); }
    drop(index);
    state.build.get()?.root().filter(|b| b.parent().is_some_and(|d| path.starts_with(d)))
}
#[rustfmt::skip]
fn scale_for(state: &WindowState, ed: &Editor) -> (f64, f64) {
    let desc = pango::FontDescription::from_string(&state.config.editor.font);
    let sz = f64::from(desc.size()) / f64::from(pango::SCALE);
    let pts = if sz <= 0.0 { 11.0 } else if desc.is_size_absolute() { sz * 0.75 } else { sz };
    let v = ed.view();
    let dev = v.native().and_then(|n| n.surface()).map_or_else(|| f64::from(v.scale_factor()), |s| s.scale()).max(1.0);
    ((1.7 * pts / 11.0).clamp(1.0, 4.0) * dev, dev)
}
#[rustfmt::skip]
fn build_request(state: &WindowState, dir: PathBuf, root: Option<PathBuf>, own: Option<(&Path, Rc<DocInfo>)>, ed: &Editor, p: &Pipeline, f: &Formula) -> Req {
    let ((scale, device_scale), mut defs, mut disk_root) = (scale_for(state, ed), String::new(), None);
    let (source, hash) = match &root {
        Some(r) if own.as_ref().is_some_and(|(p, i)| r.as_path() == *p && i.3) => {
            let i = &own.as_ref().unwrap().1; (PreambleSource::Text(i.0.clone().expect("complete")), i.1)
        }
        Some(r) => {
            let open = state.workspace.get(r);
            match open.as_ref().map(doc_info).filter(|i| i.3) {
                Some(i) => { defs.push_str(&i.2); (PreambleSource::Text(i.0.clone().expect("complete")), i.1) }
                None if open.is_none() => {
                    disk_root = Some(r.clone());
                    let h = p.st.borrow().disk_hashes.get(r).copied()
                        .unwrap_or_else(|| lemma_core::fnv1a64(&[b"unread root", r.as_os_str().as_encoded_bytes()]));
                    (PreambleSource::Root, h)
                }
                None => (PreambleSource::Default, preamble_hash(DEFAULT_PREAMBLE)),
            }
        }
        None => (PreambleSource::Default, preamble_hash(DEFAULT_PREAMBLE)),
    };
    if let Some((_, i)) = &own { defs.push_str(&i.2); }
    let job = Job {
        root: (!matches!(source, PreambleSource::Default)).then_some(root).flatten(),
        dir, preamble: source, definitions: defs, kind: f.kind.clone(), formula: f.text.clone(), scale,
    };
    let key = cache_key(hash, &job.definitions, &job.kind, &job.formula, job.scale);
    Req(key, job, disk_root, device_scale)
}
#[rustfmt::skip]
fn request_for_doc(state: &WindowState, doc: &DocRef, ed: &Editor, p: &Pipeline, f: &Formula) -> Req {
    build_request(state, doc.path().parent().unwrap_or(Path::new("/")).to_path_buf(), root_for(state, doc), Some((doc.path(), doc_info(doc))), ed, p, f)
}

#[rustfmt::skip]
fn provide(state: &Weak<WindowState>, ed: &Weak<Editor>, ctx: &HoverCtx) -> Option<HoverContent> {
    let (state, ed) = (state.upgrade()?, ed.upgrade()?);
    if !state.config.preview.math_hover { return None; }
    let (range, formula) = find_at(&ctx.document, ctx.offset, &state.config.preview.envs)?;
    ctx.set_range(range);
    let p = pipeline(&state);
    let req = request_for_doc(&state, ed.document(), &ed, &p, &formula);
    if let Some(d) = p.lookup(req.0, state.config.preview.cache as usize) {
        return Some(HoverContent::Widget(content_widget(&d, &formula)));
    }
    let rx = p.request(req);
    Some(HoverContent::pending(async move { Some(HoverContent::Widget(content_widget(&rx.recv().await.ok()?, &formula))) }))
}
#[rustfmt::skip]
fn pad(w: &impl IsA<gtk::Widget>, v: i32, h: i32) { w.set_margin_top(v); w.set_margin_bottom(v); w.set_margin_start(h); w.set_margin_end(h); }
#[rustfmt::skip]
fn content_widget(delivered: &Delivered, formula: &Formula) -> gtk::Widget {
    match &**delivered {
        Ok(pic) => { let w = FormulaPicture::with_copy_button(pic.clone(), &formula.text); pad(&w, 4, 4); w.upcast() }
        Err(err) => error_widget(err).upcast(),
    }
}
#[rustfmt::skip]
pub(crate) async fn render_equation(state: &Rc<WindowState>, path: &Path, lines: &[String], label_offset: Option<usize>) -> Option<FormulaPicture> {
    if !state.config.preview.math_hover { return None; }
    let formula = state.workspace.get(path)
        .and_then(|d| find_at(&d, label_offset?, &state.config.preview.envs).map(|(_, f)| f))
        .or_else(|| {
            let text = lines.join("\n");
            let t = text.trim();
            let ok = (t.starts_with("\\begin{") && t.contains("\\end{")) || (t.starts_with("\\[") && t.ends_with("\\]")) || (t.starts_with("$$") && t.ends_with("$$"));
            let env = t.strip_prefix("\\begin{").and_then(|r| r.split_once('}')).map(|(n, _)| n.trim().to_owned());
            (!t.is_empty() && ok).then(|| Formula { kind: lemma_preview::FormulaKind::Display, text: t.to_owned(), start: Point::new(0, 0), end: Point::new(0, 0), env })
        })?;
    let (ed, p) = (state.active_editor()?, pipeline(state));
    let req = match state.workspace.get(path) {
        Some(doc) => request_for_doc(state, &doc, &ed, &p, &formula),
        None => build_request(state, path.parent().unwrap_or(Path::new("/")).to_path_buf(), Some(crate::labels::resolve::project_root(state, path)), None, &ed, &p, &formula),
    };
    let d = match p.lookup(req.0, state.config.preview.cache as usize) { Some(d) => d, None => p.request(req).recv().await.ok()? };
    d.as_ref().as_ref().ok().map(|pic| FormulaPicture::new(pic.clone(), &formula.text))
}
#[rustfmt::skip]
fn wrap_label(text: &str, max_w: i32, classes: &[&str]) -> gtk::Label {
    let l = set!(gtk::Label::new(Some(text)); set_wrap(true), set_wrap_mode(pango::WrapMode::WordChar), set_max_width_chars(max_w), set_xalign(0.0), set_can_focus(false));
    classes.iter().for_each(|c| l.add_css_class(c));
    l
}
#[rustfmt::skip]
fn error_widget(error: &PreviewError) -> gtk::Box {
    let (title, msg, ctx) = match error {
        PreviewError::Tex { message, context, line } => (
            match line { Some(l) if *l > 1 => format!("TeX error on line {l} of the formula"), _ => "TeX error".into() },
            message.clone(), context.clone(),
        ),
        PreviewError::Timeout(_) => ("Preview timed out".into(), error.to_string(), None),
        PreviewError::Missing(_) => ("Cannot run TeX".into(), error.to_string(), None),
        PreviewError::Failed(_) => ("No preview".into(), error.to_string(), None),
    };
    let col = set!(gtk::Box::new(gtk::Orientation::Vertical, 4); set_can_focus(false), add_css_class("lemma-math-error"));
    pad(&col, 2, 2);
    let hdr = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    hdr.append(&set!(gtk::Image::from_icon_name("dialog-warning-symbolic"); add_css_class("warning")));
    hdr.append(&set!(gtk::Label::new(Some(&title)); set_xalign(0.0), add_css_class("heading")));
    col.append(&hdr); col.append(&wrap_label(&msg, 60, &[]));
    if let Some(c) = ctx.filter(|c| !c.is_empty()) { col.append(&wrap_label(&c, 60, &["monospace", "dim-label"])); }
    col
}

#[rustfmt::skip]
mod imp {
    use super::*;
    #[derive(Default)]
    pub struct FormulaPicture { pub picture: RefCell<Option<Rc<Picture>>>, pub copy_button: RefCell<Option<gtk::Button>> }
    #[glib::object_subclass]
    impl ObjectSubclass for FormulaPicture {
        const NAME: &'static str = "LemmaFormulaPicture";
        type Type = super::FormulaPicture;
        type ParentType = gtk::Widget;
        fn class_init(k: &mut Self::Class) { k.set_css_name("lemma-formula"); k.set_accessible_role(gtk::AccessibleRole::Img); }
    }
    impl ObjectImpl for FormulaPicture {
        fn dispose(&self) { if let Some(b) = self.copy_button.take() { b.unparent(); } }
    }
    impl WidgetImpl for FormulaPicture {
        fn request_mode(&self) -> gtk::SizeRequestMode { gtk::SizeRequestMode::ConstantSize }
        fn measure(&self, ori: gtk::Orientation, _: i32) -> (i32, i32, i32, i32) {
            let (w, h) = self.picture.borrow().as_ref().map_or((0.0, 0.0), |p| p.logical_size());
            let horiz = ori == gtk::Orientation::Horizontal;
            let mut sz = (if horiz { w } else { h }).ceil() as i32;
            if let Some(b) = self.copy_button.borrow().as_ref() {
                let bs = b.measure(ori, -1).1;
                sz = if horiz { sz + COPY_GAP + bs } else { sz.max(bs) };
            }
            (sz, sz, -1, -1)
        }
        fn size_allocate(&self, w: i32, h: i32, _: i32) {
            if let Some(b) = self.copy_button.borrow().as_ref() {
                let bw = b.measure(gtk::Orientation::Horizontal, -1).1.min(w);
                let bh = b.measure(gtk::Orientation::Vertical, bw).1.min(h);
                b.size_allocate(&gtk::Allocation::new((w - bw).max(0), 0, bw, bh), -1);
            }
        }
        fn snapshot(&self, snap: &gtk::Snapshot) {
            let Some(pic) = self.picture.borrow().clone() else { return };
            let (widget, (w, h)) = (self.obj(), pic.logical_size());
            let aw = self.copy_button.borrow().as_ref().map_or(widget.width(), |b| (widget.width() - b.width() - COPY_GAP).max(0));
            let rect = graphene::Rect::new(
                ((f64::from(aw) - w) / 2.0).max(0.0).round() as f32,
                ((f64::from(widget.height()) - h) / 2.0).max(0.0).round() as f32,
                w as f32, h as f32,
            );
            let color = widget.color();
            if pic.mask {
                snap.push_mask(gsk::MaskMode::Alpha); snap.append_texture(&pic.texture, &rect); snap.pop();
                snap.append_color(&color, &rect); snap.pop();
            } else {
                let dark = crate::editor::rgba_luminance(&color) > 0.5;
                if dark {
                    let (m, o) = dark_transform();
                    snap.push_color_matrix(&graphene::Matrix::from_float(m), &graphene::Vec4::from_float(o));
                }
                snap.append_texture(&pic.texture, &rect);
                if dark { snap.pop(); }
            }
            if let Some(b) = self.copy_button.borrow().as_ref() { widget.snapshot_child(b, snap); }
        }
    }
}

glib::wrapper! {
    pub struct FormulaPicture(ObjectSubclass<imp::FormulaPicture>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}
#[rustfmt::skip]
impl FormulaPicture {
    pub fn new(picture: Rc<Picture>, source: &str) -> Self {
        let w: Self = glib::Object::builder().property("can-focus", false).property("focusable", false).build();
        w.update_property(&[gtk::accessible::Property::Label(source)]);
        w.imp().picture.replace(Some(picture)); w.queue_resize(); w
    }
    fn with_copy_button(picture: Rc<Picture>, source: &str) -> Self {
        let w = Self::new(picture.clone(), source);
        let btn = set!(icon_button("edit-copy-symbolic", "Copy formula as PNG", &["flat", "circular"]);
            set_can_focus(false), set_focusable(false), set_focus_on_click(false));
        let tex = picture.texture.clone();
        btn.connect_clicked(move |b| {
            let p = gdk::ContentProvider::for_bytes("image/png", &tex.save_to_png_bytes());
            let _ = b.clipboard().set_content(Some(&p));
        });
        btn.set_parent(&w); w.imp().copy_button.replace(Some(btn)); w.queue_resize(); w
    }
    pub fn picture(&self) -> Option<Rc<Picture>> { self.imp().picture.borrow().clone() }
}
#[rustfmt::skip]
fn dark_transform() -> ([f32; 16], [f32; 4]) {
    let mut m = [0.0f32; 16];
    for (i, row) in lemma_pdf::dark::HUE_180.iter().enumerate() {
        for (j, &v) in row.iter().enumerate() { m[j * 4 + i] = -v; }
    }
    m[15] = 1.0;
    (m, [1.0, 1.0, 1.0, 0.0])
}

#[rustfmt::skip]
struct Attached {
    view: glib::WeakRef<TexView>, editor: Weak<Editor>, state: Weak<WindowState>,
    provider: Cell<Option<ProviderId>>, edits: Cell<Option<ObserverId>>,
    live: RefCell<Option<Rc<Live>>>, card: Rc<RefCell<Option<CardWidgets>>>,
}
#[derive(Clone)]
struct CardWidgets(gtk::Box, gtk::Box, gtk::Box, gtk::Label, gtk::Label);
#[rustfmt::skip]
fn attached(view: &TexView) -> Option<Rc<Attached>> { ATTACHED.with_borrow(|all| all.iter().find(|a| a.view.upgrade().as_ref() == Some(view)).cloned()) }

#[rustfmt::skip]
pub fn install(state: &Rc<WindowState>) {
    let toggle = gio::SimpleAction::new_stateful("toggle-live-preview", None, &state.config.preview.live.to_variant());
    toggle.connect_change_state(weak_cb!(state, |st, act, val| {
        let Some(on) = val.and_then(bool::from_variant) else { return };
        act.set_state(&on.to_variant());
        if let Err(e) = st.edit_config_file(|t| lemma_config::set_value(t, "preview", "live", lemma_config::ConfigValue::Bool(on))) {
            tracing::info!("preview.live not saved: {e}");
            let mut cfg = (*st.config.get()).clone(); cfg.preview.live = on; st.set_config(Rc::new(cfg));
        }
    }));
    let tref = toggle.clone();
    state.window.add_action(&toggle);
    crate::app::describe_action("win.toggle-live-preview", "Toggle Live Math Preview", crate::app::ShortcutGroup::Editing, None);
    state.connect_config_changed(move |st, file| {
        if file != ConfigFile::Config { return; }
        let on = st.config.preview.live;
        if tref.state().as_ref().and_then(bool::from_variant) != Some(on) { tref.set_state(&on.to_variant()); }
        for ed in st.editors() { if let Some(a) = attached(ed.view()) { sync_provider(st, &ed, &a); sync_live(st, &a); } }
    });
    if let Some(build) = state.build.get() {
        build.connect_finished(|_| PIPELINE.with_borrow(|p| { if let Some(p) = p { p.st.borrow_mut().disk_hashes.clear(); } }));
    }
}
#[rustfmt::skip]
pub fn attach(state: &Rc<WindowState>, editor: &Rc<Editor>) {
    if !super::completion::is_latex(editor.document().path()) || attached(editor.view()).is_some() { return; }
    let edits = editor.document().connect_edit(|doc, edit, _| follow_edit(doc, edit));
    let a = Rc::new(Attached {
        view: editor.view().downgrade(), editor: Rc::downgrade(editor), state: Rc::downgrade(state),
        provider: Cell::new(None), edits: Cell::new(Some(edits)), live: RefCell::default(), card: Rc::default(),
    });
    ATTACHED.with_borrow_mut(|all| { all.retain(|x| x.view.upgrade().is_some()); all.push(a.clone()); });
    sync_provider(state, editor, &a); sync_live(state, &a);
}
#[rustfmt::skip]
fn sync_provider(state: &Rc<WindowState>, ed: &Rc<Editor>, a: &Attached) {
    let on = state.config.preview.math_hover;
    match a.provider.get() {
        Some(id) if !on => { hover::unregister(ed.view(), id); a.provider.set(None); }
        None if on => {
            let (ws, we) = (Rc::downgrade(state), Rc::downgrade(ed));
            a.provider.set(hover::register(ed.view(), hover::PRIORITY_MATH, move |ctx| provide(&ws, &we, ctx)));
        }
        _ => {}
    }
}
#[rustfmt::skip]
pub fn detach(_state: &Rc<WindowState>, editor: &Rc<Editor>) {
    let closed = editor.document().path().to_path_buf();
    DOCS.with_borrow_mut(|d| { d.remove(&closed); });
    PIPELINE.with_borrow(|p| { if let Some(p) = p { p.st.borrow_mut().disk_hashes.remove(&closed); } });
    let Some(a) = attached(editor.view()) else { return };
    ATTACHED.with_borrow_mut(|all| all.retain(|x| !Rc::ptr_eq(x, &a)));
    if let Some(id) = a.provider.take() { hover::unregister(editor.view(), id); }
    if let Some(id) = a.edits.take() { editor.document().disconnect(id); }
    if let Some(live) = a.live.take() { live.stop(); }
}

#[derive(Default)]
#[rustfmt::skip]
struct LiveState { signals: SignalGroup, vim: Option<(sourceview5::VimIMContext, glib::SignalHandlerId)>, card: Option<Rc<LiveCard>>, epoch: u64 }
#[rustfmt::skip]
struct Live { editor: Weak<Editor>, state: Weak<WindowState>, widgets: Rc<RefCell<Option<CardWidgets>>>, debounce: Debouncer, updating: Debouncer, st: RefCell<LiveState> }
struct LiveCard(
    CardWidgets,
    gtk::TextTag,
    gtk::TextMark,
    gtk::TextMark,
    Cell<i32>,
);

#[rustfmt::skip]
fn clear_box(b: &gtk::Box) { while let Some(c) = b.first_child() { b.remove(&c); } }
#[rustfmt::skip]
fn with_live_card<R>(ed: &Editor, f: impl FnOnce(&LiveCard) -> R) -> Option<R> {
    let card = attached(ed.view())?.live.borrow().clone()?.st.borrow().card.clone()?;
    Some(f(&card))
}
#[rustfmt::skip]
pub fn live_card(ed: &Editor) -> Option<gtk::Widget> { with_live_card(ed, |c| c.0.0.is_visible().then(|| c.0.0.clone().upcast())).flatten() }
#[rustfmt::skip]
pub fn live_content(ed: &Editor) -> Option<(Option<FormulaPicture>, String)> {
    with_live_card(ed, |c| (c.0.1.first_child().and_then(|w| w.downcast::<FormulaPicture>().ok()), if c.0.3.is_visible() { c.0.3.text().to_string() } else { String::new() }))
}
#[rustfmt::skip]
pub fn live_reserved(ed: &Editor) -> Option<(i32, i32)> { with_live_card(ed, |c| c.0.0.is_visible().then(|| (c.4.get(), c.1.pixels_below_lines()))).flatten() }

#[rustfmt::skip]
fn sync_live(state: &Rc<WindowState>, a: &Rc<Attached>) {
    let on = state.config.preview.live;
    if on == a.live.borrow().is_some() { return; }
    if !on { if let Some(l) = a.live.take() { l.stop(); } return; }
    let Some(ed) = a.editor.upgrade() else { return };
    let live = Rc::new(Live {
        editor: Rc::downgrade(&ed), state: a.state.clone(), widgets: a.card.clone(),
        debounce: Debouncer::new(), updating: Debouncer::new(), st: RefCell::default(),
    });
    let (mut sigs, buf) = (SignalGroup::new(), ed.buffer());
    let i1 = buf.connect_changed(weak_cb!(&live, |l, _| { l.place(); l.schedule(); }));
    let i2 = buf.connect_cursor_position_notify(weak_cb!(&live, |l, _| { if !l.cursor_inside() { l.hide(); } l.schedule(); }));
    sigs.push(buf, i1); sigs.push(buf, i2);
    live.st.borrow_mut().signals = sigs;
    live.schedule();
    a.live.replace(Some(live));
}

#[rustfmt::skip]
impl Live {
    fn schedule(self: &Rc<Self>) {
        self.watch_vim();
        let weak = Rc::downgrade(self);
        self.debounce.trigger(LIVE_DELAY, move || { if let Some(l) = weak.upgrade() { l.update(); } });
    }
    fn watch_vim(self: &Rc<Self>) {
        let Some(ed) = self.editor.upgrade() else { return };
        let im = ed.vim();
        let old = { let mut s = self.st.borrow_mut(); if s.vim.as_ref().map(|(o, _)| o) == im.as_ref() { return; } s.vim.take() };
        if let Some((old, id)) = old { old.disconnect(id); }
        if let Some(im) = im {
            let id = im.connect_command_bar_text_notify(weak_cb!(self, |l, _| if l.insert_mode() { l.schedule(); } else { l.hide(); }));
            self.st.borrow_mut().vim = Some((im, id));
        }
    }
    fn insert_mode(&self) -> bool { self.editor.upgrade().is_some_and(|e| e.vim_status().is_none_or(|s| matches!(s.mode, VimMode::Insert | VimMode::Replace))) }
    fn formula_at_cursor(&self) -> Option<(Range<usize>, Formula)> {
        let (ed, st) = (self.editor.upgrade()?, self.state.upgrade()?);
        let (doc, cur, envs) = (ed.document(), ed.cursor_offset(), &st.config.preview.envs);
        find_at(doc, cur, envs).or_else(|| find_at(doc, hover::char_before(&ed, cur)?, envs))
    }
    fn cursor_inside(&self) -> bool {
        let Some(ed) = self.editor.upgrade() else { return false };
        let card = self.st.borrow().card.clone();
        let Some(c) = card.filter(|c| c.0.0.is_visible()) else { return true };
        let buf = ed.buffer();
        let cur = buf.iter_at_mark(&buf.get_insert());
        buf.iter_at_mark(&c.2) <= cur && cur <= buf.iter_at_mark(&c.3)
    }
    fn update(self: &Rc<Self>) {
        let (Some(ed), Some(st)) = (self.editor.upgrade(), self.state.upgrade()) else { return };
        if !st.config.preview.live || !self.insert_mode() || !ed.view().is_mapped() { return self.hide(); }
        let Some((range, formula)) = self.formula_at_cursor() else { return self.hide() };
        let p = pipeline(&st);
        let req = request_for_doc(&st, ed.document(), &ed, &p, &formula);
        let epoch = { let mut s = self.st.borrow_mut(); s.epoch += 1; s.epoch };
        if let Some(d) = p.lookup(req.0, st.config.preview.cache as usize) { return self.show(&range, &formula, &d); }
        self.clear_updating();
        let weak = Rc::downgrade(self);
        self.updating.trigger(Duration::from_millis(250), move || {
            let Some(l) = weak.upgrade() else { return };
            let card = { let s = l.st.borrow(); (s.epoch == epoch).then(|| s.card.clone()).flatten() };
            if let Some(c) = card && c.0.0.is_visible() { c.0.4.set_visible(true); l.place(); }
        });
        let (rx, weak) = (p.request(req), Rc::downgrade(self));
        glib::spawn_future_local(async move {
            let Ok(d) = rx.recv().await else { return };
            let Some(l) = weak.upgrade().filter(|l| l.st.borrow().epoch == epoch) else { return };
            l.clear_updating();
            match l.formula_at_cursor() {
                Some((now, f)) if now.start == range.start && f.text == formula.text => l.show(&now, &f, &d),
                Some(_) => {}
                None => l.hide(),
            }
        });
    }
    fn clear_updating(&self) {
        self.updating.cancel();
        let card = self.st.borrow().card.clone();
        if let Some(c) = card && c.0.4.is_visible() { c.0.4.set_visible(false); }
    }
    fn show(&self, range: &Range<usize>, formula: &Formula, delivered: &Delivered) {
        self.clear_updating();
        let Some(ed) = self.editor.upgrade() else { return };
        let (view, buf) = (ed.view(), ed.buffer());
        let (Some(start), Some(end)) = (ed.iter_near(range.start), ed.iter_near(range.end)) else { return };
        let existing_card = self.st.borrow().card.clone();
        let c = existing_card.unwrap_or_else(|| {
            let existing_w = self.widgets.borrow().clone();
            let w = existing_w.unwrap_or_else(|| {
                let w = card_widgets();
                view.add_overlay(&w.0, 0, 0);
                self.widgets.replace(Some(w.clone()));
                w
            });
            clear_box(&w.1);
            let tag = buf.tag_table().lookup(LIVE_TAG).unwrap_or_else(|| {
                let t = gtk::TextTag::new(Some(LIVE_TAG)); buf.tag_table().add(&t); t
            });
            let card = Rc::new(LiveCard(w, tag, buf.create_mark(None, &start, true), buf.create_mark(None, &end, false), Cell::new(-1)));
            self.st.borrow_mut().card = Some(card.clone());
            card
        });
        if !(c.0.0.is_visible() && buf.iter_at_mark(&c.2) == start) { clear_box(&c.0.1); }
        buf.move_mark(&c.2, &start); buf.move_mark(&c.3, &end);
        match &**delivered {
            Ok(pic) => {
                clear_box(&c.0.1); c.0.1.append(&FormulaPicture::new(pic.clone(), &formula.text));
                c.0.1.set_opacity(1.0); c.0.1.set_visible(true);
                c.0.2.set_visible(false); c.0.3.set_visible(false); c.0.0.remove_css_class("has-error");
            }
            Err(e) => {
                let stale = c.0.1.first_child().is_some();
                c.0.1.set_visible(stale); c.0.1.set_opacity(0.45);
                c.0.3.set_text(&e.to_string()); c.0.3.set_visible(true);
                c.0.2.set_margin_top(if stale { 0 } else { 6 }); c.0.2.set_visible(true); c.0.0.add_css_class("has-error");
            }
        }
        c.0.0.set_visible(true);
        self.place();
    }
    fn place(&self) {
        let Some(ed) = self.editor.upgrade() else { return };
        let card = self.st.borrow().card.clone();
        let Some(c) = card.filter(|c| c.0.0.is_visible()) else { return };
        let (view, buf) = (ed.view(), ed.buffer());
        let (start, end) = (buf.iter_at_mark(&c.2), buf.iter_at_mark(&c.3));
        let line = end.line();
        let card_w = c.0.0.measure(gtk::Orientation::Horizontal, -1).1;
        let reserved = c.0.0.measure(gtk::Orientation::Vertical, -1).1 + 2 * LIVE_GAP;
        if c.4.get() != line || c.1.pixels_below_lines() != reserved {
            super::remove_tag_everywhere(buf, &c.1);
            let ls = buf.iter_at_line(line).unwrap_or(end);
            let mut le = ls;
            if !le.ends_line() { le.forward_to_line_end(); }
            le.forward_char();
            c.1.set_pixels_below_lines(reserved); buf.apply_tag(&c.1, &ls, &le); c.4.set(line);
        }
        let mut last = end;
        if !last.ends_line() { last.forward_to_line_end(); }
        let (rect, vis, min_x) = (view.iter_location(&last), view.visible_rect(), view.left_margin());
        let max_x = (vis.x() + vis.width() - card_w - view.right_margin()).max(min_x);
        view.move_overlay(&c.0.0, view.iter_location(&start).x().clamp(min_x, max_x), rect.y() + rect.height() + LIVE_GAP);
    }
    fn hide(&self) {
        self.debounce.cancel(); self.st.borrow_mut().epoch += 1; self.clear_updating();
        let Some(ed) = self.editor.upgrade() else { return };
        let Some(c) = self.st.borrow().card.clone() else { return };
        clear_box(&c.0.1); c.0.2.set_visible(false); c.0.3.set_visible(false); c.0.0.remove_css_class("has-error");
        if c.0.0.is_visible() { c.0.0.set_visible(false); super::remove_tag_everywhere(ed.buffer(), &c.1); c.4.set(-1); }
    }
    fn stop(&self) {
        self.debounce.cancel(); self.updating.cancel(); self.hide();
        let mut s = std::mem::take(&mut *self.st.borrow_mut());
        s.signals.clear();
        if let Some((im, id)) = s.vim { im.disconnect(id); }
        if let (Some(ed), Some(c)) = (self.editor.upgrade(), s.card) {
            let buf = ed.buffer();
            for m in [&c.2, &c.3] { if !m.is_deleted() { buf.delete_mark(m); } }
            super::remove_spacing_tag(buf, &c.1);
        }
    }
}

#[rustfmt::skip]
fn card_widgets() -> CardWidgets {
    let frame = set!(gtk::Box::new(gtk::Orientation::Vertical, 4);
        set_can_focus(false), set_can_target(false), set_visible(false), add_css_class("card"), add_css_class(LIVE_CSS_CLASS));
    let picture = set!(gtk::Box::new(gtk::Orientation::Horizontal, 0); add_css_class("lemma-math-live-picture"));
    pad(&picture, 6, 10);
    let error_row = set!(gtk::Box::new(gtk::Orientation::Horizontal, 6); set_visible(false));
    pad(&error_row, 6, 10);
    let error = set!(wrap_label("", 70, &["caption", "error"]); set_visible(false));
    error_row.append(&set!(gtk::Image::from_icon_name("dialog-warning-symbolic"); set_valign(gtk::Align::Start), add_css_class("warning")));
    error_row.append(&error);
    let updating = set!(gtk::Label::new(Some("Updating…"));
        set_xalign(0.0), set_margin_start(10), set_margin_end(10), set_margin_bottom(6),
        set_visible(false), add_css_class("caption"), add_css_class("dim-label"));
    frame.append(&picture); frame.append(&error_row); frame.append(&updating);
    CardWidgets(frame, picture, error_row, error, updating)
}

#[rustfmt::skip]
pub async fn run_demo(state: Rc<WindowState>) -> Result<(), String> {
    use crate::testmode::{wait_for_frames, wait_until};
    let ed = state.active_editor().ok_or("--demo math-preview needs a document")?;
    let doc = ed.document().clone();
    wait_until(Duration::from_secs(20), "the scanner states", || doc.has_line_states()).await?;
    let t0 = Instant::now();
    while root_for(&state, &doc).is_none() && t0.elapsed() < Duration::from_secs(5) { glib::timeout_future(Duration::from_millis(50)).await; }
    let (text, envs) = (doc.text(), state.config.preview.envs.clone());
    let needles: Vec<String> = std::env::var("LEMMA_DEMO_FORMULA").map(|w| vec![w])
        .unwrap_or_else(|_| ["\\begin{tikzcd}", "\\[", "\\begin{align", "\\begin{equation", "$"].map(String::from).into());
    let (off, range, _) = needles.iter().find_map(|n| {
        text.match_indices(n.as_str()).find_map(|(at, _)| { let i = (at + n.len()).min(text.len()); find_at(&doc, i, &envs).map(|(r, f)| (i, r, f)) })
    }).ok_or("the document has no formula to preview")?;
    let view = ed.view().clone();
    let iter = ed.iter_near(range.start).ok_or("no such place")?;
    view.scroll_to_iter(&mut iter.clone(), 0.0, true, 0.0, 0.62);
    ed.place_cursor_at(off); view.grab_focus();
    wait_for_frames(&state.window, 2).await;
    let pt = (range.start..range.end).find(|&o| {
        text.is_char_boundary(o) && !matches!(text.as_bytes()[o], b'\\' | b'[' | b'$' | b'\n' | b' ') && o > off.saturating_sub(1)
    }).unwrap_or(off);
    if !hover::show_at(&ed, pt, Trigger::Pointer) { return Err("no hover at the formula".into()); }
    wait_until(Duration::from_secs(60), "the rendered formula", || {
        hover::shown_widget(&view).is_some_and(|w| w.is::<FormulaPicture>() || w.has_css_class("lemma-math-error"))
    }).await?;
    let shown = hover::shown_widget(&view).ok_or("the popover went away")?;
    if !shown.is::<FormulaPicture>() {
        let (mut msgs, mut ch) = (Vec::new(), shown.first_child());
        while let Some(c) = ch { if let Some(l) = c.downcast_ref::<gtk::Label>() { msgs.push(l.text().to_string()); } ch = c.next_sibling(); }
        return Err(format!("the preview failed: {}", msgs.join(" ")));
    }
    wait_for_frames(&state.window, 2).await;
    if let Some(o) = last_outcome() {
        println!("math-preview: {:?} route={:?} format_built={} total={:?} tex={:?}", o.engine, o.route, o.format_built, o.total_time, o.tex_time);
    }
    Ok(())
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::*;
    #[test]
    fn the_dark_transform_swaps_black_and_white_and_keeps_hues() {
        let (m, o) = dark_transform();
        let apply = |c: [f32; 3]| std::array::from_fn::<_, 3, _>(|i| (0..3).map(|j| m[j * 4 + i] * c[j]).sum::<f32>() + o[i]);
        let close = |a: [f32; 3], b: [f32; 3]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 0.01);
        assert!(close(apply([0.0; 3]), [1.0; 3]) && close(apply([1.0; 3]), [0.0; 3]));
        let red = apply([0.8, 0.1, 0.1]);
        assert!(red[0] > red[1] && red[0] > red[2] && m[15] == 1.0);
    }
}
