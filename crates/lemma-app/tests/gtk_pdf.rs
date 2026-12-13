//! The PDF preview, builds and diagnostics (WP1.6 acceptance, ARCHITECTURE §6 and §10.7):
//! `--demo pdf`, scrolling cost and the cache cap, reload anchors (also when the page sizes of a
//! rebuild come after it showed), an unchanged PDF that is not reloaded, anchored zoom (zooming
//! out renders the new pages once, at the new scale; pages in bands or tiles are rendered whole
//! once they are one bitmap, and over several notches keep the scale of their first bands, which
//! are all drawn), large pages in full-width bands (the band below the view rendered ahead,
//! search highlights and dark mode over bands), Fit Page and 100%, handing the PDF to another
//! application, dark mode, save → build → diagnostics (and a build with nothing to do, the PDF
//! copied next to the root, the precompiled preamble), stopping a build, and SyncTeX in both
//! directions (also after a memory trim); with a fake latexmk, the build toasts, a latexmk that
//! is not installed, and Clean Build Files and Rebuild.
//!
//! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_pdf`. The scrolling and
//! demo tests need `target/fixtures/pdf50.pdf` (`scripts/build-fixtures.sh`); the build tests
//! need latexmk, except those with the fake one. Tests whose prerequisites are missing print
//! `SKIP` and pass.

mod broadway_input;
mod common;

use common::Canonical as _;

use adw::prelude::*;
use gtk::{gdk, graphene};
use lemma_app::build_ui::{self, LATEXMK_MISSING, Reason};
use lemma_app::diagnostics_panel::{ERROR_CATEGORY, ERROR_TAG};
use lemma_app::pdf::pdf_view::{self, PdfView};
use lemma_app::window::WindowState;
use lemma_app::workspace::Workspace;
use lemma_build::{BuildStatus, PdfStamp};
use lemma_config::Config;
use lemma_core::{ProjectRoot, Severity};
use lemma_pdf::PageKey;
use sourceview5::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime};

fn main() -> ExitCode {
    if broadway_input::is_child() {
        return common::run(&[(pdf_m3::REAL_CHILD, pdf_m3::real_keys_child)]);
    }
    let mut tests: Vec<common::Test> = vec![
        ("demo_snapshot_shows_three_pages", demo_snapshot),
        ("scrolling_pdf50_is_fast_and_bounded", scrolling_pdf50),
        ("reload_keeps_the_scroll_anchor", reload_keeps_anchor),
        (
            "pages_resized_by_a_rebuild_keep_the_anchor",
            resized_pages_keep_the_anchor,
        ),
        ("an_unchanged_pdf_is_not_reloaded", unchanged_pdf),
        ("ctrl_wheel_zoom_is_anchored_at_the_pointer", anchored_zoom),
        (
            "zoom_out_renders_at_the_live_scale",
            zoom_out_renders_at_the_live_scale,
        ),
        (
            "zoom_out_of_tiles_renders_whole_pages",
            zoom_out_of_tiles_renders_whole_pages,
        ),
        (
            "zoom_out_in_notches_keeps_one_scale_of_bands",
            zoom_out_in_notches_keeps_one_scale_of_bands,
        ),
        (
            "large_pages_are_drawn_from_full_width_bands",
            large_pages_in_bands,
        ),
        ("fit_page_and_100_percent", fit_page_and_100_percent),
        ("the_pdf_is_handed_to_other_apps", pdf_handed_to_other_apps),
        ("dark_mode_toggle_inverts_the_pages", dark_toggle),
        (
            "forward_search_scrolls_to_and_flashes_the_box",
            forward_search,
        ),
        (
            "forward_searches_in_a_row_answer_each_its_own",
            forward_searches_in_a_row,
        ),
        (
            "forward_answers_go_with_the_search_they_answer",
            forward_answers_match_their_searches,
        ),
        ("ctrl_click_opens_the_source_line", inverse_search),
        ("the_sync_buttons_sync_both_ways", sync_buttons),
        (
            "forward_search_shows_a_hidden_pane",
            forward_search_shows_the_pane,
        ),
        (
            "follow_cursor_searches_after_the_cursor_rests",
            follow_cursor,
        ),
        ("save_builds_and_shows_diagnostics", save_build_diagnostics),
        ("stop_cancels_a_running_build", stop_cancels),
        ("build_toasts_replace_each_other", build_toasts_replace),
        (
            "f5_without_a_main_document_asks_and_cancel_says_nothing",
            f5_asks_for_the_main_document,
        ),
        ("a_missing_latexmk_is_explained_once", missing_latexmk),
        ("clean_build_files_and_rebuild", clean_and_rebuild),
        (
            "rstex_builds_in_window_and_renders_pdf",
            rstex_builds_in_window,
        ),
        (
            "a_stop_reaches_a_build_that_just_started",
            a_stop_reaches_a_build_that_just_started,
        ),
        (
            "a_timed_out_build_names_its_own_timeout",
            a_timed_out_build_names_its_own_timeout,
        ),
        (
            "tab_switches_without_a_pdf_detect_the_root_once",
            tab_switches_detect_once,
        ),
        (
            "a_root_written_on_disk_is_found_on_the_next_tab_switch",
            root_written_on_disk,
        ),
    ];
    tests.extend_from_slice(regress_c::TESTS);
    tests.extend_from_slice(pdf_m3::TESTS);
    if std::env::args().any(|a| a == "--ignored" || a == "--include-ignored") {
        tests.extend_from_slice(pdf_m3::IGNORED);
    }
    common::run(&tests)
}

/// While no PDF is shown, each tab switch looks for the PDF of an earlier build, which needs
/// the active document's root (detected on the jobs thread from a copy of every document). A
/// tab whose detection was made from the documents as they are runs none again; an edit makes
/// the next switch detect again; and a PDF that appears is still found.
fn tab_switches_detect_once() {
    let dir = copy_proj("tab-detect", false);
    let state = window(&dir, config());
    let main = open(&state, &dir.join("main.tex"));
    let chapter = open(&state, &dir.join("chapters/yoneda.tex"));
    let build = state.build.get().unwrap();
    let settle = || common::pump_for(Duration::from_millis(150));
    let switch = |n: usize| {
        for _ in 0..n {
            state.select_editor(&main);
            settle();
            state.select_editor(&chapter);
            settle();
        }
    };
    // Both tabs once with both documents open.
    switch(1);
    let detections = build.detections();
    switch(3);
    assert_eq!(
        build.detections(),
        detections,
        "switches that changed nothing"
    );
    main.buffer().insert_at_cursor("x");
    switch(1);
    assert_eq!(
        build.detections(),
        detections + 2,
        "after an edit, once per tab"
    );
    switch(2);
    assert_eq!(build.detections(), detections + 2);
    let controller = state.pdf.get().unwrap();
    assert_eq!(controller.requested_pdf(), None);
    let src = common::fixtures().join("proj");
    for file in ["main.pdf", "main.synctex.gz"] {
        std::fs::copy(src.join(file), dir.join(file)).unwrap();
    }
    state.select_editor(&main);
    common::pump_until(TIMEOUT, || controller.requested_pdf().is_some());
    assert_eq!(controller.requested_pdf(), Some(dir.join("main.pdf")));
    assert_eq!(build.detections(), detections + 2);
}

/// A tab switch that found no root keeps no detection: once another program (a checkout,
/// another editor) puts the `\input` of the active chapter back into the main document, the
/// next switch finds it and shows the PDF an earlier build left. None of it is open in Lemma.
fn root_written_on_disk() {
    let dir = copy_proj("tab-detect-disk", true);
    let main = std::fs::read_to_string(dir.join("main.tex")).unwrap();
    let input = "\\input{chapters/yoneda}\n";
    assert!(main.contains(input));
    std::fs::write(dir.join("main.tex"), main.replace(input, "")).unwrap();
    std::fs::write(dir.join("chapters/other.tex"), "Another chapter.\n").unwrap();
    let state = window(&dir, config());
    let other = open(&state, &dir.join("chapters/other.tex"));
    let chapter = open(&state, &dir.join("chapters/yoneda.tex"));
    let build = state.build.get().unwrap();
    let controller = state.pdf.get().unwrap();
    let switch = || {
        state.select_editor(&other);
        common::pump_for(Duration::from_millis(150));
        state.select_editor(&chapter);
        common::pump_for(Duration::from_millis(150));
    };
    switch();
    switch();
    assert_eq!(controller.requested_pdf(), None, "no root yet");
    let detections = build.detections();
    std::fs::write(dir.join("main.tex"), &main).unwrap();
    switch();
    common::pump_until(TIMEOUT, || controller.requested_pdf().is_some());
    assert_eq!(controller.requested_pdf(), Some(dir.join("main.pdf")));
    assert!(build.detections() > detections);
}

const TIMEOUT: Duration = Duration::from_secs(20);
const BUILD_TIMEOUT: Duration = Duration::from_secs(180);

fn repo() -> PathBuf {
    common::manifest_dir().join("../..")
}

/// `target/fixtures/pdf50.pdf`, if `scripts/build-fixtures.sh` has run.
fn pdf50() -> Option<PathBuf> {
    let pdf = repo().join("target/fixtures/pdf50.pdf");
    if pdf.is_file() {
        Some(pdf.canonical().expect("canonical fixture path"))
    } else {
        println!(
            "  SKIP: {} is missing; run scripts/build-fixtures.sh",
            pdf.display()
        );
        None
    }
}

fn have_latexmk() -> bool {
    let found = Command::new("latexmk")
        .arg("-v")
        .output()
        .is_ok_and(|o| o.status.success());
    if !found {
        println!("  SKIP: latexmk is not installed");
    }
    found
}

/// A copy of `tests/fixtures/proj` (sources, plus the built PDF and SyncTeX file if `with_pdf`).
fn copy_proj(name: &str, with_pdf: bool) -> PathBuf {
    let dir = common::temp_dir(name);
    let src = common::fixtures().join("proj");
    std::fs::create_dir_all(dir.join("chapters")).unwrap();
    let mut files = vec!["main.tex", "refs.bib", "chapters/yoneda.tex"];
    if with_pdf {
        files.extend(["main.pdf", "main.synctex.gz"]);
    }
    for file in files {
        std::fs::copy(src.join(file), dir.join(file)).unwrap();
    }
    dir.canonical().unwrap()
}

fn config() -> Config {
    let mut config = Config::default();
    config.build.on_save = false;
    config
}

fn window(dir: &Path, config: Config) -> Rc<WindowState> {
    let workspace = Workspace::new(ProjectRoot::new(dir).unwrap());
    let state = WindowState::new(
        &common::application(),
        Rc::new(config),
        None,
        workspace,
        false,
    );
    state.window.present();
    common::pump_until(TIMEOUT, || state.window.is_mapped());
    state
}

fn open(state: &Rc<WindowState>, path: &Path) -> Rc<lemma_app::editor::Editor> {
    glib::MainContext::default()
        .block_on(state.open_file(path))
        .expect("open the document")
}

/// Activates a window action (`win.…`), as its accelerator or button does.
fn activate(state: &WindowState, action: &str) {
    WidgetExt::activate_action(&state.window, action, None).expect("the action exists");
}

fn view(state: &WindowState) -> PdfView {
    state.pdf.get().expect("a PDF controller").view().clone()
}

/// Waits until a PDF is shown and every visible page is drawn from a current bitmap.
fn wait_for_pages(state: &WindowState) {
    let view = view(state);
    common::pump_until(TIMEOUT, || {
        let visible = view.visible_pages();
        view.page_count() > 0
            && view.render_scale_q() > 0
            && !visible.is_empty()
            && visible.clone().all(|p| view.is_page_rendered(p))
    });
}

/// Draws a real frame and returns `widget`'s render node from it. (A widget's cached node is
/// dropped whenever it queues a redraw, so it is taken right after the paint.)
fn next_frame_node(widget: &impl IsA<gtk::Widget>) -> gtk::gsk::RenderNode {
    let widget = widget.as_ref().clone();
    let clock = widget.frame_clock().expect("the widget is realized");
    let node = Rc::new(RefCell::new(None));
    let (target, slot) = (widget.clone(), node.clone());
    let handler = clock.connect_after_paint(move |_| {
        if slot.borrow().is_none() {
            let paintable = gtk::WidgetPaintable::new(Some(&target));
            let snapshot = gtk::Snapshot::new();
            let (w, h) = (f64::from(target.width()), f64::from(target.height()));
            paintable.snapshot(&snapshot, w, h);
            slot.replace(snapshot.to_node());
        }
    });
    widget.queue_draw();
    common::pump_until(TIMEOUT, || node.borrow().is_some());
    clock.disconnect(handler);
    node.take().expect("a render node")
}

/// Renders `widget`'s next frame with the cairo renderer; returns BGRA pixels.
fn render(widget: &impl IsA<gtk::Widget>) -> (i32, i32, Vec<u8>) {
    let (width, height) = (widget.as_ref().width(), widget.as_ref().height());
    let node = next_frame_node(widget);
    let renderer = gtk::gsk::CairoRenderer::new();
    renderer.realize(None).expect("a cairo renderer");
    let viewport = graphene::Rect::new(0.0, 0.0, width as f32, height as f32);
    let texture = renderer.render_texture(&node, Some(&viewport));
    renderer.unrealize();
    let stride = width as usize * 4;
    let mut pixels = vec![0; stride * height as usize];
    texture.download(&mut pixels, stride);
    (width, height, pixels)
}

/// With `LEMMA_TEST_SNAPSHOTS=dir`, saves the window's next frame as `dir/name.png` for review.
fn review_snapshot(state: &WindowState, name: &str) {
    let Some(dir) = std::env::var_os("LEMMA_TEST_SNAPSHOTS") else {
        return;
    };
    let path = PathBuf::from(dir).join(format!("{name}.png"));
    // Two frames first, so transitions have finished (Broadway paints about once a second).
    let saved = glib::MainContext::default().block_on(async {
        lemma_app::testmode::wait_for_frames(&state.window, 2).await;
        lemma_app::testmode::snapshot_next_frame(&state.window, &path).await
    });
    match saved {
        Ok(_) => println!("  snapshot {}", path.display()),
        Err(e) => println!("  snapshot {name} failed: {e}"),
    }
}

/// Mean of the colour channels of a BGRA pixel.
fn lightness(pixels: &[u8], width: i32, x: i32, y: i32) -> f64 {
    let i = (y as usize * width as usize + x as usize) * 4;
    f64::from(u16::from(pixels[i]) + u16::from(pixels[i + 1]) + u16::from(pixels[i + 2])) / 3.0
}

/// Acceptance: `--demo pdf --snapshot` shows three pages.
fn demo_snapshot() {
    if pdf50().is_none() {
        return;
    }
    let dir = common::temp_dir("demo");
    let png = dir.join("demo.png");
    let output = Command::new(env!("CARGO_BIN_EXE_lemma"))
        .arg(repo().join("target/fixtures/pdf50.tex"))
        .args(["--demo", "pdf", "--quit-after-ms", "1", "--snapshot"])
        .arg(&png)
        .env("LEMMA_CONFIG", "/dev/null")
        .output()
        .expect("run lemma");
    let stdout = String::from_utf8_lossy(&output.stdout);
    print!("{stdout}");
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "lemma failed: {:?}", output.status);
    assert!(stdout.contains("showing pages 1–3"), "{stdout}");

    let texture = gdk::Texture::from_filename(&png).expect("the PNG loads");
    let (width, height) = (texture.width(), texture.height());
    let mut pixels = vec![0; width as usize * height as usize * 4];
    texture.download(&mut pixels, width as usize * 4);
    // Scan down the middle of the PDF pane (the right 45 % of the window) and count the pages:
    // long runs of rows that are not the backdrop beside the pages. Between two pages lies the
    // backdrop with the pages' shadows on it, which on a light backdrop (the light colour
    // scheme) are darker than it by more than a row of small text is: so a gap is six rows or
    // more that are the backdrop's or a little darker, and fewer such rows are text in a page.
    let x = (f64::from(width) * 0.775) as i32;
    let backdrop = lightness(&pixels, width, width - 40, height / 2);
    let mut pages = 0;
    let (mut page_rows, mut gap_rows) = (0, 0);
    for y in 100..height - 40 {
        let row = lightness(&pixels, width, x, y);
        if row <= backdrop + 8.0 && row >= backdrop - 48.0 {
            gap_rows += 1;
            if gap_rows == 6 {
                if page_rows > 100 {
                    pages += 1;
                }
                page_rows = 0;
            }
        } else {
            gap_rows = 0;
            page_rows += 1;
        }
    }
    if page_rows > 100 {
        pages += 1;
    }
    println!("  {pages} pages in the snapshot (backdrop lightness {backdrop:.0})");
    assert_eq!(pages, 3);
}

/// Acceptance: scrolling pdf50 never takes 16 ms to draw a frame of the view, and the texture
/// cache stays within its cap (the cache also debug-asserts it on every insert).
fn scrolling_pdf50() {
    let Some(pdf) = pdf50() else {
        return;
    };
    let dir = common::temp_dir("scroll");
    let state = window(&dir, config());
    let controller = state.pdf.get().unwrap();
    controller.open(&pdf);
    wait_for_pages(&state);
    let view = view(&state);
    assert_eq!(view.page_count(), 50);
    let cap = view.cache_cap();
    assert_eq!(cap, 48 << 20);
    view.reset_snapshot_time();
    let content = view.layout().unwrap().content_size(view.zoom()).1;
    let step = f64::from(view.height()) * 0.8;
    let (mut y, mut steps, mut peak) = (0.0, 0, 0);
    while y < content {
        view.set_scroll_position(0.0, y);
        wait_for_pages(&state);
        // Real frames are slow offscreen (Broadway paints about once a second), so every third
        // position is drawn; the snapshot timing covers those frames.
        if steps % 3 == 0 {
            next_frame_node(&view);
        }
        peak = peak.max(view.cache_used());
        assert!(view.cache_used() <= cap, "the cache exceeds its cap");
        y += step;
        steps += 1;
    }
    let worst = view.max_snapshot_time();
    println!(
        "  {steps} scroll steps; slowest view snapshot {worst:?}; cache peak {:.1} MiB",
        peak as f64 / f64::from(1 << 20)
    );
    assert!(worst > Duration::ZERO, "the view was drawn");
    assert!(worst < Duration::from_millis(16), "a frame took {worst:?}");
    assert!(
        peak > 40 << 20,
        "scrolling 50 pages fills most of the cache"
    );

    // Hiding the pane gives back everything except what is on screen.
    state.pdf_pane.set_visible(false);
    let visible = view.visible_pages().len();
    assert!(
        view.cache_used() <= visible * (2 << 20),
        "{} bytes left",
        view.cache_used()
    );
    state.window.destroy();
}

/// Acceptance: after a rebuild (a new generation of the same PDF) the anchor is kept within
/// 1 px, also when zoomed; a shorter document clamps the anchor to its last page.
fn reload_keeps_anchor() {
    let Some(pdf50) = pdf50() else {
        return;
    };
    let dir = copy_proj("reload", true);
    // One PDF path throughout, rebuilt in place (another path is another document).
    let pdf = dir.join("preview.pdf");
    std::fs::copy(&pdf50, &pdf).unwrap();
    let state = window(&dir, config());
    let controller = state.pdf.get().unwrap();
    controller.open(&pdf);
    wait_for_pages(&state);
    let view = view(&state);

    let reload = |path: &Path| {
        let before = controller.generation().unwrap();
        controller.open(path);
        common::pump_until(TIMEOUT, || controller.generation() > Some(before));
        common::pump_for(Duration::from_millis(50));
    };
    for zoom in [None, Some(1.3)] {
        if let Some(zoom) = zoom {
            view.set_zoom(zoom, None);
        }
        view.set_scroll_position(17.0, 12_345.6);
        let before = view.scroll_position();
        let anchor = pdf_view::anchor_of(&view).unwrap();
        reload(&pdf);
        let after = view.scroll_position();
        println!(
            "  zoom {:.2}: {before:?} -> {after:?} ({anchor:?})",
            view.zoom()
        );
        assert!((after.1 - before.1).abs() <= 1.0, "{before:?} -> {after:?}");
        assert!((after.0 - before.0).abs() <= 1.0, "{before:?} -> {after:?}");
        assert_eq!(pdf_view::anchor_of(&view).unwrap().page, anchor.page);
        wait_for_pages(&state);
    }

    // Page 30 of 50 becomes the last page of a 5-page document.
    view.goto_page(30);
    std::fs::copy(dir.join("main.pdf"), &pdf).unwrap();
    reload(&pdf);
    assert_eq!(view.page_count(), 5);
    let anchor = pdf_view::anchor_of(&view).unwrap();
    assert_eq!(anchor.page, 4);
    wait_for_pages(&state);
    state.window.destroy();
}

/// A rebuild with as many pages shows at once with the page sizes of the generation before;
/// once the PDF thread has read the new ones, the view lays them out keeping its anchor (a page
/// above it that grew moves nothing in view), and the strip's thumbnail rows take them.
fn resized_pages_keep_the_anchor() {
    let dir = common::temp_dir("resized");
    let pdf = dir.join("doc.pdf");
    let mut sizes = vec![(595.0, 842.0); 30];
    common::write_pdf(&pdf, &sizes, &[]);
    let state = window(&dir, config());
    state.pdf_sidebar.split.set_show_sidebar(true);
    let controller = state.pdf.get().unwrap();
    controller.open(&pdf);
    wait_for_pages(&state);
    let view = view(&state);
    view.goto_page(12);
    wait_for_pages(&state);
    let (x, y) = view.scroll_position();
    view.set_scroll_position(x, y + 123.0);
    common::pump_until(TIMEOUT, || {
        lemma_app::pdf::sidebar::thumbnail_page_sizes(&state)
            .iter()
            .any(|(page, _)| *page == 13)
    });
    let anchor = pdf_view::anchor_of(&view).unwrap();
    // The page above the anchor's grows, the one below it shrinks.
    sizes[11] = (595.0, 1400.0);
    sizes[13] = (420.0, 600.0);
    common::write_pdf(&pdf, &sizes, &[]);
    let generation = controller.generation();
    let updates = view.page_size_updates();
    controller.open(&pdf);
    common::pump_until(TIMEOUT, || {
        controller.generation() > generation
            && view.layout().is_some_and(|layout| layout.sizes() == sizes)
    });
    assert!(
        view.page_size_updates() > updates,
        "the rebuild showed with the old sizes, which the new ones replaced"
    );
    let after = pdf_view::anchor_of(&view).unwrap();
    println!("  {anchor:?} -> {after:?}");
    assert_eq!(after.page, anchor.page);
    assert!(
        (after.frac - anchor.frac).abs() < 1e-6,
        "{anchor:?} -> {after:?}"
    );
    common::pump_until(TIMEOUT, || {
        lemma_app::pdf::sidebar::thumbnail_page_sizes(&state)
            .iter()
            .all(|(page, size)| *size == sizes[*page as usize])
    });
    // The pages are drawn at their new sizes.
    view.goto_page(13);
    wait_for_pages(&state);
    let rect = pdf_view::view_point_of(&view, 13, 420.0, 600.0)
        .zip(pdf_view::view_point_of(&view, 13, 0.0, 0.0))
        .map(|((x1, y1), (x0, y0))| (x1 - x0, y1 - y0))
        .unwrap();
    assert!(
        (rect.0 / rect.1 - 420.0 / 600.0).abs() < 1e-3,
        "page 14 laid out at {rect:?}"
    );
    state.window.destroy();
}

/// A build that wrote no new PDF reports the stamp of the PDF shown (size and modification
/// time): `open_if_changed` opens nothing, so no page is rendered again. A PDF written since,
/// or one without a stamp, is opened as a new generation.
fn unchanged_pdf() {
    let dir = copy_proj("unchanged", true);
    let pdf = dir.join("main.pdf");
    let state = window(&dir, config());
    let controller = state.pdf.get().unwrap();
    let stamp = PdfStamp::of(&pdf);
    assert!(stamp.is_some(), "a stamp of {}", pdf.display());
    assert!(controller.open_if_changed(&pdf, stamp));
    wait_for_pages(&state);
    let view = view(&state);
    let shown = controller.generation();

    assert!(!controller.open_if_changed(&pdf, stamp), "the same stamp");
    common::pump_for(Duration::from_millis(300));
    assert_eq!(controller.generation(), shown);
    assert_eq!(view.generation(), shown);
    assert!(controller.shows_requested());

    // Written again, as a build writes it (on Windows a copy would keep the time of its source).
    std::fs::write(
        &pdf,
        std::fs::read(common::fixtures().join("proj/main.pdf")).unwrap(),
    )
    .unwrap();
    let rewritten = PdfStamp::of(&pdf);
    assert!(rewritten.is_some_and(|r| Some(r) != stamp), "{rewritten:?}");
    assert!(controller.open_if_changed(&pdf, rewritten));
    common::pump_until(TIMEOUT, || controller.generation() > shown);
    let shown = controller.generation();
    assert!(controller.open_if_changed(&pdf, None), "no stamp");
    common::pump_until(TIMEOUT, || controller.generation() > shown);
    state.window.destroy();
}

/// Acceptance: Ctrl+wheel zoom keeps the point under the pointer; textures are re-rendered at
/// the new scale after the delay; the log names the surface scale.
fn anchored_zoom() {
    let Some(pdf) = pdf50() else {
        return;
    };
    let dir = common::temp_dir("zoom");
    let state = window(&dir, config());
    state.pdf.get().unwrap().open(&pdf);
    wait_for_pages(&state);
    let view = view(&state);
    assert!(view.is_fit_width());
    assert!(view.device_scale() >= 1.0);
    view.goto_page(10);
    wait_for_pages(&state);
    let pointer = (90.0, 200.0);
    let before = pdf_view::page_point_at(&view, pointer.0, pointer.1).expect("on a page");
    let old_q = view.render_scale_q();
    // Three wheel notches with Ctrl held (what the scroll controller does).
    view.zoom_by(1.1f64.powi(3), Some(pointer));
    let after = pdf_view::page_point_at(&view, pointer.0, pointer.1).expect("on a page");
    println!("  {before:?} -> {after:?} at zoom {:.3}", view.zoom());
    assert_eq!(before.0, after.0);
    assert!((before.1 - after.1).abs() * view.zoom() <= 1.0);
    assert!((before.2 - after.2).abs() * view.zoom() <= 1.0);
    assert!(!view.is_fit_width());
    // The old textures are stretched first; the new scale is requested after the delay.
    assert_eq!(view.render_scale_q(), old_q);
    let wanted = lemma_pdf::scale_q(view.zoom(), view.device_scale());
    common::pump_until(TIMEOUT, || view.render_scale_q() == wanted);
    wait_for_pages(&state);

    // Fit width brings the zoom back.
    activate(&state, "win.pdf-fit-width");
    assert!(view.is_fit_width());
    state.window.destroy();
}

/// Fit Page (`win.pdf-fit-page`) shows the page shown whole at the top of the view and keeps it
/// whole when the view is resized; 100% (`win.pdf-zoom-reset`, Ctrl+1 in the view) is a zoom of
/// one bp per pixel that a resize leaves alone; Fit Width comes back.
fn fit_page_and_100_percent() {
    let dir = copy_proj("fit-page", true);
    let state = window(&dir, config());
    state.pdf.get().unwrap().open(&dir.join("main.pdf"));
    wait_for_pages(&state);
    let view = view(&state);
    // A wide pane, so that the page's height decides.
    state.paned.set_position(380);
    common::pump_until(TIMEOUT, || view.width() > 600);
    wait_for_pages(&state);
    let layout = view.layout().unwrap();
    let (_, page_height) = view.page_size(2).unwrap();
    view.set_scroll_position(0.0, layout.page_rect(2, view.zoom(), 0.0).1 + 200.0);
    assert_eq!(view.current_page(), 2);

    let whole = |view: &PdfView| {
        let (_, top) = view.widget_point(2, 0.0, 0.0).unwrap();
        let (_, bottom) = view.widget_point(2, 0.0, page_height).unwrap();
        let height = f64::from(view.height());
        println!(
            "  zoom {:.3} in {}x{}: page 3 from {top:.1} to {bottom:.1}",
            view.zoom(),
            view.width(),
            height
        );
        // On screen whole, and as tall as the view less a gap above and below it.
        top >= 0.0
            && bottom <= height
            && (bottom - top + 2.0 * pdf_view::PAGE_GAP - height).abs() <= 1.0
    };
    activate(&state, "win.pdf-fit-page");
    assert_eq!(view.fit(), pdf_view::Fit::Page);
    assert!(view.zoom() < layout.fit_width_zoom(f64::from(view.width())));
    assert!(whole(&view), "page 3 fills the view");
    let (_, top) = view.widget_point(2, 0.0, 0.0).unwrap();
    assert!(
        (top - pdf_view::PAGE_GAP).abs() <= 1.0,
        "page 3 at the top: {top}"
    );
    wait_for_pages(&state);

    // Shorter (as when the search bar opens above it): the page is fitted again, and stays in
    // place. (Not the search bar itself: after it, gtk4-broadwayd 4.24 aborted in about half
    // the runs of this binary, "decode_nodes: assertion failed: (node != NULL)".)
    let height = view.height();
    view.set_margin_bottom(60);
    common::pump_until(TIMEOUT, || view.height() < height - 20);
    common::pump_until(TIMEOUT, || whole(&view));
    assert_eq!(view.fit(), pdf_view::Fit::Page);
    assert_eq!(view.current_page(), 2);
    wait_for_pages(&state);

    activate(&state, "win.pdf-zoom-reset");
    assert_eq!(view.zoom(), 1.0);
    assert_eq!(view.fit(), pdf_view::Fit::None);
    let width = view.width();
    state.paned.set_position(300);
    common::pump_until(TIMEOUT, || view.width() > width + 50);
    assert_eq!(view.zoom(), 1.0, "a resize keeps 100%");
    let wanted = lemma_pdf::scale_q(1.0, view.device_scale());
    common::pump_until(TIMEOUT, || view.render_scale_q() == wanted);
    wait_for_pages(&state);

    activate(&state, "win.pdf-fit-width");
    assert!(view.is_fit_width());
    let width = f64::from(view.width());
    assert!((view.zoom() - layout.fit_width_zoom(width)).abs() < 1e-9);
    state.window.destroy();
}

/// The labels of the toasts `state` shows.
fn toast_titles(state: &WindowState) -> Vec<String> {
    fn labels(widget: &gtk::Widget, out: &mut Vec<String>) {
        if let Some(label) = widget.downcast_ref::<gtk::Label>() {
            out.push(label.label().to_string());
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            labels(&c, out);
            child = c.next_sibling();
        }
    }
    let mut out = Vec::new();
    let mut child = state.toasts.first_child();
    while let Some(c) = child {
        if c.type_().name() == "AdwToastWidget" {
            labels(&c, &mut out);
        }
        child = c.next_sibling();
    }
    out
}

/// Open PDF in Another App and Show PDF in Files hand the PDF shown to the system (here to the
/// test's hook): unavailable, with the palette's reason, until a PDF is shown; a failure is a
/// toast; a scripted run starts nothing.
fn pdf_handed_to_other_apps() {
    use lemma_app::pdf::pdf_controller::Handoff;
    let dir = copy_proj("handoff", true);
    let pdf = dir.join("main.pdf");
    let state = window(&dir, config());
    let controller = state.pdf.get().unwrap();
    let handed = Rc::new(RefCell::new(Vec::new()));
    let works = Rc::new(Cell::new(true));
    let (log, ok) = (handed.clone(), works.clone());
    controller.set_launch_hook(Some(Box::new(move |handoff, pdf| {
        log.borrow_mut().push((handoff, pdf.to_path_buf()));
        ok.get()
    })));
    for name in ["pdf-open-external", "pdf-show-in-folder"] {
        assert!(
            !state.window.is_action_enabled(name),
            "{name} without a PDF"
        );
        let command = lemma_app::palette::commands(&state)
            .into_iter()
            .find(|c| c.name == format!("win.{name}"))
            .expect("in the palette");
        assert!(!command.enabled);
        assert_eq!(command.reason.as_deref(), Some("Build the document first"));
    }

    controller.open(&pdf);
    wait_for_pages(&state);
    assert!(state.window.is_action_enabled("pdf-open-external"));
    activate(&state, "win.pdf-open-external");
    activate(&state, "win.pdf-show-in-folder");
    assert_eq!(
        *handed.borrow(),
        [
            (Handoff::Open, pdf.clone()),
            (Handoff::ShowInFolder, pdf.clone())
        ]
    );
    works.set(false);
    activate(&state, "win.pdf-open-external");
    common::pump_until(TIMEOUT, || {
        toast_titles(&state).contains(&"Could not open the PDF".to_owned())
    });
    state.window.destroy();

    let scripted = WindowState::new(
        &common::application(),
        Rc::new(config()),
        None,
        Workspace::new(ProjectRoot::new(&dir).unwrap()),
        true,
    );
    scripted.window.present();
    common::pump_until(TIMEOUT, || scripted.window.is_mapped());
    scripted.pdf.get().unwrap().open(&pdf);
    wait_for_pages(&scripted);
    activate(&scripted, "win.pdf-show-in-folder");
    common::pump_until(TIMEOUT, || {
        toast_titles(&scripted)
            .contains(&"Other applications are not started from scripted runs".to_owned())
    });
    scripted.window.destroy();
}

/// Zooming out brings pages into view that have no texture to stretch: they are requested at
/// once at the new zoom's scale, not at the old one (whose bitmaps the re-render after
/// `RERENDER_DELAY` would throw away). Zooming out further before the re-render, such a page
/// waits for it with the bitmap it has. So each page is rendered once at the final scale (and
/// at most once before it), and the cache stays within its cap.
fn zoom_out_renders_at_the_live_scale() {
    let Some(pdf) = pdf50() else {
        return;
    };
    let dir = common::temp_dir("zoom-out");
    let state = window(&dir, config());
    state.pdf.get().unwrap().open(&pdf);
    wait_for_pages(&state);
    let view = view(&state);
    view.goto_page(20);
    wait_for_pages(&state);
    common::pump_until(TIMEOUT, || view.outstanding_requests() == 0);
    let old_q = view.render_scale_q();
    let received = view.bitmaps_received();
    let centre = (
        f64::from(view.width()) / 2.0,
        f64::from(view.height()) / 2.0,
    );
    let fitted = view.zoom();
    // Out sixfold in two steps, the second once the first's bitmaps are there. The pages asked
    // for in the first are rendered again at the final scale.
    let mut early = 0;
    let mut live = old_q;
    for (step, factor) in [2.5, 6.0].into_iter().enumerate() {
        view.set_zoom(fitted / factor, Some(centre));
        live = lemma_pdf::scale_q(view.zoom(), view.device_scale());
        assert_ne!(live, old_q);
        // The requests of the update that follows, long before the re-render's delay is over.
        let started = Instant::now();
        common::pump_until(TIMEOUT, || view.outstanding_requests() > 0);
        let asked = started.elapsed();
        let keys = view.outstanding_keys();
        let scales: Vec<(u32, u16)> = keys.iter().map(|k| (k.page, k.scale_q)).collect();
        println!("  out {factor}x, scale {old_q} -> {live}: asked after {asked:?} for {scales:?}");
        assert!(asked < pdf_view::RERENDER_DELAY, "{asked:?}");
        assert!(keys.iter().all(|k| k.scale_q == live), "{scales:?}");
        if step == 0 {
            early = keys.len();
        }
        // Their bitmaps, while the zoom still moves (as in a pinch, which keeps the re-render
        // waiting).
        while view.outstanding_requests() > 0 {
            view.set_zoom(view.zoom() * (1.0 + 1e-6), Some(centre));
            common::pump_for(Duration::from_millis(20));
        }
        assert_eq!(view.render_scale_q(), old_q, "the re-render waits");
    }
    common::pump_until(TIMEOUT, || view.render_scale_q() == live);
    wait_for_pages(&state);
    common::pump_until(TIMEOUT, || view.outstanding_requests() == 0);
    let renders = view.bitmaps_received() - received;
    let pages = view.visible_pages().len() + 2;
    println!(
        "  {renders} renders for {pages} pages ({early} also at the first step's scale); cache \
         {:.1} of {} MiB",
        view.cache_used() as f64 / f64::from(1 << 20),
        view.cache_cap() >> 20
    );
    assert!(
        renders <= pages + early,
        "{renders} renders for {pages} pages"
    );
    assert!(view.cache_used() <= view.cache_cap());
    state.window.destroy();
}

/// Shows `tests/fixtures/pdf/stress.pdf` (23 Letter pages, in bands from scale 3 on) in light
/// mode.
fn show_stress(state: &WindowState) -> PdfView {
    let stress = common::fixtures().join("pdf/stress.pdf");
    state.pdf.get().unwrap().open(&stress.canonical().unwrap());
    wait_for_pages(state);
    let view = view(state);
    if view.is_dark() {
        activate(state, "win.pdf-invert");
    }
    view
}

/// Runs the main loop until `done`, adding the render requests outstanding after each iteration
/// to `asked`. (A bitmap arrives an iteration after its request at the earliest, so every request
/// is seen, also those rendered at once.)
fn pump_asking(view: &PdfView, asked: &mut HashSet<PageKey>, mut done: impl FnMut() -> bool) {
    common::pump_until(TIMEOUT, || {
        let done = done();
        if !done {
            asked.extend(view.outstanding_keys());
        }
        done
    });
}

/// The fraction of the rows of the 0-based `page` in view that the textures `keys` of it cover
/// (whole pages, or full-width bands).
fn rows_covered(view: &PdfView, page: u32, keys: &[PageKey]) -> f64 {
    let size = view.page_size(page).unwrap();
    let layout = view.layout().unwrap();
    let (_, top, width, height) = layout.page_rect(page, view.zoom(), f64::from(view.width()));
    let (_, sy) = view.scroll_position();
    let shown = (
        top.max(sy),
        (top + height).min(sy + f64::from(view.height())),
    );
    if shown.1 <= shown.0 {
        return 1.0;
    }
    let mut spans: Vec<(f64, f64)> = keys
        .iter()
        .map(|key| match key.tile {
            None => (top, top + height),
            Some(tile) => {
                let (_, y, _, h) = lemma_pdf::tile_rect(size, key.scale_q, tile);
                // Logical pixels per pixel of the bitmap.
                let k = width / size.0 / lemma_pdf::scale_of(key.scale_q);
                (top + f64::from(y) * k, top + f64::from(y + h) * k)
            }
        })
        .collect();
    spans.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (mut covered, mut reached) = (0.0, shown.0);
    for (from, to) in spans {
        let (from, to) = (from.max(reached), to.min(shown.1));
        if to > from {
            covered += to - from;
            reached = to;
        }
    }
    covered / (shown.1 - shown.0)
}

/// Zooming out of pages in tiles (stress.pdf) to a zoom at which they are one bitmap, with the
/// bottom of the view in the gap above a page whose first band or row of tiles was rendered ahead
/// at the old scale: no bitmap is asked for at the old scale or in tiles before the re-render, and
/// no page twice. Ctrl+minus from zoom × scale 3.25 (bands, as in `large_pages_in_bands`) shows
/// no more of the page below than that band, so it is drawn from it until the re-render, and the
/// band after it is not rendered ahead at the old scale meanwhile. Ctrl+1 from zoom × scale 7
/// (tiles of about 1024²) shows more of it, and of the page above, than their tiles cover: both
/// are rendered whole at the new scale at once, which the re-render keeps (here they were asked
/// for in 18 tiles at the old scale, 65 MiB, then whole).
fn zoom_out_of_tiles_renders_whole_pages() {
    let dir = common::temp_dir("zoom-out-tiles");
    let state = window(&dir, config());
    let view = show_stress(&state);
    let ds = view.device_scale();
    let settle = || {
        wait_for_pages(&state);
        common::pump_until(TIMEOUT, || view.outstanding_requests() == 0);
    };
    // At `zoom`, the bottom of the view in the gap under the 0-based `page`, so the first row of
    // the page after it is rendered ahead.
    let bottom_in_the_gap_under = |page: u32, zoom: f64| {
        view.set_zoom(zoom, None);
        let q = lemma_pdf::scale_q(view.zoom(), ds);
        common::pump_until(TIMEOUT, || view.render_scale_q() == q);
        let layout = view.layout().unwrap();
        let (_, top, _, page_height) = layout.page_rect(page, view.zoom(), f64::from(view.width()));
        let height = f64::from(view.height());
        view.set_scroll_position(0.0, top + page_height + pdf_view::PAGE_GAP / 2.0 - height);
        settle();
        let ahead: Vec<_> = view
            .cached_keys(page + 1)
            .iter()
            .map(|k| (k.scale_q, k.tile))
            .collect();
        println!("  at scale {q}, the page below the view has {ahead:?}");
        assert!(
            ahead
                .iter()
                .any(|&(scale, tile)| scale == q && tile.is_some_and(|(_, row)| row == 0)),
            "its first row ahead"
        );
    };
    let zoom_out = |what: &str, zoom: &dyn Fn(), below: u32| {
        let old = view.render_scale_q();
        let received = view.bitmaps_received();
        zoom();
        let live = lemma_pdf::scale_q(view.zoom(), ds);
        let visible = view.visible_pages();
        assert!(visible.contains(&below));
        assert!(visible.clone().all(|p| {
            let size = view.page_size(p).unwrap();
            lemma_pdf::tile_grid(size, old).is_some() && lemma_pdf::tile_grid(size, live).is_none()
        }));
        // Whether its tiles at the old scale cover what is in view of the page below.
        let covered = view.is_page_rendered(below);
        // Every request until the re-render, then those of the re-render.
        let mut early = HashSet::new();
        pump_asking(&view, &mut early, || view.render_scale_q() != old);
        assert_eq!(view.render_scale_q(), live);
        let mut late = HashSet::new();
        pump_asking(&view, &mut late, || {
            view.visible_pages().all(|p| view.is_page_rendered(p))
                && view.outstanding_requests() == 0
        });
        let sorted = |keys: &HashSet<PageKey>| {
            let mut keys: Vec<_> = keys.iter().map(|k| (k.page, k.scale_q, k.tile)).collect();
            keys.sort_unstable();
            keys
        };
        let renders = view.bitmaps_received() - received;
        println!(
            "  {what}, scale {old} -> {live}, pages {visible:?} (the one below covered: \
             {covered}): asked for {:?}, then {:?}; {renders} renders, cache {:.1} of {} MiB",
            sorted(&early),
            sorted(&late),
            view.cache_used() as f64 / f64::from(1 << 20),
            view.cache_cap() >> 20
        );
        assert!(
            early.iter().all(|k| k.scale_q == live && k.tile.is_none()),
            "asked for at the old scale or in tiles: {:?}",
            sorted(&early)
        );
        // Each page once, whole.
        let asked: HashSet<PageKey> = early.union(&late).copied().collect();
        let pages: HashSet<u32> = asked.iter().map(|k| k.page).collect();
        assert_eq!(pages.len(), asked.len(), "a page asked for twice");
        assert!(renders <= asked.len(), "{renders} renders");
        assert!(view.cache_used() <= view.cache_cap());
        covered
    };
    bottom_in_the_gap_under(7, 3.25 / ds);
    assert!(
        zoom_out("Ctrl+minus", &|| view.zoom_out(), 8),
        "the page below shows only its first band"
    );
    bottom_in_the_gap_under(11, 7.0 / ds);
    let far = view.render_scale_q();
    assert_eq!(
        lemma_pdf::tile_size(view.page_size(12).unwrap(), far).map(|(w, _)| w < 1100),
        Some(true),
        "tiles of about 1024²"
    );
    assert!(
        !zoom_out("Ctrl+1", &|| view.reset_zoom(), 12),
        "the page below shows more than its first row"
    );
    state.window.destroy();
}

/// Zooming out in notches (Ctrl+wheel, a pinch) at zooms at which stress.pdf's pages are all in
/// bands, anchored at the bottom of the view: the page that comes into view from above, with
/// nothing to stand in for it, gets its bands at the first notch's scale and keeps that scale
/// until the re-render, so each band is rendered once before it, and they are all drawn. (Each
/// notch used to ask for the page again at its own scale, and only the bands of the scale nearest
/// the old one were drawn, so the rest of the page was blank while bands that covered it were
/// cached.) Notches 3 ms apart, faster than a band renders, can leave bands of several scales:
/// the page then grows the group that is drawn (it grew the one nearest the zoom's scale, which
/// was not), so once the bitmaps asked for are there, all it has cached is drawn. The re-render
/// then draws everything from bands at the final scale.
fn zoom_out_in_notches_keeps_one_scale_of_bands() {
    let dir = common::temp_dir("zoom-notches");
    let state = window(&dir, config());
    let view = show_stress(&state);
    let ds = view.device_scale();
    let settle = || {
        wait_for_pages(&state);
        common::pump_until(TIMEOUT, || view.outstanding_requests() == 0);
    };
    let for_a_while = |duration: Duration| {
        let started = Instant::now();
        move || started.elapsed() >= duration
    };
    let scales = |keys: &[PageKey]| {
        let mut scales: Vec<u16> = keys.iter().map(|k| k.scale_q).collect();
        scales.sort_unstable();
        scales.dedup();
        scales
    };
    // Seven notches with the top of the view at the top of the page after the 0-based `page`,
    // which has no texture: `quick`, each 3 ms after the last, else once its bitmaps are there.
    let notches = |page: u32, quick: bool| {
        view.set_zoom(6.0 / ds, None);
        let q = lemma_pdf::scale_q(view.zoom(), ds);
        common::pump_until(TIMEOUT, || view.render_scale_q() == q);
        let layout = view.layout().unwrap();
        let (width, height) = (f64::from(view.width()), f64::from(view.height()));
        view.set_scroll_position(0.0, layout.page_rect(page + 1, view.zoom(), width).1);
        settle();
        assert!(view.cached_keys(page).is_empty());
        let size = view.page_size(page).unwrap();
        let received = view.bitmaps_received();
        let bottom = Some((width / 2.0, height));
        let mut requested = HashSet::new();
        // The requests until the bitmaps asked for are there, while the zoom still moves (as in
        // a pinch, which keeps the re-render waiting).
        let finish = |requested: &mut HashSet<PageKey>| {
            while view.outstanding_requests() > 0 {
                view.set_zoom(view.zoom() * (1.0 + 1e-6), bottom);
                pump_asking(&view, requested, for_a_while(Duration::from_millis(20)));
            }
            assert_eq!(view.render_scale_q(), q, "the re-render waits");
        };
        let check = |what: &str| {
            let (generation, dark) = (view.generation(), view.is_dark());
            let cached: Vec<_> = view
                .cached_keys(page)
                .into_iter()
                .filter(|k| Some(k.generation) == generation && k.dark == dark)
                .collect();
            let drawn = view.drawn_keys(page);
            let (covered, available) = (
                rows_covered(&view, page, &drawn),
                rows_covered(&view, page, &cached),
            );
            println!(
                "  {what}: page {} drawn from {:?} covering {:.0}% of it in view; cached {:?} \
                 covering {:.0}%",
                page + 1,
                scales(&drawn),
                covered * 100.0,
                scales(&cached),
                available * 100.0
            );
            assert!(covered >= available - 1e-9, "bands cached but not drawn");
        };
        let mut live = q;
        for notch in 1..=7 {
            view.zoom_by(1.0 / 1.1, bottom);
            live = lemma_pdf::scale_q(view.zoom(), ds);
            assert!(
                lemma_pdf::tile_grid(size, live).is_some(),
                "in bands at {live}"
            );
            if quick {
                pump_asking(&view, &mut requested, for_a_while(Duration::from_millis(3)));
            } else {
                pump_asking(
                    &view,
                    &mut requested,
                    for_a_while(Duration::from_millis(10)),
                );
                finish(&mut requested);
                check(&format!("notch {notch} at scale {live}"));
            }
        }
        if quick {
            finish(&mut requested);
            check(&format!("quick notches to scale {live}"));
        }
        let asked: Vec<_> = requested
            .iter()
            .filter(|k| k.page == page)
            .map(|k| (k.scale_q, k.tile))
            .collect();
        let renders = view.bitmaps_received() - received;
        println!(
            "  page {} asked for {asked:?}; {renders} renders of {} bitmaps asked for",
            page + 1,
            requested.len()
        );
        assert!(!asked.is_empty());
        assert!(
            quick || asked.iter().all(|&(scale, _)| scale == asked[0].0),
            "page {} asked for at several scales: {asked:?}",
            page + 1
        );
        assert!(renders <= requested.len(), "a bitmap rendered twice");
        // The re-render: everything at the final scale.
        common::pump_until(TIMEOUT, || view.render_scale_q() == live);
        settle();
        let drawn = view.drawn_keys(page);
        assert!(
            !drawn.is_empty() && drawn.iter().all(|k| k.scale_q == live),
            "{drawn:?}"
        );
        assert!(view.cache_used() <= view.cache_cap());
    };
    notches(6, false);
    notches(14, true);
    state.window.destroy();
}

/// Pages too large for one bitmap (stress.pdf at zoom × scale 3.25 is 1989 × 2574 px, as a
/// fit-width page on a HiDPI pane about 1000 px wide) are drawn from full-width bands: the ones
/// in view, then the one that scrolling down shows next, so that a scroll by a band finds it
/// rendered; once a page's last band is in view, that is the next page's first. Search
/// highlights are drawn across bands, and the bands meet without a seam, in light and dark mode.
fn large_pages_in_bands() {
    let dir = common::temp_dir("bands");
    let state = window(&dir, config());
    let view = show_stress(&state);
    let ds = view.device_scale();
    view.set_zoom(3.25 / ds, None);
    let q = lemma_pdf::scale_q(view.zoom(), ds);
    common::pump_until(TIMEOUT, || view.render_scale_q() == q);
    let size = view.page_size(5).unwrap();
    let (columns, rows) = lemma_pdf::tile_grid(size, q).expect("tiled at zoom 3.25");
    let (_, band_px) = lemma_pdf::tile_size(size, q).unwrap();
    assert_eq!(columns, 1, "full-width bands");
    // A band's height in logical pixels.
    let band = f64::from(band_px) / ds;
    let height = f64::from(view.height());
    assert!(
        height + band < band * f64::from(rows),
        "the view shows part of a page"
    );
    let layout = view.layout().unwrap();
    let rect = |page| layout.page_rect(page, view.zoom(), f64::from(view.width()));
    let settle = || {
        wait_for_pages(&state);
        common::pump_until(TIMEOUT, || view.outstanding_requests() == 0);
    };
    // Scrolled down by one band from `y`, the view is complete at once (before the main loop
    // runs again, so before any bitmap can arrive).
    let scroll_by_a_band_from = |y: f64| {
        view.set_scroll_position(0.0, y);
        settle();
        let received = view.bitmaps_received();
        view.set_scroll_position(0.0, y + band);
        let complete = view.visible_pages().all(|p| view.is_page_rendered(p));
        println!(
            "  from {y:.0} down by a band of {band:.0} px: pages {:?} complete {complete} \
             ({received} bitmaps so far, cache {:.1} MiB)",
            view.visible_pages(),
            view.cache_used() as f64 / f64::from(1 << 20)
        );
        assert!(complete, "the band below the view was not rendered ahead");
        assert!(view.cache_used() <= view.cache_cap());
    };
    // Within a page: the next band of the same page.
    let (_, top, _, page_height) = rect(5);
    scroll_by_a_band_from(top + band / 2.0);
    assert_eq!(view.visible_pages(), 5..6);
    // Its last band in view (the bottom of the view in the gap below it): the next page's first.
    scroll_by_a_band_from(top + page_height + pdf_view::PAGE_GAP / 2.0 - height);
    assert!(view.visible_pages().contains(&6));

    // A match across the boundary of the first two bands (in the middle of the view), in the
    // left margin.
    view.set_scroll_position(0.0, top + band - height / 2.0);
    settle();
    let boundary_bp = f64::from(band_px) / lemma_pdf::scale_of(q);
    let found = (20.0, boundary_bp - 10.0, 40.0, 20.0);
    view.set_search_matches(5, vec![vec![found]]);
    view.set_current_match(Some((5, 0)));
    let check = |dark: bool| {
        let (width, _, pixels) = render(&view);
        let at = |x_bp: f64, y_bp: f64| {
            let (x, y) = view.widget_point(5, x_bp, y_bp).unwrap();
            let i = (y.floor() as usize * width as usize + x.floor() as usize) * 4;
            // BGRA.
            let p = &pixels[i..i + 4];
            (f64::from(p[2]), f64::from(p[1]), f64::from(p[0]))
        };
        // Orange at 0.42 over grey changes red − green by +57 and green − blue by +50.
        for y_bp in [boundary_bp - 5.0, boundary_bp + 5.0] {
            let (r, g, b) = at(40.0, y_bp);
            println!("  dark {dark}: the match at {y_bp:.1} bp is {r:.0},{g:.0},{b:.0}");
            assert!((45.0..70.0).contains(&(r - g)) && (38.0..62.0).contains(&(g - b)));
        }
        // The paper on either side of the boundary, and on it.
        let (x, boundary) = view.widget_point(5, 10.0, boundary_bp).unwrap();
        let paper: Vec<f64> = [-1.0, 0.0, 1.0]
            .iter()
            .map(|dy| lightness(&pixels, width, x as i32, (boundary + dy).floor() as i32))
            .collect();
        println!("  dark {dark}: paper at the band boundary {paper:?}");
        let expected = if dark { 0.0..60.0 } else { 250.0..256.0 };
        assert!(paper.iter().all(|l| expected.contains(l)), "{paper:?}");
        assert!(!has_color_matrix(&next_frame_node(&view)));
    };
    check(false);
    activate(&state, "win.pdf-invert");
    assert!(view.is_dark());
    settle();
    check(true);
    activate(&state, "win.pdf-invert");
    state.window.destroy();
}

/// Acceptance: the dark-mode toggle (Ctrl+Shift+I) inverts the pages, at once and then from
/// pages rendered dark.
fn dark_toggle() {
    let dir = copy_proj("dark", true);
    let state = window(&dir, config());
    state.pdf.get().unwrap().open(&dir.join("main.pdf"));
    wait_for_pages(&state);
    let view = view(&state);
    // A point in the top margin of the first visible page.
    let page = view.visible_pages().start;
    let (x, y) = pdf_view::view_point_of(&view, page, 30.0, 20.0).unwrap();
    let paper = |view: &PdfView| {
        let (width, _, pixels) = render(view);
        lightness(&pixels, width, x as i32, y as i32)
    };
    let initial = view.is_dark();
    let before = paper(&view);
    activate(&state, "win.pdf-invert");
    assert_eq!(view.is_dark(), !initial);
    let after = paper(&view);
    println!(
        "  dark {initial} -> {}: paper {before:.0} -> {after:.0}",
        !initial
    );
    let (light, dark) = if initial {
        (after, before)
    } else {
        (before, after)
    };
    assert!(light > 240.0 && dark < 60.0, "light {light}, dark {dark}");
    // That was the other mode's pages, recoloured. Once the pages are rendered in the new mode
    // they look the same and are drawn as they are: a colour matrix over the pages costs GTK's
    // cairo renderer a per-pixel pass on every scrolled frame.
    wait_for_pages(&state);
    let settled = paper(&view);
    assert!((settled - after).abs() <= 2.0, "{after} -> {settled}");
    assert!(!has_color_matrix(&next_frame_node(&view)));
    let state_value =
        gio::prelude::ActionGroupExt::action_state(&state.window, "pdf-invert").unwrap();
    assert_eq!(state_value.get::<bool>(), Some(!initial));
    activate(&state, "win.pdf-invert");
    assert_eq!(view.is_dark(), initial);
    wait_for_pages(&state);
    let back = paper(&view);
    assert!((back - before).abs() <= 2.0, "{before} -> {back}");
    assert!(!has_color_matrix(&next_frame_node(&view)));
    state.window.destroy();
}

/// True when `node` or a node under it is a colour matrix.
fn has_color_matrix(node: &gtk::gsk::RenderNode) -> bool {
    use gtk::gsk::*;
    if node.downcast_ref::<ColorMatrixNode>().is_some() {
        return true;
    }
    let children: Vec<RenderNode> = if let Some(n) = node.downcast_ref::<ContainerNode>() {
        (0..n.n_children()).map(|i| n.child(i)).collect()
    } else if let Some(n) = node.downcast_ref::<TransformNode>() {
        vec![n.child()]
    } else if let Some(n) = node.downcast_ref::<ClipNode>() {
        vec![n.child()]
    } else if let Some(n) = node.downcast_ref::<RoundedClipNode>() {
        vec![n.child()]
    } else if let Some(n) = node.downcast_ref::<OpacityNode>() {
        vec![n.child()]
    } else if let Some(n) = node.downcast_ref::<DebugNode>() {
        vec![n.child()]
    } else {
        Vec::new()
    };
    children.iter().any(has_color_matrix)
}

/// Acceptance: Ctrl+Alt+J scrolls the line's box to a third of the view and flashes it.
fn forward_search() {
    let dir = copy_proj("forward", true);
    let state = window(&dir, config());
    let editor = open(&state, &dir.join("main.tex"));
    // The PDF of the earlier build is shown as soon as the document is.
    wait_for_pages(&state);
    let controller = state.pdf.get().unwrap();
    assert_eq!(controller.pdf(), Some(dir.join("main.pdf")));
    let buffer = editor.buffer();
    buffer.place_cursor(&buffer.iter_at_line(65).unwrap());
    let view = view(&state);
    assert!(view.highlight().is_none());
    activate(&state, "win.sync-forward");
    common::pump_until(TIMEOUT, || view.highlight().is_some());
    let (page, boxes) = view.highlight().unwrap();
    assert_eq!(page, 1, "main.tex:66 is on page 2");
    let (h, v, w, hh) = boxes[0];
    println!(
        "  box on page {} at ({h:.2}, {v:.2}, {w:.2}, {hh:.2})",
        page + 1
    );
    for (got, want) in [(h, 126.67), (v, 415.05), (w, 358.66), (hh, 9.70)] {
        assert!((got - want).abs() < 0.1, "{got} vs {want}");
    }
    let (_, y) = pdf_view::view_point_of(&view, page, h, v).unwrap();
    let third = f64::from(view.height()) / 3.0;
    assert!((y - third).abs() <= 1.0, "the box is at {y}, not {third}");
    review_snapshot(&state, "forward-search");
    // After the window's memory trim, which frees the SyncTeX scanner, the next search parses
    // the file again.
    state.trim_memory();
    controller.forward_search(&dir.join("chapters/yoneda.tex"), 26);
    common::pump_until(TIMEOUT, || {
        view.highlight()
            .is_some_and(|(page, b)| page == 1 && b[0].1 != boxes[0].1)
    });
    state.window.destroy();
}

/// Forward searches sent one after the other before the first is answered (Ctrl+Alt+J pressed
/// twice, or the follow-cursor mode's search and the user's): each answer goes with its own
/// search, so the line asked for last is highlighted and Source goes back to it. An answer that
/// comes once another PDF is shown (a tab of another document was selected) is not for it: no
/// highlight there (here the other PDF is a copy, with the same lines).
fn forward_searches_in_a_row() {
    let dir = copy_proj("forward-in-a-row", true);
    let other = dir.join("other.pdf");
    std::fs::copy(dir.join("main.pdf"), &other).unwrap();
    std::fs::copy(dir.join("main.synctex.gz"), dir.join("other.synctex.gz")).unwrap();
    let state = window(&dir, config());
    let editor = open(&state, &dir.join("main.tex"));
    wait_for_pages(&state);
    let controller = state.pdf.get().unwrap();
    let view = view(&state);
    let buffer = editor.buffer();
    buffer.place_cursor(&buffer.start_iter());
    let cursor = |state: &WindowState| {
        state.active_editor().map(|e| {
            let buffer = e.buffer();
            let line = buffer.iter_at_mark(&buffer.get_insert()).line();
            (e.document().path().to_path_buf(), line)
        })
    };
    let main = dir.join("main.tex");
    controller.forward_search(&dir.join("chapters/yoneda.tex"), 26);
    controller.forward_search(&main, 90);
    // The PDF's line of main.tex:90 is recorded as the line before it: Source goes back to
    // line 90 only by the record of the search.
    common::pump_until(TIMEOUT, || view.highlight().is_some());
    common::pump_for(Duration::from_millis(300));
    let before = cursor(&state);
    activate(&state, "win.sync-inverse");
    common::pump_until(TIMEOUT, || cursor(&state) != before);
    assert_eq!(cursor(&state), Some((main.clone(), 89)));

    // Another PDF is shown before the answer (the SyncTeX file is parsed again first).
    state.trim_memory();
    controller.forward_search(&main, 66);
    controller.open(&other);
    common::pump_until(TIMEOUT, || controller.pdf() == Some(other.clone()));
    wait_for_pages(&state);
    common::pump_for(Duration::from_millis(300));
    assert_eq!(view.highlight(), None);
    state.window.destroy();
}

/// An answer of the PDF thread that is not for the oldest search waiting (here a search sent
/// past the queue; one whose answer a restart of the PDF thread lost leaves the queue out of
/// step the other way) does not shift the answers of the searches after it: they were matched
/// to the searches by their order alone, and from then on each went with the search before it.
fn forward_answers_match_their_searches() {
    let dir = copy_proj("forward-match", true);
    let state = window(&dir, config());
    let editor = open(&state, &dir.join("main.tex"));
    wait_for_pages(&state);
    let controller = state.pdf.get().unwrap();
    let view = view(&state);
    let buffer = editor.buffer();
    buffer.place_cursor(&buffer.start_iter());
    let cursor = |state: &WindowState| {
        state.active_editor().map(|e| {
            let buffer = e.buffer();
            let line = buffer.iter_at_mark(&buffer.get_insert()).line();
            (e.document().path().to_path_buf(), line)
        })
    };
    let main = dir.join("main.tex");
    controller.send(lemma_pdf::PdfCmd::Forward {
        file: dir.join("chapters/yoneda.tex"),
        line: 26,
    });
    controller.forward_search(&main, 90);
    common::pump_until(TIMEOUT, || view.highlight().is_some());
    common::pump_for(Duration::from_millis(300));
    // Source goes back to the line asked for (see `forward_searches_in_a_row`).
    let before = cursor(&state);
    activate(&state, "win.sync-inverse");
    common::pump_until(TIMEOUT, || cursor(&state) != before);
    assert_eq!(cursor(&state), Some((main.clone(), 89)));
    state.window.destroy();
}

/// Acceptance: Ctrl+click in the PDF opens the source line (also in an `\input` file).
fn inverse_search() {
    let dir = copy_proj("inverse", true);
    let state = window(&dir, config());
    open(&state, &dir.join("main.tex"));
    wait_for_pages(&state);
    let view = view(&state);
    view.goto_page(1);
    wait_for_pages(&state);
    let cursor = |state: &WindowState| {
        state.active_editor().map(|e| {
            let buffer = e.buffer();
            let line = buffer.iter_at_mark(&buffer.get_insert()).line();
            (e.document().path().to_path_buf(), line)
        })
    };
    for (x_bp, y_bp, file, line) in [
        (200.0, 420.0, "main.tex", 65),
        (200.0, 240.0, "chapters/yoneda.tex", 24),
    ] {
        let (x, y) = pdf_view::view_point_of(&view, 1, x_bp, y_bp).unwrap();
        assert!(view.inverse_search_at(x, y), "({x}, {y}) is on a page");
        let want = (dir.join(file), line);
        common::pump_until(TIMEOUT, || cursor(&state).as_ref() == Some(&want));
        println!("  page 2 ({x_bp}, {y_bp}) -> {file}:{}", line + 1);
    }
    assert!(
        !view.inverse_search_at(1.0, 1.0),
        "the gap is not on a page"
    );
    state.window.destroy();
}

/// The SyncTeX buttons over the view: Source opens the source line of the middle of the page
/// shown, PDF brings that line back to the same page, and Source then comes back to that line
/// (not to the middle of the page). The buttons take no keyboard focus, and the editor's context
/// menu has PDF as Show in PDF (with a mnemonic of its own).
fn sync_buttons() {
    let dir = copy_proj("sync-buttons", true);
    let state = window(&dir, config());
    let editor = open(&state, &dir.join("main.tex"));
    wait_for_pages(&state);
    let view = view(&state);
    let controller = state.pdf.get().unwrap();
    let button = |action: &str| {
        controller
            .sync_buttons()
            .observe_children()
            .into_iter()
            .filter_map(|w| w.ok()?.downcast::<gtk::Button>().ok())
            .find(|b| b.action_name().as_deref() == Some(action))
            .unwrap_or_else(|| panic!("a sync button for {action}"))
    };
    let cursor = |state: &WindowState| {
        state.active_editor().map(|e| {
            let buffer = e.buffer();
            let line = buffer.iter_at_mark(&buffer.get_insert()).line();
            (e.document().path().to_path_buf(), line)
        })
    };
    for action in ["win.sync-inverse", "win.sync-forward"] {
        assert!(
            !button(action).gets_focus_on_click(),
            "{action}: a click leaves the focus in the editor"
        );
    }
    let buffer = editor.buffer();
    // Page 1's center sits on the Table of Contents (main.toc): Source must skip the generated
    // file and jump to main.tex instead of opening a main.toc tab.
    view.goto_page(0);
    wait_for_pages(&state);
    buffer.place_cursor(&buffer.start_iter());
    let before_p1 = cursor(&state);
    button("win.sync-inverse").emit_clicked();
    common::pump_until(TIMEOUT, || cursor(&state) != before_p1);
    assert_eq!(
        state
            .active_editor()
            .map(|e| e.document().path().to_path_buf()),
        Some(dir.join("main.tex")),
        "Source on page 1 must jump to main.tex, not main.toc"
    );
    assert_eq!(
        state.editors().len(),
        1,
        "Source on page 1 must not open a phantom main.toc tab"
    );
    buffer.place_cursor(&buffer.start_iter());
    view.goto_page(2);
    wait_for_pages(&state);
    let page = view.current_page();
    let before = cursor(&state);
    button("win.sync-inverse").emit_clicked();
    common::pump_until(TIMEOUT, || cursor(&state) != before);
    let (file, line) = cursor(&state).unwrap();
    println!("  page {} -> {}:{}", page + 1, file.display(), line + 1);
    view.goto_page(0);
    wait_for_pages(&state);
    button("win.sync-forward").emit_clicked();
    common::pump_until(TIMEOUT, || view.highlight().is_some_and(|(p, _)| p == page));
    // PDF, then Source: back to the line PDF showed (the middle of the page is another line, and
    // the record of the highlighted PDF line can be the source line before, as for line 90).
    for want in [65, 89, 119, 149, 199] {
        buffer.place_cursor(&buffer.iter_at_line(want).unwrap());
        view.goto_page(0);
        common::pump_until(TIMEOUT, || view.highlight().is_none());
        button("win.sync-forward").emit_clicked();
        common::pump_until(TIMEOUT, || view.highlight().is_some());
        buffer.place_cursor(&buffer.start_iter());
        let before = cursor(&state);
        button("win.sync-inverse").emit_clicked();
        common::pump_until(TIMEOUT, || cursor(&state) != before);
        assert_eq!(
            cursor(&state),
            Some((file.clone(), want)),
            "PDF from line {} and then Source",
            want + 1
        );
    }
    // Once the view has moved, Source goes by the page again.
    view.goto_page(2);
    wait_for_pages(&state);
    let before = cursor(&state);
    button("win.sync-inverse").emit_clicked();
    common::pump_until(TIMEOUT, || cursor(&state) != before);
    assert_eq!(cursor(&state), Some((file.clone(), line)));
    let menu = editor.extra_menu();
    let items: Vec<(String, String)> = (0..menu.n_items())
        .filter_map(|i| menu.item_link(i, gio::MENU_LINK_SECTION))
        .flat_map(|section| {
            (0..section.n_items())
                .filter_map(|j| {
                    let attribute =
                        |name: &str| section.item_attribute_value(j, name, None)?.get::<String>();
                    Some((
                        attribute(gio::MENU_ATTRIBUTE_ACTION)?,
                        attribute(gio::MENU_ATTRIBUTE_LABEL)?,
                    ))
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let show_in_pdf = items
        .iter()
        .find(|(action, _)| action == "win.sync-forward")
        .map(|(_, label)| label.as_str());
    assert!(
        show_in_pdf.is_some_and(|label| !label.to_lowercase().contains("_p")),
        "Show in PDF in the editor's context menu, without Paste's mnemonic: {items:?}"
    );
    // In the PDF's own window the buttons have the main window's actions.
    activate(&state, "win.pdf-detach");
    let window = lemma_app::pdf::detach::window(&state).expect("the PDF window");
    common::pump_until(TIMEOUT, || window.is_mapped());
    view.goto_page(1);
    wait_for_pages(&state);
    let before = cursor(&state);
    let inverse = button("win.sync-inverse");
    assert!(
        inverse.is_sensitive(),
        "the PDF window has win.sync-inverse"
    );
    inverse.emit_clicked();
    common::pump_until(TIMEOUT, || cursor(&state) != before);
    state.window.destroy();
}

/// The PDF button (Ctrl+Alt+J, Show in PDF) shows a hidden PDF pane, which follow-cursor leaves
/// hidden; without a source file open it says so.
fn forward_search_shows_the_pane() {
    let dir = copy_proj("sync-hidden", true);
    let mut config = config();
    config.pdf.follow_cursor = true;
    let state = window(&dir, config);
    let editor = open(&state, &dir.join("main.tex"));
    wait_for_pages(&state);
    let view = view(&state);
    let buffer = editor.buffer();
    state.pdf_pane.set_visible(false);
    buffer.place_cursor(&buffer.iter_at_line(65).unwrap());
    common::pump_until(TIMEOUT, || view.highlight().is_some_and(|(p, _)| p == 1));
    common::pump_for(Duration::from_millis(100));
    assert!(
        !state.pdf_pane.is_visible(),
        "follow-cursor leaves the pane hidden"
    );
    buffer.place_cursor(&buffer.iter_at_line(149).unwrap());
    activate(&state, "win.sync-forward");
    assert!(
        state.pdf_pane.is_visible(),
        "Show Cursor in PDF shows the pane"
    );
    common::pump_until(TIMEOUT, || {
        view.highlight().is_some_and(|(p, _)| p == 2) && view.visible_pages().contains(&2)
    });
    state.close_editor(&editor, true);
    common::pump_until(TIMEOUT, || state.active_editor().is_none());
    activate(&state, "win.sync-forward");
    let toast = "There is no source file open to show in the PDF".to_owned();
    common::pump_until(TIMEOUT, || toast_titles(&state).contains(&toast));
    state.window.destroy();
}

/// With `pdf.follow_cursor`, the PDF follows the cursor once it rests.
fn follow_cursor() {
    let dir = copy_proj("follow", true);
    let mut config = config();
    config.pdf.follow_cursor = true;
    let state = window(&dir, config);
    let editor = open(&state, &dir.join("main.tex"));
    wait_for_pages(&state);
    let view = view(&state);
    let buffer = editor.buffer();
    buffer.place_cursor(&buffer.iter_at_line(65).unwrap());
    common::pump_until(TIMEOUT, || view.highlight().is_some_and(|(p, _)| p == 1));
    state.window.destroy();
}

/// Acceptance: save → build → diagnostics in the Problems panel, gutter marks and underlines;
/// the PDF reloads (TeX errors with output); a fixed document clears them. A build with nothing
/// to do (latexmk: "All targets are up-to-date") reloads nothing; one after the PDF changed
/// does.
fn save_build_diagnostics() {
    if !have_latexmk() {
        return;
    }
    let dir = copy_proj("build", false);
    // What another program left beside the root: the first build replaces it with its own.
    let beside = dir.join("main.pdf");
    std::fs::write(&beside, "%PDF-1.5 from another program").unwrap();
    let copied = |built: &Path| {
        let (copy, pdf) = (
            std::fs::metadata(&beside).unwrap(),
            std::fs::metadata(built).unwrap(),
        );
        assert_eq!(
            copy.len(),
            pdf.len(),
            "main.pdf beside main.tex is the built one"
        );
        assert_eq!(copy.modified().unwrap(), pdf.modified().unwrap());
        assert_eq!(
            std::fs::read(&beside).unwrap(),
            std::fs::read(built).unwrap()
        );
    };
    let mut config = config();
    config.build.compiler = lemma_config::BuildCompiler::Latexmk;
    config.build.on_save = true;
    let state = window(&dir, config);
    let editor = open(&state, &dir.join("main.tex"));
    let build = state.build.get().unwrap();
    let outcomes = Rc::new(RefCell::new(Vec::new()));
    let seen = outcomes.clone();
    build.connect_finished(move |o| seen.borrow_mut().push(o.clone()));

    let buffer = editor.buffer();
    let mut iter = buffer.iter_at_line(65).unwrap();
    buffer.insert(&mut iter, "\\undefinedcommand ");
    state.save_document(editor.document());
    common::pump_until(BUILD_TIMEOUT, || outcomes.borrow().len() == 1);
    let outcome = outcomes.borrow()[0].clone();
    println!(
        "  first build: {:?}, exit {:?}, {:.1?}",
        outcome.status, outcome.exit_code, outcome.elapsed
    );
    assert_eq!(outcome.status, BuildStatus::Errors);
    assert!(outcome.has_output(), "exit {:?}", outcome.exit_code);
    // A PDF with errors is shown, so it is the one beside the root too.
    copied(&dir.join(".build/main.pdf"));
    assert!(
        state
            .build
            .get()
            .unwrap()
            .toast()
            .is_some_and(|t| t.title().is_some_and(|t| t.starts_with("Build failed")))
    );
    assert!(
        std::fs::read_to_string(dir.join("main.tex"))
            .unwrap()
            .contains("\\undefinedcommand"),
        "the buffer was saved before building"
    );

    let main = dir.join("main.tex");
    let problems = build.diagnostics().problems();
    let index = problems
        .iter()
        .position(|p| {
            p.path == main
                && p.line == Some(66)
                && p.severity == Severity::Error
                && p.message.contains("Undefined control sequence")
        })
        .unwrap_or_else(|| panic!("no error at main.tex:66 in {problems:#?}"));
    assert!(
        !buffer
            .source_marks_at_line(65, Some(ERROR_CATEGORY))
            .is_empty()
    );
    let tag = buffer.tag_table().lookup(ERROR_TAG).unwrap();
    assert!(buffer.iter_at_line(65).unwrap().has_tag(&tag));
    assert!(!buffer.iter_at_line(64).unwrap().has_tag(&tag));
    assert!(editor.view().shows_line_marks(), "the marks column appears");
    assert!(state.status.build.text().starts_with("Build failed"));
    let problems_page = state.sidebar.stack.page(&state.sidebar.problems);
    assert!(problems_page.needs_attention());

    // The PDF with the errors' output replaces the (missing) earlier one.
    let controller = state.pdf.get().unwrap();
    common::pump_until(TIMEOUT, || {
        controller.pdf() == Some(dir.join(".build/main.pdf"))
    });
    // Open PDF in Another App hands over the PDF the build made, in the hidden `.build`.
    let handed = Rc::new(RefCell::new(Vec::new()));
    let log = handed.clone();
    controller.set_launch_hook(Some(Box::new(move |handoff, pdf| {
        log.borrow_mut().push((handoff, pdf.to_path_buf()));
        true
    })));
    activate(&state, "win.pdf-open-external");
    assert_eq!(
        *handed.borrow(),
        [(
            lemma_app::pdf::pdf_controller::Handoff::Open,
            dir.join(".build/main.pdf")
        )]
    );
    buffer.place_cursor(&buffer.iter_at_line(60).unwrap());
    editor
        .view()
        .scroll_to_mark(&buffer.get_insert(), 0.0, true, 0.0, 0.3);
    review_snapshot(&state, "build-errors-editor");
    lemma_app::diagnostics_panel::reveal(&state);
    review_snapshot(&state, "build-errors-problems");

    // Activating the problem jumps to its line.
    buffer.place_cursor(&buffer.start_iter());
    build.diagnostics().activate(index);
    common::pump_until(TIMEOUT, || {
        buffer.iter_at_mark(&buffer.get_insert()).line() == 65
    });

    // The build thread precompiles the preamble once that build is shown.
    let format = dir.join(".build/.lemma-preamble/main/lemma-preamble.fmt");
    common::pump_until(BUILD_TIMEOUT, || format.is_file());

    // Fixing the error and saving again clears it, in a build with the precompiled preamble.
    let generation = controller.generation();
    let mut start = buffer.iter_at_line(65).unwrap();
    let mut end = start;
    end.forward_chars("\\undefinedcommand ".len() as i32);
    buffer.delete(&mut start, &mut end);
    state.save_document(editor.document());
    common::pump_until(BUILD_TIMEOUT, || outcomes.borrow().len() == 2);
    let outcome = outcomes.borrow()[1].clone();
    assert_eq!(outcome.status, BuildStatus::Success, "{outcome:?}");
    let log = std::fs::read_to_string(dir.join(".build/main.log")).unwrap();
    assert!(
        log.lines()
            .next()
            .is_some_and(|l| l.contains("format=main ")),
        "{}",
        log.lines().next().unwrap_or_default()
    );
    copied(&dir.join(".build/main.pdf"));
    assert!(
        build.toast().is_none(),
        "a good build with a good copy says nothing"
    );
    let problems = build.diagnostics().problems();
    assert!(
        problems.iter().all(|p| p.severity != Severity::Error),
        "{problems:#?}"
    );
    assert!(
        buffer
            .source_marks_at_line(65, Some(ERROR_CATEGORY))
            .is_empty()
    );
    assert!(!buffer.iter_at_line(65).unwrap().has_tag(&tag));
    // The marks column stays only while warnings with lines are left in main.tex.
    let marks_left = problems
        .iter()
        .any(|p| p.path == main && p.line.is_some() && p.severity == Severity::Warning);
    assert_eq!(editor.view().shows_line_marks(), marks_left);
    assert!(state.status.build.text().starts_with("Built in"));
    common::pump_until(TIMEOUT, || controller.generation() > generation);
    review_snapshot(&state, "build-clean");

    // F5 with nothing changed: latexmk runs no TeX, and its log still says "Output written".
    let shown = controller.generation();
    activate(&state, "win.build");
    common::pump_until(BUILD_TIMEOUT, || outcomes.borrow().len() == 3);
    let again = outcomes.borrow()[2].clone();
    assert_eq!(again.status, BuildStatus::Success, "{again:?}");
    assert_eq!(again.pdf, outcome.pdf);
    assert!(again.pdf_stamp.is_some());
    assert_eq!(again.pdf_stamp, outcome.pdf_stamp);
    copied(&dir.join(".build/main.pdf"));
    common::pump_for(Duration::from_millis(300));
    assert_eq!(
        controller.generation(),
        shown,
        "the same PDF is not reloaded"
    );
    assert!(controller.shows_requested());
    // After the PDF changed on disk, the next build reloads it.
    let pdf = dir.join(".build/main.pdf");
    std::fs::File::options()
        .write(true)
        .open(&pdf)
        .and_then(|f| f.set_modified(SystemTime::now()))
        .unwrap();
    activate(&state, "win.build");
    common::pump_until(BUILD_TIMEOUT, || outcomes.borrow().len() == 4);
    assert_ne!(outcomes.borrow()[3].pdf_stamp, again.pdf_stamp);
    copied(&pdf);
    common::pump_until(TIMEOUT, || controller.generation() > shown);
    // The preview stays on the build's PDF, beside its SyncTeX file, not on the copy.
    assert_eq!(controller.pdf(), Some(pdf.clone()));
    state.window.destroy();
}

/// Acceptance: Stop cancels a running build (the whole process group).
fn stop_cancels() {
    if !have_latexmk() {
        return;
    }
    let dir = common::temp_dir("stop");
    let tex = dir.join("loop.tex");
    std::fs::write(
        &tex,
        "\\documentclass{article}\n\\begin{document}\nx\\loop\\iftrue\\repeat\n\\end{document}\n",
    )
    .unwrap();
    let state = window(&dir, config());
    open(&state, &tex);
    let build = state.build.get().unwrap();
    let outcomes = Rc::new(RefCell::new(Vec::new()));
    let seen = outcomes.clone();
    build.connect_finished(move |o| seen.borrow_mut().push(o.clone()));
    build.request(Reason::Manual);
    common::pump_until(TIMEOUT, || build.is_running());
    review_snapshot(&state, "building");
    assert_eq!(
        state.header.build_button.action_name().as_deref(),
        Some("win.stop-build"),
        "the build button stops while building"
    );
    // Let TeX get into its loop.
    common::pump_for(Duration::from_millis(250));
    assert!(
        outcomes.borrow().is_empty(),
        "the loop does not end by itself"
    );
    activate(&state, "win.stop-build");
    common::pump_until(TIMEOUT, || outcomes.borrow().len() == 1);
    let outcome = outcomes.borrow()[0].clone();
    println!("  stopped after {:.1?}", outcome.elapsed);
    assert_eq!(outcome.status, BuildStatus::Cancelled);
    assert_eq!(state.status.build.text(), "Build stopped");
    assert_eq!(
        state.header.build_button.action_name().as_deref(),
        Some("win.build")
    );
    assert!(!build.is_running());
    state.window.destroy();
}

// ----- with a fake latexmk -----

/// A fake latexmk that appends its arguments to `calls.txt` next to it (and its process id to
/// `pids.txt`) and "builds" `main.tex` into `.build`: it fails with one TeX error while a file
/// `fail` lies next to it or `.build/main.aux` says `broken`, sleeps 30 s first while a file
/// `slow` does, and with `-c` removes the `.aux`, the log and `slow` (after 300 ms, so the
/// clean-up can be watched, and 30 s more while a file `slow-clean` lies next to it).
const FAKE_LATEXMK: &str = r#"#!/bin/sh
here="$(dirname "$0")"
echo "$*" >> "$here/calls.txt"
echo "$$" >> "$here/pids.txt"
case " $* " in
  *" -c "*)
    sleep 0.3
    [ -f "$here/slow-clean" ] && sleep 30
    rm -f .build/main.aux .build/main.log "$here/slow"
    exit 0 ;;
esac
[ -f "$here/slow" ] && sleep 30
mkdir -p .build
if [ -f "$here/fail" ] || grep -q broken .build/main.aux 2>/dev/null; then
  printf '(./main.tex\n./main.tex:3: Undefined control sequence.\nl.3 \\foo\n\n)\n' > .build/main.log
  exit 12
fi
printf '\\relax\n' > .build/main.aux
printf '(./main.tex)\n' > .build/main.log
exit 0
"#;

const SIMPLE_DOC: &str = "\\documentclass{article}\n\\begin{document}\nx\n\\end{document}\n";

/// A project with `main.tex` and, in a directory of its own, the fake latexmk; returns the
/// project and the fake.
fn fake_latexmk_project(name: &str) -> (PathBuf, PathBuf) {
    common::require_shell_scripts();
    let dir = common::temp_dir(name).canonical().unwrap();
    std::fs::write(dir.join("main.tex"), SIMPLE_DOC).unwrap();
    let bin = common::temp_dir(&format!("{name}-bin"));
    // Copied into place by `cp`: had this process written it, a child forked meanwhile by a
    // build thread could still hold it open for writing when it runs ("Text file busy").
    let source = bin.join("latexmk.src");
    std::fs::write(&source, FAKE_LATEXMK).unwrap();
    let latexmk = bin.join("latexmk");
    let copied = Command::new("cp").arg(&source).arg(&latexmk).status();
    assert!(copied.is_ok_and(|s| s.success()));
    let chmod = Command::new("chmod").arg("755").arg(&latexmk).status();
    assert!(chmod.is_ok_and(|s| s.success()));
    (dir, latexmk)
}

/// The fake latexmk's calls so far, one argument line each.
fn fake_calls(latexmk: &Path) -> Vec<String> {
    std::fs::read_to_string(latexmk.with_file_name("calls.txt"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Collects every finished build's outcome.
fn record_outcomes(state: &WindowState) -> Rc<RefCell<Vec<lemma_build::BuildOutcome>>> {
    let outcomes = Rc::new(RefCell::new(Vec::new()));
    let seen = outcomes.clone();
    state
        .build
        .get()
        .unwrap()
        .connect_finished(move |o| seen.borrow_mut().push(o.clone()));
    outcomes
}

/// Counts how often `toast` is dismissed.
fn count_dismissals(toast: &adw::Toast) -> Rc<Cell<u32>> {
    let count = Rc::new(Cell::new(0));
    let seen = count.clone();
    toast.connect_dismissed(move |_| seen.set(seen.get() + 1));
    count
}

/// F5 when no main document is found asks which file it is ("Choose the Main Document", here
/// answered by the test's hook): Cancel is no error, so nothing is toasted or written in the
/// status bar, and nothing builds; a file chosen is built.
fn f5_asks_for_the_main_document() {
    let (project, latexmk) = fake_latexmk_project("ask-root");
    let dir = common::temp_dir("ask-root-notes");
    std::fs::write(
        dir.join("notes.tex"),
        "Just a fragment, no \\documentclass.\n",
    )
    .unwrap();
    let mut config = config();
    config.build.latexmk = latexmk.clone();
    let state = window(&dir, config);
    open(&state, &dir.join("notes.tex"));
    let build = state.build.get().unwrap();
    let outcomes = record_outcomes(&state);
    let answer: Rc<RefCell<Option<PathBuf>>> = Rc::default();
    let asked = Rc::new(Cell::new(0));
    let (chosen, count) = (answer.clone(), asked.clone());
    build_ui::set_root_dialog_hook(Some(Box::new(move || {
        count.set(count.get() + 1);
        chosen.borrow().clone()
    })));
    let status = state.status.build.text();
    build.request(Reason::Manual);
    common::pump_until(TIMEOUT, || asked.get() == 1);
    common::pump_for(Duration::from_millis(300));
    assert!(build.toast().is_none(), "Cancel is no error");
    assert_eq!(state.status.build.text(), status);
    assert!(outcomes.borrow().is_empty());
    assert!(fake_calls(&latexmk).is_empty());
    // A file chosen is built.
    answer.replace(Some(project.join("main.tex")));
    build.request(Reason::Manual);
    common::pump_until(TIMEOUT, || outcomes.borrow().len() == 1);
    assert_eq!(asked.get(), 2);
    assert_eq!(fake_calls(&latexmk).len(), 1);
    build_ui::set_root_dialog_hook(None);
    state.window.destroy();
}

/// Each build's toast replaces the one before: failing builds leave one toast (with the latest
/// count), not a queue of them, and a build that succeeds withdraws it.
fn build_toasts_replace() {
    let (dir, latexmk) = fake_latexmk_project("toasts");
    let fail = latexmk.with_file_name("fail");
    std::fs::write(&fail, "").unwrap();
    let mut config = config();
    config.build.latexmk = latexmk.clone();
    let state = window(&dir, config);
    open(&state, &dir.join("main.tex"));
    let build = state.build.get().unwrap();
    let outcomes = record_outcomes(&state);

    build.request(Reason::Manual);
    common::pump_until(TIMEOUT, || outcomes.borrow().len() == 1);
    assert_eq!(outcomes.borrow()[0].status, BuildStatus::Errors);
    let first = build.toast().expect("a failed build is toasted");
    assert_eq!(first.title().as_deref(), Some("Build failed: 1 error"));
    let first_dismissed = count_dismissals(&first);

    // A save while the error remains: its toast takes the place of the first.
    build.request(Reason::Save);
    common::pump_until(TIMEOUT, || outcomes.borrow().len() == 2);
    assert_eq!(first_dismissed.get(), 1, "the first toast is withdrawn");
    let second = build.toast().expect("the second build's toast");
    assert_ne!(second, first);
    assert_eq!(second.title().as_deref(), Some("Build failed: 1 error"));
    let second_dismissed = count_dismissals(&second);

    // Fixed: the success withdraws the failure's toast and shows none of its own.
    std::fs::remove_file(&fail).unwrap();
    build.request(Reason::Save);
    common::pump_until(TIMEOUT, || outcomes.borrow().len() == 3);
    assert_eq!(outcomes.borrow()[2].status, BuildStatus::Success);
    assert_eq!(second_dismissed.get(), 1);
    assert!(build.toast().is_none());
    assert_eq!(fake_calls(&latexmk).len(), 3);
    state.window.destroy();
}

/// Without latexmk, a build says what to install. F5 says it every time; the automatic builds
/// (saves, the agent) once, then only in the status bar, until a latexmk starts again.
fn missing_latexmk() {
    let (dir, fake) = fake_latexmk_project("no-latexmk");
    let missing = dir.join("no-such-dir/latexmk");
    let mut config = config();
    config.build.latexmk = missing.clone();
    let state = window(&dir, config.clone());
    open(&state, &dir.join("main.tex"));
    let build = state.build.get().unwrap();
    let outcomes = record_outcomes(&state);
    let built = |n: usize| common::pump_until(TIMEOUT, || outcomes.borrow().len() == n);
    let missing_text = "Not built: latexmk not found";

    build.request(Reason::Save);
    built(1);
    assert_eq!(
        outcomes.borrow()[0].status,
        BuildStatus::SpawnFailed(LATEXMK_MISSING.to_owned())
    );
    assert_eq!(state.status.build.text(), missing_text);
    let toast = build.toast().expect("the first automatic build explains");
    assert_eq!(toast.title().as_deref(), Some(LATEXMK_MISSING));
    let dismissed = count_dismissals(&toast);
    review_snapshot(&state, "build-latexmk-missing");

    // The next save says nothing new, and leaves the explanation alone.
    build.request(Reason::Save);
    built(2);
    assert_eq!(build.toast().as_ref(), Some(&toast));
    assert_eq!(dismissed.get(), 0);
    assert_eq!(state.status.build.text(), missing_text);
    // Gone (its timeout): the agent's builds bring it back no more.
    toast.dismiss();
    assert!(build.toast().is_none());
    build.request(Reason::AgentTurnEnd);
    built(3);
    build.request(Reason::AgentCompile);
    built(4);
    assert!(build.toast().is_none());
    assert_eq!(state.status.build.text(), missing_text);

    // F5 always explains.
    build.request(Reason::Manual);
    built(5);
    let manual = build.toast().expect("F5 explains");
    assert_eq!(manual.title().as_deref(), Some(LATEXMK_MISSING));

    // A build that fails without starting a latexmk (this one cannot be executed) does not
    // bring the advice back: the save after it withdraws that build's toast and says nothing new.
    let unrunnable = fake.with_file_name("latexmk-not-executable");
    std::fs::write(&unrunnable, "#!/bin/sh\nexit 0\n").unwrap();
    let mut refused = config.clone();
    refused.build.latexmk = unrunnable;
    state.set_config(Rc::new(refused));
    build.request(Reason::Save);
    built(6);
    assert!(
        matches!(&outcomes.borrow()[5].status, BuildStatus::SpawnFailed(e) if e != LATEXMK_MISSING),
        "{:?}",
        outcomes.borrow()[5].status
    );
    let could_not = build.toast().expect("the failure is toasted");
    assert!(
        could_not
            .title()
            .is_some_and(|t| t.starts_with("Could not build: cannot run ")),
        "{:?}",
        could_not.title()
    );
    let withdrawn = count_dismissals(&could_not);
    state.set_config(Rc::new(config.clone()));
    build.request(Reason::Save);
    built(7);
    assert_eq!(state.status.build.text(), missing_text);
    assert!(build.toast().is_none(), "nothing new: {:?}", build.toast());
    assert_eq!(withdrawn.get(), 1, "the failure before is withdrawn");

    // Once a latexmk runs, a missing one is explained again.
    let mut working = config.clone();
    working.build.latexmk = fake;
    state.set_config(Rc::new(working));
    build.request(Reason::Save);
    built(8);
    assert_eq!(outcomes.borrow()[7].status, BuildStatus::Success);
    assert!(build.toast().is_none(), "the success withdraws the advice");
    state.set_config(Rc::new(config));
    build.request(Reason::Save);
    built(9);
    let again = build.toast().expect("explained again");
    assert_eq!(again.title().as_deref(), Some(LATEXMK_MISSING));
    assert!(!missing.exists());
    state.window.destroy();
}

/// End-to-end GUI build using rsT (`rstex`): compiles a document, renders the PDF in the preview
/// pane, shows diagnostics while still reloading the PDF on non-fatal TeX errors, and cleans +
/// rebuilds cleanly via `win.clean-build`. Skipped when `rstex` is not installed.
fn rstex_builds_in_window() {
    let rstex = std::env::var_os("RSTEX")
        .map(PathBuf::from)
        .and_then(|p| lemma_build::resolve_rstex(&p))
        .or_else(|| lemma_build::resolve_rstex(Path::new("rstex")));
    let Some(rstex) = rstex else {
        eprintln!("SKIP: rstex not found");
        return;
    };
    let dir = common::temp_dir("rstex-gui");
    let main = dir.join("main.tex");
    std::fs::write(
        &main,
        "\\documentclass{article}\n\\begin{document}\nHello from rsT.\n\\end{document}\n",
    )
    .unwrap();
    let mut cfg = config();
    cfg.build.compiler = lemma_config::BuildCompiler::Rstex;
    cfg.build.rstex = rstex;
    let state = window(&dir, cfg);
    open(&state, &main);
    let build = state.build.get().unwrap();
    let pdf = state.pdf.get().unwrap();
    let outcomes = record_outcomes(&state);
    let built = |n: usize| common::pump_until(TIMEOUT, || outcomes.borrow().len() == n);

    build.request(Reason::Manual);
    built(1);
    assert_eq!(outcomes.borrow()[0].status, BuildStatus::Success);
    assert!(outcomes.borrow()[0].has_output());
    assert!(dir.join(".build/main.rstex.log").is_file());
    assert!(
        dir.join("main.pdf").is_file(),
        "copy_pdf copies next to root"
    );
    common::pump_until(TIMEOUT, || {
        pdf.shows_requested() && pdf.view().page_count() == 1
    });

    // Non-fatal TeX error still reports diagnostics AND reloads the PDF (has_output).
    let editor = state.active_editor().unwrap();
    editor.buffer().set_text(
        "\\documentclass{article}\n\\begin{document}\nHello \\undefinedrstexcmd world.\n\\end{document}\n",
    );
    build.request(Reason::Manual);
    built(2);
    assert_eq!(outcomes.borrow()[1].status, BuildStatus::Errors);
    assert!(outcomes.borrow()[1].has_output());
    let (errors, _, _) = build.diagnostics().counts();
    assert!(errors >= 1, "expected diagnostic error");

    // Clean Build Files and Rebuild succeeds with rsT.
    editor.buffer().set_text(
        "\\documentclass{article}\n\\begin{document}\nClean rebuild OK.\n\\end{document}\n",
    );
    gio::prelude::ActionGroupExt::activate_action(&state.window, "clean-build", None);
    built(3);
    assert_eq!(outcomes.borrow()[2].status, BuildStatus::Success);
    assert_eq!(build.diagnostics().counts().0, 0);
    state.window.destroy();
}

/// Clean Build Files and Rebuild: stops the running build, runs `latexmk -c` with the build's
/// engine flag and output directory, then builds again, which a stale `.aux` no longer breaks.
/// Stop drops the clean-up before it starts, and stops it while it runs.
fn clean_and_rebuild() {
    let (dir, latexmk) = fake_latexmk_project("clean");
    let mut config = config();
    config.build.latexmk = latexmk.clone();
    let state = window(&dir, config);
    let build = state.build.get().unwrap();
    let outcomes = record_outcomes(&state);

    // Asked for with nothing to build: the clean-up goes with the build that cannot start, and
    // the next build does not clean.
    activate(&state, "win.clean-build");
    common::pump_until(TIMEOUT, || {
        build
            .toast()
            .is_some_and(|t| t.title().as_deref() == Some("Open a document to build"))
    });
    open(&state, &dir.join("main.tex"));

    // A broken `.aux` fails every build.
    std::fs::create_dir_all(dir.join(".build")).unwrap();
    std::fs::write(dir.join(".build/main.aux"), "broken\n").unwrap();
    build.request(Reason::Manual);
    common::pump_until(TIMEOUT, || outcomes.borrow().len() == 1);
    assert_eq!(outcomes.borrow()[0].status, BuildStatus::Errors);
    assert_eq!(fake_calls(&latexmk).len(), 1, "no clean-up");

    // Another build runs (slowly, until the clean-up) when the clean-up is asked for: it is
    // stopped first.
    let slow = latexmk.with_file_name("slow");
    std::fs::write(&slow, "").unwrap();
    build.request(Reason::Save);
    common::pump_until(TIMEOUT, || fake_calls(&latexmk).len() == 2);
    activate(&state, "win.clean-build");
    common::pump_until(TIMEOUT, || {
        state.status.build.text() == "Cleaning and building main.tex…"
    });
    common::pump_until(TIMEOUT, || outcomes.borrow().len() == 3);
    let statuses: Vec<BuildStatus> = outcomes.borrow().iter().map(|o| o.status.clone()).collect();
    assert_eq!(
        statuses,
        [
            BuildStatus::Errors,
            BuildStatus::Cancelled,
            BuildStatus::Success
        ]
    );
    let calls = fake_calls(&latexmk);
    assert_eq!(calls.len(), 4, "{calls:#?}");
    assert_eq!(calls[2], "-pdf -bibtex-cond1 -c -outdir=.build ./main.tex");
    assert!(calls[3].starts_with("-pdf -synctex=1 "), "{calls:#?}");
    assert_eq!(
        std::fs::read_to_string(dir.join("main.tex")).unwrap(),
        SIMPLE_DOC
    );
    assert!(state.status.build.text().starts_with("Built in"));
    assert!(build.diagnostics().problems().is_empty());

    // A Stop before the build starts drops the clean-up with it.
    std::fs::write(&slow, "").unwrap();
    build.request(Reason::Manual);
    common::pump_until(TIMEOUT, || fake_calls(&latexmk).len() == 5);
    activate(&state, "win.clean-build");
    activate(&state, "win.stop-build");
    common::pump_until(TIMEOUT, || outcomes.borrow().len() == 4);
    assert_eq!(outcomes.borrow()[3].status, BuildStatus::Cancelled);
    std::fs::remove_file(&slow).unwrap();
    common::pump_for(Duration::from_millis(500));
    assert_eq!(outcomes.borrow().len(), 4, "nothing builds after the Stop");
    build.request(Reason::Manual);
    common::pump_until(TIMEOUT, || outcomes.borrow().len() == 5);
    let calls = fake_calls(&latexmk);
    assert!(calls[5..].iter().all(|c| !c.contains(" -c ")), "{calls:#?}");

    // A Stop while the clean-up runs stops it, and nothing builds after it.
    let slow_clean = latexmk.with_file_name("slow-clean");
    std::fs::write(&slow_clean, "").unwrap();
    std::fs::write(dir.join(".build/main.aux"), "broken\n").unwrap();
    let before = fake_calls(&latexmk).len();
    activate(&state, "win.clean-build");
    common::pump_until(TIMEOUT, || fake_calls(&latexmk).len() == before + 1);
    activate(&state, "win.stop-build");
    common::pump_until(TIMEOUT, || outcomes.borrow().len() == 6);
    assert_eq!(outcomes.borrow()[5].status, BuildStatus::Cancelled);
    assert_eq!(state.status.build.text(), "Build stopped");
    common::pump_for(Duration::from_millis(300));
    let calls = fake_calls(&latexmk);
    assert_eq!(calls.len(), before + 1, "{calls:#?}");
    assert!(calls[before].contains(" -c "), "{calls:#?}");
    assert!(
        dir.join(".build/main.aux").exists(),
        "the clean-up was stopped"
    );
    std::fs::remove_file(&slow_clean).unwrap();
    state.window.destroy();
}

/// Whether the process `pid` still runs (`kill -0`).
fn process_runs(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// A Stop right after a build started, before the main loop heard that latexmk runs, stops
/// latexmk at once, without the main loop. A window closed then (a save's build, and Ctrl+Q at
/// once) stops its build this way as its state goes, and the main loop may never run again (the
/// application ends): latexmk must not outlive Lemma. (The test's window keeps its state, so
/// the Stop is the action's.)
fn a_stop_reaches_a_build_that_just_started() {
    let (dir, latexmk) = fake_latexmk_project("close-stops");
    let slow = latexmk.with_file_name("slow");
    std::fs::write(&slow, "").unwrap();
    let mut config = config();
    config.build.latexmk = latexmk.clone();
    let state = window(&dir, config);
    open(&state, &dir.join("main.tex"));
    let build = state.build.get().unwrap();
    build.request(Reason::Manual);
    // The iteration that started the build is over; its thread's messages wait for the next.
    common::pump_until(TIMEOUT, || build.is_running());
    let pids = latexmk.with_file_name("pids.txt");
    let deadline = Instant::now() + TIMEOUT;
    let pid = loop {
        let text = std::fs::read_to_string(&pids).unwrap_or_default();
        if let Some(pid) = text.lines().next() {
            break pid.to_owned();
        }
        assert!(Instant::now() < deadline, "latexmk did not start");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(process_runs(&pid));
    activate(&state, "win.stop-build");
    // Without the main loop.
    let deadline = Instant::now() + Duration::from_secs(5);
    while process_runs(&pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let survived = process_runs(&pid);
    std::fs::remove_file(&slow).unwrap();
    common::pump_until(TIMEOUT, || !build.is_running());
    assert!(!survived, "latexmk runs on after the Stop");
    assert_eq!(state.status.build.text(), "Build stopped");
    state.window.destroy();
}

/// A build stopped by its timeout says the timeout it ran with, also when `[build] timeout_s`
/// changed while it ran.
fn a_timed_out_build_names_its_own_timeout() {
    let (dir, latexmk) = fake_latexmk_project("timeout");
    let slow = latexmk.with_file_name("slow");
    std::fs::write(&slow, "").unwrap();
    let mut config = config();
    config.build.latexmk = latexmk.clone();
    config.build.timeout_s = 1;
    let state = window(&dir, config.clone());
    open(&state, &dir.join("main.tex"));
    let build = state.build.get().unwrap();
    let outcomes = record_outcomes(&state);
    build.request(Reason::Manual);
    common::pump_until(TIMEOUT, || build.is_running());
    let mut longer = config;
    longer.build.timeout_s = 600;
    state.set_config(Rc::new(longer));
    common::pump_until(TIMEOUT, || outcomes.borrow().len() == 1);
    std::fs::remove_file(&slow).unwrap();
    assert_eq!(outcomes.borrow()[0].status, BuildStatus::TimedOut);
    assert_eq!(state.status.build.text(), "Build timed out");
    let toast = build.toast().expect("a timeout is toasted");
    assert_eq!(
        toast.title().as_deref(),
        Some("Build timed out after 1 s and was stopped")
    );
    state.window.destroy();
}

mod regress_c {
    //! Regression tests for PDF view and controller defects found in the M1 review (area C).
    //!
    //! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_regress_c`.
    //!
    //! Most tests drive a bare [`PdfView`] with a fake PDF thread: the test captures the view's
    //! render requests and answers them with plain grey bitmaps of the right size, so the order of
    //! deliveries and frames is deterministic. The others use the real window, controller and PDF
    //! thread on the committed fixtures.

    use super::common;

    use super::common::Canonical as _;

    use adw::prelude::*;
    use gtk::{graphene, gsk};
    use lemma_app::pdf::pdf_view::{self, PdfView};
    use lemma_app::window::WindowState;
    use lemma_app::workspace::Workspace;
    use lemma_config::Config;
    use lemma_core::ProjectRoot;
    use lemma_pdf::{PageKey, RenderReq, Rendered, page_pixels, scale_q, tile_rect};
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    pub(super) const TESTS: &[common::Test] = &[
        (
            "regress_prefetch_overflow_evicts_visible_page",
            prefetch_overflow_evicts_visible_page,
        ),
        (
            "regress_prefetch_overflow_rerenders_on_every_scroll",
            prefetch_overflow_rerenders_on_every_scroll,
        ),
        (
            "regress_cache_smaller_than_a_page_never_shows_it",
            cache_smaller_than_a_page_never_shows_it,
        ),
        (
            "regress_rebuild_blanks_tiled_pages",
            rebuild_blanks_tiled_pages,
        ),
        (
            "zoom_in_the_tiled_range_keeps_the_old_tiles",
            zoom_in_the_tiled_range_keeps_the_old_tiles,
        ),
        (
            "regress_reload_with_wider_page_keeps_stale_render_scale",
            reload_with_wider_page_keeps_stale_render_scale,
        ),
        (
            "regress_other_pdf_keeps_the_previous_anchor",
            other_pdf_keeps_the_previous_anchor,
        ),
        (
            "regress_hidden_pane_renders_on_rebuild",
            hidden_pane_renders_on_rebuild,
        ),
        (
            "regress_hiding_does_not_cancel_inflight_renders",
            hiding_does_not_cancel_inflight_renders,
        ),
        // Last: a failing run leaves seconds of work queued on the main loop.
        (
            "regress_huge_mediabox_blocks_the_main_thread",
            huge_mediabox_blocks_the_main_thread,
        ),
    ];

    const TIMEOUT: Duration = Duration::from_secs(20);
    const A4: (f64, f64) = (595.276, 841.89);
    const LETTER: (f64, f64) = (612.0, 792.0);
    const MIB: f64 = 1048576.0;

    // ----- A bare PdfView with a fake PDF thread -----

    /// A `PdfView` in its own window whose render requests are captured instead of rendered.
    struct Bench {
        window: gtk::Window,
        view: PdfView,
        requests: Rc<RefCell<Vec<Vec<RenderReq>>>>,
        sizes: RefCell<Vec<(f64, f64)>>,
    }

    impl Bench {
        fn new(cache_bytes: usize) -> Self {
            let view = PdfView::new(cache_bytes);
            let requests = Rc::new(RefCell::new(Vec::new()));
            let sink = requests.clone();
            view.set_request_handler(move |reqs| sink.borrow_mut().push(reqs));
            let scroller = gtk::ScrolledWindow::builder()
                .child(&view)
                .hexpand(true)
                .vexpand(true)
                .build();
            let window = gtk::Window::builder()
                .default_width(800)
                .default_height(700)
                .child(&scroller)
                .build();
            window.present();
            common::pump_until(TIMEOUT, || {
                view.is_mapped() && view.width() > 0 && view.height() > 0
            });
            Self {
                window,
                view,
                requests,
                sizes: RefCell::new(Vec::new()),
            }
        }

        /// Shows a document of `generation` with these page sizes (what `PdfEvent::Opened` does).
        fn open(&self, generation: u64, sizes: Vec<(f64, f64)>) {
            self.sizes.replace(sizes.clone());
            self.view.set_document(generation, sizes);
        }

        /// Answers `reqs` in order, like the PDF thread. With `draw_between`, the view draws a frame
        /// after each bitmap (a live window on a fast display); otherwise the bitmaps all arrive
        /// before the next frame (Broadway, or a window that is not being drawn).
        fn deliver(&self, reqs: &[RenderReq], draw_between: bool, grey: f64) -> usize {
            for req in reqs {
                let size = self.sizes.borrow()[req.key.page as usize];
                self.view.add_rendered(bitmap(req.key, size, grey));
                if draw_between {
                    draw(&self.view);
                }
            }
            reqs.len()
        }

        /// Acts as the PDF thread until the view stops asking (latest request wins); returns the
        /// number of bitmaps delivered.
        fn serve(&self, draw_between: bool, grey: f64) -> usize {
            let deadline = Instant::now() + TIMEOUT;
            let mut delivered = 0;
            let mut quiet_since = Instant::now();
            loop {
                common::pump_for(Duration::from_millis(20));
                let latest = std::mem::take(&mut *self.requests.borrow_mut()).pop();
                match latest {
                    Some(reqs) if !reqs.is_empty() => {
                        delivered += self.deliver(&reqs, draw_between, grey);
                        quiet_since = Instant::now();
                    }
                    _ if quiet_since.elapsed() > Duration::from_millis(80) => return delivered,
                    _ => {}
                }
                assert!(Instant::now() < deadline, "the view keeps requesting");
            }
        }

        /// Sets the zoom so that zoom × device scale is `scale` and waits for the re-render scale.
        fn zoom_to_scale(&self, scale: f64) -> u16 {
            let view = &self.view;
            view.set_zoom(scale / view.device_scale(), None);
            let q = scale_q(view.zoom(), view.device_scale());
            common::pump_until(TIMEOUT, || view.render_scale_q() == q);
            q
        }

        fn rendered(&self) -> Vec<(u32, bool)> {
            let view = &self.view;
            view.visible_pages()
                .map(|p| (p, view.is_page_rendered(p)))
                .collect()
        }
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            self.window.destroy();
        }
    }

    /// A uniform grey bitmap for `key` of a page of `size_bp`.
    fn bitmap(key: PageKey, size_bp: (f64, f64), grey: f64) -> Rendered {
        let (width, height) = match key.tile {
            None => page_pixels(size_bp, key.scale_q),
            Some(tile) => {
                let (_, _, w, h) = tile_rect(size_bp, key.scale_q, tile);
                (w, h)
            }
        };
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, width, height).unwrap();
        {
            let cr = cairo::Context::new(&surface).unwrap();
            cr.set_source_rgb(grey, grey, grey);
            cr.paint().unwrap();
        }
        let stride = surface.stride();
        let data = surface.take_data().unwrap();
        Rendered {
            key,
            width,
            height,
            stride,
            data,
        }
    }

    /// Draws a real frame of the view (so it draws, and uses, its textures) and returns the view's
    /// render node from it. (A widget's cached node is dropped whenever it queues a redraw, so it
    /// is taken right after the paint.)
    fn draw(view: &PdfView) -> gsk::RenderNode {
        let clock = view.frame_clock().expect("the view is realized");
        let node = Rc::new(RefCell::new(None));
        let (target, slot) = (view.clone(), node.clone());
        let handler = clock.connect_after_paint(move |_| {
            if slot.borrow().is_none() {
                let paintable = gtk::WidgetPaintable::new(Some(&target));
                let snapshot = gtk::Snapshot::new();
                let (w, h) = (f64::from(target.width()), f64::from(target.height()));
                paintable.snapshot(&snapshot, w, h);
                slot.replace(snapshot.to_node());
            }
        });
        view.queue_draw();
        common::pump_until(TIMEOUT, || node.borrow().is_some());
        clock.disconnect(handler);
        node.take().expect("a render node")
    }

    /// The view's pixels now (BGRA), rendered with the cairo renderer.
    fn render(view: &PdfView) -> (i32, i32, Vec<u8>) {
        let (width, height) = (view.width(), view.height());
        let node = draw(view);
        let renderer = gsk::CairoRenderer::new();
        renderer.realize(None).expect("a cairo renderer");
        let viewport = graphene::Rect::new(0.0, 0.0, width as f32, height as f32);
        let texture = renderer.render_texture(&node, Some(&viewport));
        renderer.unrealize();
        let stride = width as usize * 4;
        let mut pixels = vec![0; stride * height as usize];
        texture.download(&mut pixels, stride);
        (width, height, pixels)
    }

    fn lightness(pixels: &[u8], width: i32, x: i32, y: i32) -> f64 {
        let i = (y as usize * width as usize + x as usize) * 4;
        f64::from(u16::from(pixels[i]) + u16::from(pixels[i + 1]) + u16::from(pixels[i + 2])) / 3.0
    }

    /// Scrolls so that the boundary between `page - 1` and `page` is in the middle of the view.
    fn straddle(view: &PdfView, page: u32) {
        let layout = view.layout().unwrap();
        let (_, y, _, _) = layout.page_rect(page, view.zoom(), f64::from(view.width()));
        view.set_scroll_position(0.0, y - f64::from(view.height()) / 2.0);
    }

    /// C1: at zoom × scale 2.75 (HiDPI fit-width in an ~800 px pane is the same) an A4
    /// page is 15.2 MB, so two visible pages plus the two prefetch pages exceed the 48 MiB cache.
    /// When the four bitmaps arrive before the next frame, inserting the last one evicts the first,
    /// a visible page, and nothing asks for it again: it stays blank until the next scroll.
    fn prefetch_overflow_evicts_visible_page() {
        let bench = Bench::new(48 << 20);
        let view = &bench.view;
        bench.open(1, vec![A4; 50]);
        bench.serve(false, 0.5);
        let q = bench.zoom_to_scale(2.75);
        bench.serve(false, 0.5);
        straddle(view, 5);
        bench.serve(false, 0.5);
        let rendered = bench.rendered();
        println!(
            "  q {q}, visible {:?} rendered {rendered:?}, outstanding {}, cache {:.1}/{:.1} MiB",
            view.visible_pages(),
            view.outstanding_requests(),
            view.cache_used() as f64 / MIB,
            view.cache_cap() as f64 / MIB
        );
        assert_eq!(rendered.len(), 2, "two pages in view");
        assert!(
            rendered.iter().all(|&(_, done)| done),
            "a visible page has no bitmap and none is pending: {rendered:?}"
        );
    }

    /// C1: in the same situation on a live display (a frame after every bitmap keeps the visible
    /// pages), the two prefetch pages keep evicting each other: every scroll by a few pixels, which
    /// brings no new page into view, makes the PDF thread render a whole page again.
    fn prefetch_overflow_rerenders_on_every_scroll() {
        let bench = Bench::new(48 << 20);
        let view = &bench.view;
        bench.open(1, vec![A4; 50]);
        bench.serve(true, 0.5);
        bench.zoom_to_scale(2.75);
        bench.serve(true, 0.5);
        straddle(view, 5);
        bench.serve(true, 0.5);
        view.reset_snapshot_time();
        draw(view);
        assert!(
            view.max_snapshot_time() > Duration::ZERO,
            "the forced frames reach the view"
        );
        let visible = view.visible_pages();
        let mut rerendered = 0;
        for step in 0..4 {
            let (x, y) = view.scroll_position();
            let dy = if step % 2 == 0 { 4.0 } else { -4.0 };
            view.set_scroll_position(x, y + dy);
            rerendered += bench.serve(true, 0.5);
            assert_eq!(view.visible_pages(), visible);
        }
        println!(
            "  4 scrolls of 4 px over pages {visible:?}: {rerendered} page renders, cache {:.1} MiB",
            view.cache_used() as f64 / MIB
        );
        assert_eq!(
            rerendered, 0,
            "scrolling within the same pages re-renders pages"
        );
    }

    /// C2: zoomed into the tiled range (scale 3.5: an A4 page is 24.6 MB, so it is rendered in
    /// tiles), a rebuild must keep the old tiles on screen until the new ones arrive
    /// (ARCHITECTURE §6 "Reload"). Only whole-page textures stand in, so the page turns blank.
    fn rebuild_blanks_tiled_pages() {
        let bench = Bench::new(48 << 20);
        let view = &bench.view;
        bench.open(1, vec![A4; 20]);
        bench.serve(false, 0.5);
        let q = bench.zoom_to_scale(3.5);
        assert!(lemma_pdf::tile_grid(A4, q).is_some(), "tiled at q {q}");
        view.goto_page(12);
        // Black tiles, so the page's content is easy to tell from white paper.
        bench.serve(false, 0.0);
        assert!(view.is_page_rendered(12));
        let (w, h) = (view.width(), view.height());
        let (width, _, pixels) = render(view);
        let before = lightness(&pixels, width, w / 2, h / 2);

        // A rebuild: generation 2 of the same document; its tiles have not arrived yet.
        bench.open(2, vec![A4; 20]);
        common::pump_for(Duration::from_millis(100));
        let (width, _, pixels) = render(view);
        let after = lightness(&pixels, width, w / 2, h / 2);
        println!(
            "  q {q}: view centre lightness {before:.0} before the rebuild, {after:.0} right after; \
             cache {:.1} MiB",
            view.cache_used() as f64 / MIB
        );
        assert!(before < 64.0, "the tiles are drawn ({before})");
        assert!(
            after < 64.0,
            "the old tiles must stay on screen until the new ones arrive, but the page is blank \
             ({after})"
        );
    }

    /// C2 (zoom): zooming within the tiled range changes the render scale; until the tiles of the
    /// new scale arrive, the tiles of the old one are stretched in their place rather than the page
    /// turning blank (it has no whole-page texture to fall back on).
    fn zoom_in_the_tiled_range_keeps_the_old_tiles() {
        let bench = Bench::new(48 << 20);
        let view = &bench.view;
        bench.open(1, vec![A4; 20]);
        bench.serve(false, 0.5);
        let q = bench.zoom_to_scale(3.5);
        view.goto_page(12);
        bench.serve(false, 0.0);
        assert!(view.is_page_rendered(12));
        let (w, h) = (view.width(), view.height());

        // Zoom in further; the new tiles are requested but not delivered.
        let new_q = bench.zoom_to_scale(4.0);
        assert!(lemma_pdf::tile_grid(A4, new_q).is_some() && new_q != q);
        common::pump_for(Duration::from_millis(100));
        assert!(!view.is_page_rendered(12), "no tiles of the new scale yet");
        let (width, _, pixels) = render(view);
        let centre = lightness(&pixels, width, w / 2, h / 2);
        println!("  q {q} -> {new_q}: view centre lightness {centre:.0} before the new tiles");
        assert!(
            centre < 64.0,
            "the old tiles must stand in until the new ones arrive ({centre})"
        );
    }

    /// C8: in fit-width mode, a rebuilt PDF whose widest page changed (here a landscape page was
    /// added) gets a new zoom, but the render scale stays at the old value, so pages are rendered
    /// too large or too small (blurry) for good; Ctrl+0 (fit width) does not fix it either.
    fn reload_with_wider_page_keeps_stale_render_scale() {
        let bench = Bench::new(48 << 20);
        let view = &bench.view;
        bench.open(1, vec![LETTER; 3]);
        bench.serve(false, 0.5);
        let ds = view.device_scale();
        let first = (view.zoom(), view.render_scale_q());
        assert_eq!(first.1, scale_q(first.0, ds));

        bench.open(2, vec![LETTER, (792.0, 612.0), LETTER]);
        common::pump_for(Duration::from_millis(400));
        bench.serve(false, 0.5);
        let reloaded = (view.zoom(), view.render_scale_q());

        view.set_fit_width();
        common::pump_for(Duration::from_millis(400));
        bench.serve(false, 0.5);
        let fitted = (view.zoom(), view.render_scale_q());
        println!(
            "  zoom/scale_q: first {first:?}, after the rebuild {reloaded:?} (want q {}), after \
             Ctrl+0 {fitted:?} (want q {})",
            scale_q(reloaded.0, ds),
            scale_q(fitted.0, ds)
        );
        assert_ne!(first.0, reloaded.0, "the fit-width zoom changed");
        assert!(
            reloaded.1 == scale_q(reloaded.0, ds) && fitted.1 == scale_q(fitted.0, ds),
            "the render scale must follow the zoom after a rebuild (and after Ctrl+0)"
        );
    }

    // ----- The real window, controller and PDF thread -----

    fn fixture(rel: &str) -> PathBuf {
        common::fixtures().join(rel).canonical().unwrap()
    }

    fn config() -> Config {
        let mut config = Config::default();
        config.build.on_save = false;
        config
    }

    fn window(dir: &Path) -> Rc<WindowState> {
        window_with(dir, config())
    }

    fn window_with(dir: &Path, config: Config) -> Rc<WindowState> {
        let workspace = Workspace::new(ProjectRoot::new(dir).unwrap());
        let state = WindowState::new(
            &common::application(),
            Rc::new(config),
            None,
            workspace,
            false,
        );
        state.window.present();
        common::pump_until(TIMEOUT, || state.window.is_mapped());
        state
    }

    fn view(state: &WindowState) -> PdfView {
        state.pdf.get().expect("a PDF controller").view().clone()
    }

    /// Waits until a PDF is shown and every visible page is drawn from a current bitmap.
    fn wait_for_pages(state: &WindowState) {
        let view = view(state);
        common::pump_until(TIMEOUT, || {
            let visible = view.visible_pages();
            view.page_count() > 0
                && view.render_scale_q() > 0
                && !visible.is_empty()
                && visible.clone().all(|p| view.is_page_rendered(p))
        });
    }

    /// C6: building another root document in the same window (paper.tex, then response.tex) shows
    /// its PDF at the previous document's page and manual zoom, as if it were a rebuild of the
    /// same PDF. A different PDF must start at the top, fitted to the width (`set_document` docs).
    fn other_pdf_keeps_the_previous_anchor() {
        let dir = common::temp_dir("regress-otherpdf");
        let state = window(&dir);
        let controller = state.pdf.get().unwrap();
        let view = view(&state);
        let first = fixture("pdf/stress.pdf");
        let second = fixture("proj/main.pdf");
        controller.open(&first);
        wait_for_pages(&state);
        view.set_zoom(1.3, None);
        view.goto_page(10);
        wait_for_pages(&state);

        controller.open(&second);
        common::pump_until(TIMEOUT, || {
            controller.pdf().as_deref() == Some(second.as_path())
        });
        common::pump_for(Duration::from_millis(100));
        let anchor = pdf_view::anchor_of(&view).unwrap();
        println!(
            "  {} after page 11 of {}: anchor {anchor:?}, scroll {:?}, zoom {:.2}, fit width {}",
            second.display(),
            first.display(),
            view.scroll_position(),
            view.zoom(),
            view.is_fit_width()
        );
        let at_top = anchor.page == 0 && view.scroll_position().1 <= 1.0;
        assert!(
            at_top && view.is_fit_width(),
            "another PDF opens at the top in fit-width mode"
        );
        state.window.destroy();
    }

    /// C7: a hidden PDF pane gives its textures back (ARCHITECTURE §7), but every rebuild while
    /// it is hidden renders the visible and prefetch pages again for nobody, refilling the cache.
    fn hidden_pane_renders_on_rebuild() {
        let dir = common::temp_dir("regress-hidden");
        let state = window(&dir);
        let controller = state.pdf.get().unwrap();
        let view = view(&state);
        let pdf = fixture("pdf/stress.pdf");
        controller.open(&pdf);
        wait_for_pages(&state);
        common::pump_until(TIMEOUT, || view.outstanding_requests() == 0);
        let shown = view.cache_used();

        state.pdf_pane.set_visible(false);
        let trimmed = view.cache_used();
        for _ in 0..2 {
            let before = controller.generation();
            controller.open(&pdf);
            common::pump_until(TIMEOUT, || controller.generation() > before);
            common::pump_for(Duration::from_millis(250));
        }
        println!(
            "  cache {:.2} MiB shown, {:.2} MiB after hiding, {:.2} MiB after two rebuilds while \
             hidden (mapped {})",
            shown as f64 / MIB,
            trimmed as f64 / MIB,
            view.cache_used() as f64 / MIB,
            view.is_mapped()
        );
        assert!(
            view.cache_used() <= trimmed,
            "pages were rendered for the hidden pane"
        );
        state.window.destroy();
    }

    /// C12: hiding the pane (F8) while pages are being rendered trims the cache, but the PDF
    /// thread keeps its queue and every bitmap that arrives afterwards is cached for the hidden
    /// pane.
    fn hiding_does_not_cancel_inflight_renders() {
        let dir = common::temp_dir("regress-inflight");
        let state = window(&dir);
        let controller = state.pdf.get().unwrap();
        let view = view(&state);
        controller.open(&fixture("pdf/stress.pdf"));
        wait_for_pages(&state);
        view.set_zoom(2.0 / view.device_scale(), None);
        let q = scale_q(view.zoom(), view.device_scale());
        common::pump_until(TIMEOUT, || view.render_scale_q() == q);
        wait_for_pages(&state);
        common::pump_until(TIMEOUT, || view.outstanding_requests() == 0);

        // Scroll to pages that are not cached and hide the pane while they render.
        let layout = view.layout().unwrap();
        let (_, y, _, _) = layout.page_rect(15, view.zoom(), f64::from(view.width()));
        view.set_scroll_position(0.0, y - 10.0);
        common::pump_until(TIMEOUT, || view.outstanding_requests() > 0);
        state.pdf_pane.set_visible(false);
        let trimmed = view.cache_used();
        common::pump_until(TIMEOUT, || view.outstanding_requests() == 0);
        common::pump_for(Duration::from_millis(250));
        let (w, h) = page_pixels(LETTER, q);
        let page_bytes = w as usize * h as usize * 4;
        println!(
            "  q {q}: cache {:.1} MiB right after hiding, {:.1} MiB 3 s later (one page is {:.1} MiB)",
            trimmed as f64 / MIB,
            view.cache_used() as f64 / MIB,
            page_bytes as f64 / MIB
        );
        // The page being rendered when the pane was hidden may still arrive.
        assert!(
            view.cache_used() <= trimmed + page_bytes,
            "bitmaps rendered after hiding were cached"
        );
        state.window.destroy();
    }

    /// C1/C10: with `pdf.cache_mib` below the size of one page bitmap (here 4 MiB, and a 5.1 MB
    /// page at scale 1.6), every bitmap is evicted as soon as it is inserted, so the page is never
    /// shown.
    fn cache_smaller_than_a_page_never_shows_it() {
        let dir = common::temp_dir("regress-smallcache");
        let mut config = config();
        config.pdf.cache_mib = 4;
        let state = window_with(&dir, config);
        let controller = state.pdf.get().unwrap();
        let view = view(&state);
        controller.open(&fixture("pdf/stress.pdf"));
        wait_for_pages(&state);
        view.set_zoom(1.6 / view.device_scale(), None);
        let q = scale_q(view.zoom(), view.device_scale());
        common::pump_until(TIMEOUT, || view.render_scale_q() == q);
        common::pump_until(TIMEOUT, || view.outstanding_requests() == 0);
        common::pump_for(Duration::from_millis(250));
        let rendered: Vec<(u32, bool)> = view
            .visible_pages()
            .map(|p| (p, view.is_page_rendered(p)))
            .collect();
        println!(
            "  q {q}, visible {:?} rendered {rendered:?}, outstanding {}, cache {:.1}/{:.1} MiB",
            view.visible_pages(),
            view.outstanding_requests(),
            view.cache_used() as f64 / MIB,
            view.cache_cap() as f64 / MIB
        );
        assert!(
            !rendered.is_empty() && rendered.iter().all(|&(_, done)| done),
            "a visible page is never shown: {rendered:?}"
        );
        state.window.destroy();
    }

    /// C13: a page with an absurd MediaBox (2e7 bp; poppler accepts such a PDF) is tiled into
    /// 4883 × 4883 tiles at the minimum zoom, and the view scans the whole grid on the main thread
    /// for every request computation, arriving bitmap and `is_page_rendered`. (Driven through a
    /// bare view: the scan is the view's, whatever page size the PDF thread reports.)
    fn huge_mediabox_blocks_the_main_thread() {
        let bench = Bench::new(48 << 20);
        let view = &bench.view;
        bench.open(1, vec![(2e7, 2e7)]);
        let started = Instant::now();
        let _ = view.is_page_rendered(0);
        let elapsed = started.elapsed();
        println!(
            "  zoom {:.2}, q {}: one is_page_rendered took {elapsed:?}",
            view.zoom(),
            view.render_scale_q()
        );
        assert!(
            elapsed < Duration::from_millis(250),
            "the main thread is blocked for {elapsed:?}"
        );
    }
}

mod pdf_m3 {
    //! WP3.4: PDF links (geometry, hover preview, jumps and Back, the cursor, web links behind a
    //! confirmation), search (counts against `pdftotext`, navigation, case and whole words,
    //! cancellation and latest wins, highlights, a rebuilt PDF that keeps the reading place), the
    //! strip (lazy thumbnails within their budget, bound rows that need more than it, dark
    //! thumbnails rendered dark, the current page, the bookmark tree, and a rebuild that moves its
    //! destinations in place), detaching the PDF into its own window and back (anchor, search,
    //! SyncTeX, dark pages, reloads), `--demo pdf-search`, and the view's keys on real key events.
    //!
    //! Run offscreen: `scripts/broadway.sh cargo test -p lemma-app --test gtk_pdf_m3`. The pdf50
    //! tests need `target/fixtures/pdf50.pdf` (`scripts/build-fixtures.sh`) and print `SKIP`
    //! without it. `LEMMA_TEST_SNAPSHOTS=dir` saves review snapshots there. The ignored
    //! `perf_bookmarks_after_rebuilds` times the main loop after rebuilds with 500 bookmarks
    //! (release: `cargo test --release -p lemma-app --test gtk_pdf_m3 -- --ignored perf`).

    use super::{broadway_input, common};

    use common::Canonical as _;

    use adw::prelude::*;
    use gtk::{gdk, graphene};
    use lemma_app::editor::goto;
    use lemma_app::pdf::pdf_view::{self, PdfView};
    use lemma_app::pdf::{detach, links, search, sidebar};
    use lemma_app::window::WindowState;
    use lemma_app::workspace::Workspace;
    use lemma_config::Config;
    use lemma_core::ProjectRoot;
    use lemma_pdf::{LinkDest, SearchOptions};
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::rc::Rc;
    use std::time::Duration;

    pub const REAL_CHILD: &str = "pdf_m3_real_keys_child";

    pub fn real_keys_child() {
        real_keys::child();
    }

    pub const TESTS: &[common::Test] = &[
        ("links_geometry_hover_preview_and_jump_back", links_and_back),
        ("web_links_ask_before_opening", web_links),
        ("search_counts_match_pdftotext_and_navigate", search_counts),
        (
            "search_goes_to_the_first_match_below_the_top_of_the_view",
            search_from_below_a_match,
        ),
        (
            "search_options_cancel_latest_wins_and_rebuild",
            search_behaviour,
        ),
        ("search_highlights_are_drawn", search_highlights),
        ("thumbnails_are_lazy_within_their_budget", thumbnails),
        (
            "thumbnails_settle_when_the_rows_need_more_than_the_budget",
            thumbnails_beyond_the_budget,
        ),
        ("dark_thumbnails_are_rendered_dark", dark_thumbnails),
        ("bookmark_tree_matches_the_golden_tree", bookmarks),
        (
            "bookmarks_follow_a_rebuild_in_place",
            bookmarks_follow_a_rebuild,
        ),
        ("detach_and_reattach_keep_the_anchor", detach_reattach),
        ("demo_pdf_search_snapshot", demo_pdf_search),
        ("pdf_keys_on_real_key_events", real_keys::parent),
    ];

    pub const IGNORED: &[common::Test] = &[
        (
            "perf_bookmarks_after_rebuilds",
            perf_bookmarks_after_rebuilds,
        ),
        (
            "perf_bookmark_followed_per_scroll_step",
            perf_bookmark_follow,
        ),
    ];

    const TIMEOUT: Duration = Duration::from_secs(20);
    const MIB: usize = 1 << 20;

    fn repo() -> PathBuf {
        common::manifest_dir().join("../..")
    }

    /// `target/fixtures/pdf50.pdf`, if `scripts/build-fixtures.sh` has run.
    fn pdf50() -> Option<PathBuf> {
        let pdf = repo().join("target/fixtures/pdf50.pdf");
        if pdf.is_file() {
            Some(pdf.canonical().expect("canonical fixture path"))
        } else {
            println!(
                "  SKIP: {} is missing; run scripts/build-fixtures.sh",
                pdf.display()
            );
            None
        }
    }

    /// A copy of `tests/fixtures/proj` with its built PDF and SyncTeX file.
    fn copy_proj(name: &str) -> PathBuf {
        let dir = common::temp_dir(name);
        let src = common::fixtures().join("proj");
        std::fs::create_dir_all(dir.join("chapters")).unwrap();
        for file in [
            "main.tex",
            "refs.bib",
            "chapters/yoneda.tex",
            "main.pdf",
            "main.synctex.gz",
        ] {
            std::fs::copy(src.join(file), dir.join(file)).unwrap();
        }
        dir.canonical().unwrap()
    }

    /// A window (not scripted: dialogs are shown) on `dir`.
    fn window_with(
        dir: &Path,
        scripted: bool,
        configure: impl FnOnce(&mut Config),
    ) -> Rc<WindowState> {
        if let Some(settings) = gtk::Settings::default() {
            settings.set_gtk_enable_animations(false);
            settings.set_gtk_cursor_blink(false);
        }
        let mut config = Config::default();
        config.build.on_save = false;
        config.spell.enabled = false;
        config.preview.delay_ms = 60;
        configure(&mut config);
        let workspace = Workspace::new(ProjectRoot::new(dir).unwrap());
        let state = WindowState::new(
            &common::application(),
            Rc::new(config),
            None,
            workspace,
            scripted,
        );
        state.window.set_default_size(1000, 760);
        state.window.present();
        common::pump_until(TIMEOUT, || state.window.is_mapped());
        state
    }

    fn window(dir: &Path) -> Rc<WindowState> {
        window_with(dir, false, |_| {})
    }

    fn view(state: &WindowState) -> PdfView {
        state.pdf.get().expect("a PDF controller").view().clone()
    }

    /// Opens `pdf` and waits until every visible page is drawn from a current bitmap.
    fn show_pdf(state: &WindowState, pdf: &Path) -> PdfView {
        state.pdf.get().unwrap().open(pdf);
        wait_for_pages(state);
        view(state)
    }

    fn wait_for_pages(state: &WindowState) {
        let view = view(state);
        common::pump_until(TIMEOUT, || {
            let visible = view.visible_pages();
            view.page_count() > 0
                && view.is_mapped()
                && view.render_scale_q() > 0
                && !visible.is_empty()
                && visible.clone().all(|p| view.is_page_rendered(p))
        });
    }

    fn activate(state: &WindowState, action: &str) {
        WidgetExt::activate_action(&state.window, action, None).expect("the action exists");
    }

    /// Draws a real frame and returns `widget`'s render node from it.
    fn next_frame_node(widget: &impl IsA<gtk::Widget>) -> gtk::gsk::RenderNode {
        let widget = widget.as_ref().clone();
        let clock = widget.frame_clock().expect("the widget is realized");
        let node = Rc::new(RefCell::new(None));
        let (target, slot) = (widget.clone(), node.clone());
        let handler = clock.connect_after_paint(move |_| {
            if slot.borrow().is_none() {
                let paintable = gtk::WidgetPaintable::new(Some(&target));
                let snapshot = gtk::Snapshot::new();
                let (w, h) = (f64::from(target.width()), f64::from(target.height()));
                paintable.snapshot(&snapshot, w, h);
                slot.replace(snapshot.to_node());
            }
        });
        widget.queue_draw();
        common::pump_until(TIMEOUT, || node.borrow().is_some());
        clock.disconnect(handler);
        node.take().expect("a render node")
    }

    /// Renders `widget`'s next frame with the cairo renderer; returns BGRA pixels.
    fn render(widget: &impl IsA<gtk::Widget>) -> (i32, i32, Vec<u8>) {
        let (width, height) = (widget.as_ref().width(), widget.as_ref().height());
        let node = next_frame_node(widget);
        let renderer = gtk::gsk::CairoRenderer::new();
        renderer.realize(None).expect("a cairo renderer");
        let viewport = graphene::Rect::new(0.0, 0.0, width as f32, height as f32);
        let texture = renderer.render_texture(&node, Some(&viewport));
        renderer.unrealize();
        let stride = width as usize * 4;
        let mut pixels = vec![0; stride * height as usize];
        texture.download(&mut pixels, stride);
        (width, height, pixels)
    }

    /// The BGRA pixel at `(x, y)`.
    fn pixel(pixels: &[u8], width: i32, x: i32, y: i32) -> [u8; 4] {
        let i = (y as usize * width as usize + x as usize) * 4;
        [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
    }

    /// With `LEMMA_TEST_SNAPSHOTS=dir`, saves `widget`'s next frame as `dir/name.png`.
    fn review_snapshot(widget: &impl IsA<gtk::Widget>, name: &str) {
        let Some(dir) = std::env::var_os("LEMMA_TEST_SNAPSHOTS") else {
            return;
        };
        let path = PathBuf::from(dir).join(format!("{name}.png"));
        let saved = glib::MainContext::default().block_on(async {
            lemma_app::testmode::wait_for_frames(widget, 2).await;
            lemma_app::testmode::snapshot_next_frame(widget, &path).await
        });
        match saved {
            Ok(_) => println!("  snapshot {}", path.display()),
            Err(e) => println!("  snapshot {name} failed: {e}"),
        }
    }

    /// True when the keyboard focus of `window` is `widget` or inside it.
    fn focus_within(window: &impl IsA<gtk::Window>, widget: &impl IsA<gtk::Widget>) -> bool {
        gtk::prelude::GtkWindowExt::focus(window.as_ref())
            .is_some_and(|f| &f == widget.as_ref() || f.is_ancestor(widget))
    }

    /// The centre of `rect` (bp) of `page`, in view coordinates.
    fn centre(view: &PdfView, page: u32, rect: (f64, f64, f64, f64)) -> (f64, f64) {
        pdf_view::view_point_of(view, page, rect.0 + rect.2 / 2.0, rect.1 + rect.3 / 2.0)
            .expect("a point of the document")
    }

    /// Waits for the links of `page` of the shown PDF.
    fn page_links(state: &WindowState, page: u32) -> Vec<lemma_pdf::Link> {
        common::pump_until(TIMEOUT, || links::page_links(state, page).is_some());
        links::page_links(state, page).unwrap()
    }

    /// Searches for `query` and waits until every page has been searched.
    fn search_all(state: &Rc<WindowState>, query: &str) -> search::Status {
        search::search_now(state, query);
        common::pump_until(TIMEOUT, || {
            search::status(state).is_some_and(|s| s.done && s.query.as_deref() == Some(query))
        });
        search::status(state).unwrap()
    }

    /// Acceptance: the hyperref links of `proj` (geometry and destinations); hovering one shows the
    /// destination in a popover and a hand pointer; clicking jumps there; Alt+Left (with the PDF
    /// focused) comes back; the editor's jump list is not touched.
    fn links_and_back() {
        let dir = copy_proj("links");
        let state = window(&dir);
        let view = show_pdf(&state, &dir.join("main.pdf"));
        view.goto_page(0);
        wait_for_pages(&state);
        let links = page_links(&state, 0);
        let internal: Vec<_> = links
            .iter()
            .filter(|l| matches!(l.dest, LinkDest::Page { .. }))
            .collect();
        println!(
            "  page 1: {} links, {} internal",
            links.len(),
            internal.len()
        );
        assert!(internal.len() >= 4, "{links:#?}");

        // Geometry: the link of the citation [The26] covers its text.
        let status = search_all(&state, "The26");
        assert!(status.total >= 1);
        let hit = view.search_matches(0)[0][0];
        search::close(&state);
        let (cx, cy) = (hit.0 + hit.2 / 2.0, hit.1 + hit.3 / 2.0);
        let cite = links
            .iter()
            .find(|l| {
                let (x, y, w, h) = l.area;
                cx >= x && cx <= x + w && cy >= y && cy <= y + h
            })
            .expect("a link over [The26]");
        println!("  [The26] at {hit:?}; link {cite:?}");
        let LinkDest::Page {
            page: bib_page,
            y_bp,
        } = cite.dest.clone()
        else {
            panic!("the citation links into the document: {cite:?}");
        };
        assert_eq!(bib_page, 4, "the bibliography is on page 5");
        let bib_y = y_bp.expect("a destination with a position");
        assert!(
            cite.area.2 > hit.2 - 1.0 && cite.area.2 < hit.2 + 30.0,
            "{cite:?}"
        );

        // The pointer: a hand over the link, the preview after the delay.
        let (x, y) = centre(&view, 0, cite.area);
        links::pointer_moved(&state, x, y);
        assert_eq!(
            view.cursor().and_then(|c| c.name()).as_deref(),
            Some("pointer")
        );
        common::pump_until(TIMEOUT, || links::preview(&state).is_some());
        let (popover, picture, page, _) = links::preview(&state).unwrap();
        assert_eq!(page, 0, "the preview belongs to the link on page 1");
        assert!(popover.is_visible());
        assert_eq!(
            picture.page_size(),
            view.layout().unwrap().page_size(4).unwrap()
        );
        // The destination page is rendered for it (or borrowed from the view).
        common::pump_until(TIMEOUT, || picture.texture().is_some());
        assert!(!picture.can_focus() || !popover.can_focus());
        review_snapshot(&state.window, "m3-pdf-link-preview");
        // Off the link: the cursor is back and the preview goes after the grace period.
        let (x0, y0) = pdf_view::view_point_of(&view, 0, 300.0, 40.0).unwrap();
        links::pointer_moved(&state, x0, y0);
        assert_eq!(view.cursor(), None);
        common::pump_until(TIMEOUT, || links::preview(&state).is_none());
        assert!(!popover.is_visible());

        // A click jumps there, and Back (Alt+Left with the PDF focused) returns.
        let before = view.anchor().unwrap();
        assert!(view.grab_focus());
        common::pump_until(TIMEOUT, || links::pdf_has_focus(&state));
        assert!(links::click(&state, x, y));
        let after = view.anchor().unwrap();
        let (_, dest_y) = pdf_view::view_point_of(&view, 4, 0.0, bib_y).unwrap();
        println!("  jumped from {before:?} to {after:?}; destination at y {dest_y:.1}");
        // The destination is near the top of the view, unless the view is scrolled to the end.
        let height = f64::from(view.height());
        let content = view.layout().unwrap().content_size(view.zoom()).1;
        let at_end = view.scroll_position().1 >= content - height - 1.0;
        assert!(dest_y >= 0.0 && dest_y < height, "{dest_y}");
        assert!(
            (dest_y - links::JUMP_MARGIN).abs() <= 1.0 || at_end,
            "{dest_y} (at the end: {at_end})"
        );
        assert_eq!(links::history_len(&state), 1);
        assert!(goto::back(&state), "Alt+Left goes back");
        let back = view.anchor().unwrap();
        assert_eq!(back.page, before.page);
        assert!(
            (back.frac - before.frac).abs() < 1e-6,
            "{back:?} vs {before:?}"
        );
        assert_eq!(links::history_len(&state), 0);
        // With nothing left, Back is the editor's (here: nowhere to go).
        assert!(!links::back(&state));

        // The history is the PDF's: a rebuild keeps it, another PDF (the root document of another
        // tab) starts a new one, so Back never goes to a page of the old one's numbering.
        assert!(links::click(&state, x, y));
        assert_eq!(links::history_len(&state), 1);
        let controller = state.pdf.get().unwrap();
        let pdf = dir.join("main.pdf");
        let generation = controller.generation().unwrap();
        std::fs::write(&pdf, std::fs::read(&pdf).unwrap()).unwrap();
        controller.open(&pdf);
        common::pump_until(TIMEOUT, || controller.generation() > Some(generation));
        assert_eq!(links::history_len(&state), 1, "rebuilt");
        let other = dir.join("other.pdf");
        std::fs::copy(&pdf, &other).unwrap();
        controller.open(&other);
        common::pump_until(TIMEOUT, || controller.pdf() == Some(other.clone()));
        assert_eq!(links::history_len(&state), 0, "another PDF");
        assert!(!links::back(&state));
        controller.open(&pdf);
        common::pump_until(TIMEOUT, || controller.pdf() == Some(pdf.clone()));
        wait_for_pages(&state);
        let (x, y) = centre(&view, 0, cite.area);

        // The cursor is plain over a page without links under the pointer, and leaving resets it.
        links::pointer_moved(&state, x, y);
        links::pointer_left(&state);
        assert_eq!(view.cursor(), None);
        state.window.destroy();
    }

    /// Acceptance: a web link asks before it opens, and opens only on "Open"; runs that quit by
    /// themselves never open one.
    fn web_links() {
        let dir = copy_proj("uri");
        let state = window(&dir);
        let view = show_pdf(&state, &dir.join("main.pdf"));
        let opened = Rc::new(RefCell::new(Vec::<String>::new()));
        let seen = opened.clone();
        links::set_uri_hook(
            &state,
            Some(Box::new(move |uri| {
                seen.borrow_mut().push(uri.to_string());
                true
            })),
        );
        // The bibliography is on the last page.
        let page = view.page_count() - 1;
        view.goto_page(page);
        wait_for_pages(&state);
        let link = page_links(&state, page)
            .into_iter()
            .find(|l| matches!(l.dest, LinkDest::Uri(_)))
            .expect("the Stacks project's URL");
        let LinkDest::Uri(uri) = link.dest.clone() else {
            unreachable!()
        };
        assert_eq!(uri, "https://stacks.math.columbia.edu");
        view.goto_page(page);
        wait_for_pages(&state);
        let (x, y) = centre(&view, page, link.area);
        links::pointer_moved(&state, x, y);
        assert_eq!(
            view.cursor().and_then(|c| c.name()).as_deref(),
            Some("pointer")
        );

        assert!(links::click(&state, x, y));
        let dialog = links::uri_dialog(&state).expect("the confirmation");
        assert_eq!(dialog.body(), uri);
        assert!(
            opened.borrow().is_empty(),
            "nothing opens before the answer"
        );
        review_snapshot(&state.window, "m3-pdf-open-link");
        assert!(links::answer_uri_dialog(&state, "cancel"));
        common::pump_for(Duration::from_millis(50));
        assert!(opened.borrow().is_empty(), "Cancel opens nothing");
        assert!(links::uri_dialog(&state).is_none());

        assert!(links::click(&state, x, y));
        assert!(links::answer_uri_dialog(&state, "open"));
        common::pump_for(Duration::from_millis(50));
        assert_eq!(*opened.borrow(), std::slice::from_ref(&uri));
        state.window.destroy();

        // A scripted run refuses without asking.
        let dir = copy_proj("uri-scripted");
        let state = window_with(&dir, true, |_| {});
        let view = show_pdf(&state, &dir.join("main.pdf"));
        view.goto_page(page);
        wait_for_pages(&state);
        let _ = page_links(&state, page);
        let (x, y) = centre(&view, page, link.area);
        assert!(links::click(&state, x, y));
        assert!(links::uri_dialog(&state).is_none());
        state.window.destroy();
    }

    /// The text of every page of `pdf` as `pdftotext` extracts it, line breaks read as a search
    /// across lines reads them (see `lemma-pdf/tests/m3.rs`).
    fn pdftotext_pages(pdf: &Path) -> Option<Vec<String>> {
        let output = Command::new("pdftotext").arg(pdf).arg("-").output().ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        let mut pages: Vec<String> = text
            .split('\u{c}')
            .map(|page| page.replace("-\n", "").replace('\n', " "))
            .collect();
        if pages.last().is_some_and(|p| p.trim().is_empty()) {
            pages.pop();
        }
        Some(pages)
    }

    fn count_ci(hay: &str, needle: &str) -> usize {
        hay.to_lowercase().matches(&needle.to_lowercase()).count()
    }

    /// Acceptance: the match count equals `pdftotext`'s on pdf50; Enter and Shift+Enter walk the
    /// matches in order and wrap around; the current match is scrolled into view.
    fn search_counts() {
        let Some(pdf) = pdf50() else {
            return;
        };
        let dir = common::temp_dir("search");
        let state = window(&dir);
        let view = show_pdf(&state, &pdf);
        // Ctrl+F (win.pdf-search) with the PDF focused opens the bar with the focus in the entry.
        assert!(view.grab_focus());
        common::pump_for(Duration::from_millis(30));
        activate(&state, "win.pdf-search");
        let entry = search::entry(&state).unwrap();
        common::pump_until(TIMEOUT, || focus_within(&state.window, &entry));
        assert!(search::status(&state).unwrap().open);
        assert!(state.pdf.get().unwrap().search_button().is_active());

        let expected = pdftotext_pages(&pdf)
            .map(|pages| pages.iter().map(|p| count_ci(p, "nulla")).sum::<usize>());
        let status = search_all(&state, "nulla");
        println!("  \"nulla\": {status:?}, pdftotext {expected:?}");
        if let Some(expected) = expected {
            assert_eq!(status.total, expected);
        }
        assert_eq!(status.current, Some(1), "the first match on the first page");
        assert_eq!(status.label, format!("1 of {}", status.total));
        let first_page = view.current_match().unwrap().0;
        assert_eq!(first_page, 0);

        // Next and previous, in document order, wrapping.
        let pages = view.pages_with_matches();
        let per_page: Vec<usize> = pages
            .iter()
            .map(|p| view.search_matches(*p).len())
            .collect();
        assert_eq!(per_page.iter().sum::<usize>(), status.total);
        for i in 2..=per_page[0] + 1 {
            assert!(search::step(&state, true));
            assert_eq!(search::status(&state).unwrap().current, Some(i));
        }
        // The first match of the second page with matches, which is scrolled into view.
        assert_eq!(view.current_match(), Some((pages[1], 0)));
        let visible = view.visible_pages();
        assert!(
            visible.contains(&pages[1]),
            "{visible:?} shows page {}",
            pages[1]
        );
        // Back to the first, then before it: the last match.
        for _ in 0..per_page[0] {
            assert!(search::step(&state, false));
        }
        assert_eq!(search::status(&state).unwrap().current, Some(1));
        assert!(search::step(&state, false));
        let last = *pages.last().unwrap();
        assert_eq!(
            view.current_match(),
            Some((last, view.search_matches(last).len() - 1))
        );
        assert_eq!(search::status(&state).unwrap().current, Some(status.total));
        assert!(view.visible_pages().contains(&last));
        assert!(search::step(&state, true));
        assert_eq!(search::status(&state).unwrap().current, Some(1));

        // A search started further down begins there.
        search::close(&state);
        view.goto_page(20);
        wait_for_pages(&state);
        let status = search_all(&state, "nulla");
        let (page, _) = view.current_match().unwrap();
        assert!(
            page >= 20,
            "the first match at or after page 21, got {}",
            page + 1
        );
        assert!(status.current.unwrap() > 1);
        state.window.destroy();
    }

    /// A search goes to the first match at or below the top of the view: when the page shown has
    /// its only match above the top of the view, that is the next page's, and the view does not go
    /// back up.
    fn search_from_below_a_match() {
        let Some(pdf50) = pdf50() else {
            return;
        };
        let dir = common::temp_dir("search-below");
        let pdf = dir.join("pdf50.pdf");
        std::fs::copy(&pdf50, &pdf).unwrap();
        let state = window(&dir);
        let view = show_pdf(&state, &pdf);
        // "Compare" is on every page once, about halfway down.
        assert_eq!(search_all(&state, "Compare").total, 50);
        let (_, y, _, h) = view.search_matches(20)[0][0];
        search::close(&state);
        // Page 21 taller than the view, the top of the view a little below its match.
        view.set_zoom(3.0, None);
        let page_height = view.page_size(20).unwrap().1;
        view.set_anchor(lemma_pdf::Anchor {
            page: 20,
            frac: (y + h + 10.0) / page_height,
            x: 0.0,
        });
        wait_for_pages(&state);
        assert_eq!(view.current_page(), 20, "the toolbar shows page 21");
        let before = view.scroll_position().1;
        let status = search_all(&state, "Compare");
        assert_eq!(view.current_match(), Some((21, 0)), "{status:?}");
        assert_eq!(status.current, Some(22));
        assert!(view.scroll_position().1 >= before, "the view went back up");
        state.window.destroy();
    }

    /// Match Case and Whole Words; a new query replaces the search in progress; closing cancels it
    /// and removes the highlights; a rebuilt PDF is searched again, keeping the current match and
    /// the scroll position.
    fn search_behaviour() {
        let Some(pdf50) = pdf50() else {
            return;
        };
        let dir = common::temp_dir("search-options");
        // One path rebuilt in place.
        let pdf = dir.join("preview.pdf");
        std::fs::copy(&pdf50, &pdf).unwrap();
        let state = window(&dir);
        let view = show_pdf(&state, &pdf);

        let any = search_all(&state, "NULLA").total;
        assert!(any > 0);
        search::set_options(
            &state,
            SearchOptions {
                case_sensitive: true,
                whole_words: false,
            },
        );
        common::pump_until(TIMEOUT, || search::status(&state).is_some_and(|s| s.done));
        let exact = search::status(&state).unwrap();
        assert_eq!(exact.total, 0);
        assert_eq!(exact.label, "No matches");
        assert!(search::entry(&state).unwrap().has_css_class("error"));
        let capital = search_all(&state, "Nulla").total;
        assert!(capital > 0 && capital < any, "{capital} of {any}");
        search::set_options(&state, SearchOptions::default());

        // Whole words: "ut" alone, not inside "vulputate".
        let inside = search_all(&state, "ut").total;
        search::set_options(
            &state,
            SearchOptions {
                case_sensitive: false,
                whole_words: true,
            },
        );
        common::pump_until(TIMEOUT, || search::status(&state).is_some_and(|s| s.done));
        let whole = search::status(&state).unwrap().total;
        println!("  \"ut\": {inside} anywhere, {whole} as a word");
        assert!(whole > 0 && whole < inside);
        search::set_options(&state, SearchOptions::default());

        // Latest wins: only the last query's matches are shown.
        search::search_now(&state, "lorem");
        search::search_now(&state, "dolor");
        common::pump_until(TIMEOUT, || search::status(&state).is_some_and(|s| s.done));
        let dolor = search::status(&state).unwrap();
        assert_eq!(dolor.query.as_deref(), Some("dolor"));
        let shown: usize = view
            .pages_with_matches()
            .iter()
            .map(|p| view.search_matches(*p).len())
            .sum();
        assert_eq!(shown, dolor.total);
        let again = search_all(&state, "lorem").total;
        let dolor_alone = search_all(&state, "dolor").total;
        assert_eq!(dolor.total, dolor_alone);
        assert!(again > 0);

        // Closing cancels the search and removes the highlights.
        search::search_now(&state, "e");
        search::close(&state);
        common::pump_for(Duration::from_millis(300));
        let closed = search::status(&state).unwrap();
        assert!(!closed.open && closed.query.is_none() && closed.total == 0);
        assert!(view.pages_with_matches().is_empty());
        assert_eq!(view.current_match(), None);

        // A rebuilt PDF is searched again.
        let before = search_all(&state, "dolor").total;
        let controller = state.pdf.get().unwrap();
        let generation = controller.generation();
        controller.open(&pdf);
        common::pump_until(TIMEOUT, || controller.generation() > generation);
        common::pump_until(TIMEOUT, || {
            search::status(&state).is_some_and(|s| s.done && s.total == before)
        });
        assert!(view.current_match().is_some());

        // The search a rebuild runs again keeps the reading place. A word on a few pages only: the
        // user goes to the match on the second of them, then reads on a page without one.
        search_all(&state, "potenti");
        let pages = view.pages_with_matches();
        assert!(pages.len() >= 3, "{pages:?}");
        while view.current_match().map(|(p, _)| p) != Some(pages[1]) {
            assert!(search::step(&state, true));
        }
        let kept = view.current_match();
        let reading = (pages[1] + 1..pages[2])
            .next()
            .expect("a page without a match between");
        view.goto_page(reading);
        wait_for_pages(&state);
        let place = view.scroll_position();
        let rebuild = || {
            let generation = controller.generation();
            controller.open(&pdf);
            common::pump_until(TIMEOUT, || controller.generation() > generation);
            common::pump_until(TIMEOUT, || search::status(&state).is_some_and(|s| s.done));
            common::pump_for(Duration::from_millis(100));
            let moved = (view.scroll_position().1 - place.1).abs();
            assert!(moved <= 1.0, "{place:?} -> {:?}", view.scroll_position());
        };
        rebuild();
        assert_eq!(
            view.current_match(),
            kept,
            "the current match stays current"
        );
        assert_eq!(view.pages_with_matches(), pages);
        // Without a current match, the first one after the view becomes current, in place.
        view.set_current_match(None);
        rebuild();
        assert_eq!(view.current_match(), Some((pages[2], 0)));
        let before_it: usize = pages[..2]
            .iter()
            .map(|p| view.search_matches(*p).len())
            .sum();
        assert_eq!(search::status(&state).unwrap().current, Some(before_it + 1));
        // A search the user starts still goes to its match.
        search::close(&state);
        search_all(&state, "potenti");
        assert_eq!(view.current_match(), Some((pages[2], 0)));
        assert!(view.visible_pages().contains(&pages[2]));
        // So does one the PDF is rebuilt under before it found its match.
        search::close(&state);
        view.goto_page(reading);
        wait_for_pages(&state);
        search::search_now(&state, "potenti");
        let generation = controller.generation();
        controller.open(&pdf);
        common::pump_until(TIMEOUT, || controller.generation() > generation);
        common::pump_until(TIMEOUT, || search::status(&state).is_some_and(|s| s.done));
        assert_eq!(view.current_match(), Some((pages[2], 0)));
        assert!(view.visible_pages().contains(&pages[2]));
        state.window.destroy();
    }

    /// The matches on screen are drawn over the page, the current one in another colour; dark
    /// pages keep the highlight colours.
    fn search_highlights() {
        let dir = copy_proj("highlights");
        let state = window(&dir);
        let view = show_pdf(&state, &dir.join("main.pdf"));
        view.goto_page(0);
        wait_for_pages(&state);
        // Light pages first, whatever the style.
        if view.is_dark() {
            activate(&state, "win.pdf-invert");
        }
        let status = search_all(&state, "Yoneda");
        assert!(status.total >= 2, "{status:?}");
        wait_for_pages(&state);
        let (page, index) = view.current_match().unwrap();
        let matches = view.search_matches(page);
        let current = matches[index][0];
        // Another match, not on a link (hyperref draws link borders, which tint differently).
        let links = page_links(&state, page);
        let on_link = |r: (f64, f64, f64, f64)| {
            links.iter().any(|l| {
                let (x, y, w, h) = l.area;
                r.0 < x + w && x < r.0 + r.2 && r.1 < y + h && y < r.1 + r.3
            })
        };
        let other = matches
            .iter()
            .enumerate()
            .find(|(i, m)| *i != index && !on_link(m[0]))
            .map(|(_, m)| m[0]);
        // The mean colour change over each match's box: with the highlights minus without.
        let with = render(&view);
        view.clear_search_matches();
        let without = render(&view);
        let status = search_all(&state, "Yoneda");
        assert!(status.total >= 2);
        view.set_current_match(Some((page, index)));
        // Blending a colour c with alpha a over grey paper or ink changes red minus green by
        // a × (c.red − c.green) and green minus blue by a × (c.green − c.blue), whatever the grey:
        // orange (255, 120, 0) at 0.42 gives about +57 and +50, yellow (246, 211, 45) at 0.40 about
        // +14 and +66. Averaged over each match's box: (red − green, green − blue).
        let delta = |r: (f64, f64, f64, f64)| {
            let (x0, y0) = pdf_view::view_point_of(&view, page, r.0, r.1).unwrap();
            let (x1, y1) = pdf_view::view_point_of(&view, page, r.0 + r.2, r.1 + r.3).unwrap();
            let mut sum = (0.0f64, 0.0f64);
            let mut n = 0.0;
            for y in y0.ceil() as i32..y1.floor() as i32 {
                for x in x0.ceil() as i32..x1.floor() as i32 {
                    let (a, b) = (
                        pixel(&without.2, without.0, x, y),
                        pixel(&with.2, with.0, x, y),
                    );
                    // BGRA.
                    let rg = |p: [u8; 4]| f64::from(p[2]) - f64::from(p[1]);
                    let gb = |p: [u8; 4]| f64::from(p[1]) - f64::from(p[0]);
                    sum.0 += rg(b) - rg(a);
                    sum.1 += gb(b) - gb(a);
                    n += 1.0;
                }
            }
            assert!(n > 0.0);
            (sum.0 / n, sum.1 / n)
        };
        let d = delta(current);
        println!(
            "  current match: red−green +{:.1}, green−blue +{:.1}",
            d.0, d.1
        );
        assert!(
            d.0 > 45.0 && d.0 < 70.0 && d.1 > 38.0 && d.1 < 62.0,
            "orange: {d:?}"
        );
        if let Some(other) = other
            && view.visible_pages().contains(&page)
        {
            let d = delta(other);
            println!(
                "  other match: red−green +{:.1}, green−blue +{:.1}",
                d.0, d.1
            );
            assert!(
                d.0 > 4.0 && d.0 < 25.0 && d.1 > 54.0 && d.1 < 80.0,
                "yellow: {d:?}"
            );
        }
        review_snapshot(&state.window, "m3-pdf-search-light");
        activate(&state, "win.pdf-invert");
        assert!(view.is_dark());
        let (width, _, pixels) = render(&view);
        let (x, y) =
            pdf_view::view_point_of(&view, page, current.0, current.1 + current.3 / 2.0).unwrap();
        let px = pixel(&pixels, width, (x - 0.5).floor() as i32, y as i32);
        println!("  current match margin on a dark page {px:?}");
        // Orange over the dark paper: red well above blue.
        assert!(
            f64::from(px[2]) > f64::from(px[0]) + 40.0,
            "still orange: {px:?}"
        );
        review_snapshot(&state.window, "m3-pdf-search-dark");
        state.window.destroy();
    }

    /// Acceptance: thumbnails are rendered only for the rows on screen, at their width, within
    /// their budget inside the shared cache; the current page is selected; a click goes to its
    /// page; hiding the strip gives everything back.
    fn thumbnails() {
        let Some(pdf) = pdf50() else {
            return;
        };
        let dir = common::temp_dir("thumbs");
        let state = window(&dir);
        let view = show_pdf(&state, &pdf);
        let total = view.cache_cap();
        assert_eq!(total, 48 * MIB);
        assert_eq!(sidebar::thumbnail_bytes(&state), Some((0, 6 * MIB)));
        // Hidden strip: nothing rendered.
        assert!(
            sidebar::thumbnail_rows(&state)
                .iter()
                .all(|(_, ready)| !ready)
        );

        activate(&state, "win.toggle-pdf-sidebar");
        assert!(state.pdf_sidebar.split.shows_sidebar());
        assert_eq!(
            sidebar::visible_page(&state),
            Some(sidebar::Page::Thumbnails)
        );
        common::pump_until(TIMEOUT, || sidebar::is_ready(&state));
        assert_eq!(view.cache_cap(), total - sidebar::thumbnail_budget(total));
        let rows = sidebar::thumbnail_rows(&state);
        println!("  {} rows bound: {rows:?}", rows.len());
        assert!(rows.len() < 20, "lazy: only the rows on screen");
        assert_eq!(rows.first().map(|r| r.0), Some(0));
        let (used, budget) = sidebar::thumbnail_bytes(&state).unwrap();
        assert!(used > 0 && used <= budget);
        assert_eq!(sidebar::thumbnail_labels(&state).len(), 50);
        assert_eq!(sidebar::thumbnail_labels(&state)[9], "10");
        review_snapshot(&state.window, "m3-pdf-thumbnails");

        // The current page is selected and kept in view.
        let (list, selection) = sidebar::thumbnail_list(&state).unwrap();
        view.goto_page(30);
        wait_for_pages(&state);
        common::pump_until(TIMEOUT, || selection.selected() == view.current_page());
        common::pump_until(TIMEOUT, || {
            let rows = sidebar::thumbnail_rows(&state);
            rows.iter().any(|(p, _)| *p == view.current_page()) && sidebar::is_ready(&state)
        });
        // Scrolling the whole list stays within the budget.
        let mut peak = 0;
        for page in (0..50).step_by(4).chain(std::iter::once(49)) {
            list.scroll_to(page, gtk::ListScrollFlags::NONE, None);
            common::pump_until(TIMEOUT, || {
                sidebar::thumbnail_rows(&state)
                    .iter()
                    .any(|(p, _)| *p == page)
                    && sidebar::is_ready(&state)
            });
            let (used, budget) = sidebar::thumbnail_bytes(&state).unwrap();
            assert!(used <= budget, "{used} > {budget}");
            assert!(view.cache_used() <= view.cache_cap() || view.cache_used() < 12 * MIB);
            peak = peak.max(used);
        }
        println!(
            "  thumbnail cache peak {:.2} MiB of {} MiB",
            peak as f64 / MIB as f64,
            budget / MIB
        );

        // Selecting a thumbnail goes to its page.
        selection.select_item(42, true);
        common::pump_until(TIMEOUT, || view.anchor().is_some_and(|a| a.page == 42));
        // It stays selected (the page the toolbar reports near the end may be the next one).
        common::pump_for(Duration::from_millis(100));
        assert_eq!(selection.selected(), 42);
        // A rebuild keeps the thumbnails until the new ones come.
        let controller = state.pdf.get().unwrap();
        let generation = controller.generation();
        controller.open(&pdf);
        common::pump_until(TIMEOUT, || controller.generation() > generation);
        assert!(
            sidebar::thumbnail_rows(&state).iter().all(|(p, _)| *p < 50),
            "rows stay"
        );
        common::pump_until(TIMEOUT, || sidebar::is_ready(&state));

        // Hiding the strip drops the thumbnails and gives the view its whole cache back.
        activate(&state, "win.toggle-pdf-sidebar");
        assert_eq!(view.cache_cap(), total);
        assert_eq!(sidebar::thumbnail_bytes(&state).unwrap().0, 0);
        common::pump_for(Duration::from_millis(100));
        assert!(
            sidebar::thumbnail_rows(&state)
                .iter()
                .all(|(_, ready)| !ready)
        );
        state.window.destroy();
    }

    /// The bound thumbnail rows need more than the thumbnails' budget (`pdf.cache_mib = 1`: 128
    /// KiB, two thumbnails at this width; a HiDPI screen with the default budget is the same): the
    /// rows keep their thumbnails, the strip settles and nothing more is rendered, and scrolling it
    /// gives back the thumbnails of the rows that left.
    fn thumbnails_beyond_the_budget() {
        let Some(pdf) = pdf50() else {
            return;
        };
        let dir = common::temp_dir("thumbs-budget");
        let state = window_with(&dir, false, |config| config.pdf.cache_mib = 1);
        show_pdf(&state, &pdf);
        activate(&state, "win.toggle-pdf-sidebar");
        common::pump_until(TIMEOUT, || sidebar::is_ready(&state));
        let rows = sidebar::thumbnail_rows(&state);
        let (used, budget) = sidebar::thumbnail_bytes(&state).unwrap();
        println!(
            "  {} rows bound: {used} bytes of thumbnails, budget {budget}",
            rows.len()
        );
        assert_eq!(budget, 128 << 10);
        assert!(used > budget, "the bound rows need more than the budget");
        let arrived = sidebar::thumbnails_arrived(&state);
        common::pump_for(Duration::from_millis(250));
        assert_eq!(
            sidebar::thumbnails_arrived(&state),
            arrived,
            "a settled strip renders nothing"
        );
        assert!(sidebar::is_ready(&state));

        // The rows bound at the end settle too; the thumbnails of the rows that left are evicted.
        let (list, _) = sidebar::thumbnail_list(&state).unwrap();
        list.scroll_to(49, gtk::ListScrollFlags::NONE, None);
        common::pump_until(TIMEOUT, || {
            sidebar::thumbnail_rows(&state)
                .iter()
                .any(|(p, _)| *p == 49)
                && sidebar::is_ready(&state)
        });
        let rows_end = sidebar::thumbnail_rows(&state);
        let (used_end, _) = sidebar::thumbnail_bytes(&state).unwrap();
        println!(
            "  {} rows bound at the end: {used_end} bytes",
            rows_end.len()
        );
        let each = used / rows.len();
        assert!(
            used_end <= (rows_end.len() + 2) * each,
            "{used_end} bytes for {} rows",
            rows_end.len()
        );
        let arrived = sidebar::thumbnails_arrived(&state);
        common::pump_for(Duration::from_millis(200));
        assert_eq!(sidebar::thumbnails_arrived(&state), arrived);
        state.window.destroy();
    }

    /// True when `node` or a node under it is a colour matrix.
    fn has_color_matrix(node: &gtk::gsk::RenderNode) -> bool {
        use gtk::gsk::*;
        if node.downcast_ref::<ColorMatrixNode>().is_some() {
            return true;
        }
        let children: Vec<RenderNode> = if let Some(n) = node.downcast_ref::<ContainerNode>() {
            (0..n.n_children()).map(|i| n.child(i)).collect()
        } else if let Some(n) = node.downcast_ref::<TransformNode>() {
            vec![n.child()]
        } else if let Some(n) = node.downcast_ref::<ClipNode>() {
            vec![n.child()]
        } else if let Some(n) = node.downcast_ref::<RoundedClipNode>() {
            vec![n.child()]
        } else if let Some(n) = node.downcast_ref::<OpacityNode>() {
            vec![n.child()]
        } else if let Some(n) = node.downcast_ref::<ShadowNode>() {
            vec![n.child()]
        } else if let Some(n) = node.downcast_ref::<DebugNode>() {
            vec![n.child()]
        } else {
            Vec::new()
        };
        children.iter().any(has_color_matrix)
    }

    /// The first thumbnail picture inside `widget`.
    fn first_picture(widget: &gtk::Widget) -> Option<lemma_app::pdf::page_picture::PagePicture> {
        if let Some(picture) = widget.downcast_ref::<lemma_app::pdf::page_picture::PagePicture>() {
            return Some(picture.clone());
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            if let Some(picture) = first_picture(&c) {
                return Some(picture);
            }
            child = c.next_sibling();
        }
        None
    }

    /// In dark mode the PDF thread renders the strip's thumbnails dark, so the strip draws them as
    /// they are: no colour matrix, which GTK's cairo renderer runs per pixel on every frame the strip
    /// scrolls. Right after a toggle the other mode's thumbnails stand in until the new ones come.
    fn dark_thumbnails() {
        let dir = copy_proj("dark-thumbs");
        let state = window(&dir);
        let view = show_pdf(&state, &dir.join("main.pdf"));
        activate(&state, "win.toggle-pdf-sidebar");
        common::pump_until(TIMEOUT, || sidebar::is_ready(&state));
        let (list, _) = sidebar::thumbnail_list(&state).unwrap();
        let initial = view.is_dark();
        for dark in [!initial, initial] {
            let arrived = sidebar::thumbnails_arrived(&state);
            activate(&state, "win.pdf-invert");
            assert_eq!(view.is_dark(), dark);
            assert!(
                !sidebar::is_ready(&state),
                "the other mode's thumbnails stand in"
            );
            common::pump_until(TIMEOUT, || sidebar::is_ready(&state));
            let rows = sidebar::thumbnail_rows(&state).len();
            assert!(sidebar::thumbnails_arrived(&state) >= arrived + rows);
            assert!(
                !has_color_matrix(&next_frame_node(&list)),
                "dark {dark}: the thumbnails are drawn as they are"
            );
            // The top margin of the first page: dark paper, or white.
            let picture = first_picture(list.upcast_ref()).expect("a thumbnail");
            let at = picture
                .compute_point(&list, &graphene::Point::new(6.0, 4.0))
                .unwrap();
            let (width, _, pixels) = render(&list);
            let [b, g, r, _] = pixel(&pixels, width, at.x() as i32, at.y() as i32);
            let lightness = (f64::from(b) + f64::from(g) + f64::from(r)) / 3.0;
            println!("  dark {dark}: {rows} thumbnails rendered again, paper {lightness:.0}");
            assert!(
                if dark {
                    lightness < 60.0
                } else {
                    lightness > 240.0
                },
                "{lightness}"
            );
        }
        state.window.destroy();
    }

    /// The bookmark tree of `proj` as `depth title page` lines (1-based pages).
    fn bookmark_text(rows: &[(u32, String, Option<u32>)]) -> String {
        rows.iter()
            .map(|(depth, title, page)| {
                format!(
                    "{}{title} → {}\n",
                    "  ".repeat(*depth as usize),
                    page.map_or("-".into(), |p| (p + 1).to_string())
                )
            })
            .collect()
    }

    /// Acceptance: the bookmark tree of `proj` matches the golden tree, expands, goes to its
    /// entries (recorded for Back), follows the view, and keeps its expansion across a rebuild.
    fn bookmarks() {
        let dir = copy_proj("bookmarks");
        let pdf = dir.join("main.pdf");
        let state = window(&dir);
        let view = show_pdf(&state, &pdf);
        state.pdf_sidebar.split.set_show_sidebar(true);
        sidebar::show_page(&state, sidebar::Page::Bookmarks);
        common::pump_until(TIMEOUT, || sidebar::bookmarks_loaded(&state));
        let (rows, _) = sidebar::bookmark_rows(&state);
        let collapsed = bookmark_text(&rows);
        print!("{collapsed}");
        assert_eq!(
            collapsed,
            "1. Introduction → 1\n2. The Yoneda lemma → 1\n3. Descent → 2\n\
             4. Sheaves on sites → 2\nReferences → 5\n"
        );
        let sites = rows
            .iter()
            .position(|r| r.1 == "4. Sheaves on sites")
            .unwrap() as u32;
        sidebar::set_bookmark_expanded(&state, sites, true);
        let (rows, _) = sidebar::bookmark_rows(&state);
        let expanded = bookmark_text(&rows);
        let golden =
            std::fs::read_to_string(repo().join("crates/lemma-pdf/tests/golden/proj-outline.txt"))
                .expect("the outline golden of lemma-pdf");
        // The same tree as lemma-pdf's golden file, as the strip shows it.
        let from_golden: String = golden
            .lines()
            .map(|line| {
                let depth = (line.len() - line.trim_start().len()) / 2;
                let (title, dest) = line.trim_start().split_once(" -> ").unwrap();
                let page = dest.split_whitespace().nth(1).unwrap();
                format!("{}{title} → {page}\n", "  ".repeat(depth))
            })
            .collect();
        print!("{expanded}");
        assert_eq!(expanded, from_golden);
        review_snapshot(&state.window, "m3-pdf-bookmarks");

        // Selecting "4.3. Filler subsection 2" goes there, and Back returns.
        let row = rows
            .iter()
            .position(|r| r.1 == "4.3. Filler subsection 2")
            .unwrap() as u32;
        view.goto_page(0);
        wait_for_pages(&state);
        let before = view.anchor().unwrap();
        sidebar::select_bookmark(&state, row);
        common::pump_until(TIMEOUT, || view.anchor().is_some_and(|a| a.page == 2));
        assert_eq!(links::history_len(&state), 1);
        // The view follows: the selected row is that entry's.
        common::pump_until(TIMEOUT, || sidebar::bookmark_rows(&state).1 == Some(row));
        assert!(links::back(&state));
        assert_eq!(view.anchor().unwrap().page, before.page);
        common::pump_until(TIMEOUT, || {
            sidebar::bookmark_rows(&state).1.is_none_or(|r| r < sites)
        });

        // A rebuild keeps the expansion.
        let controller = state.pdf.get().unwrap();
        let generation = controller.generation();
        controller.open(&pdf);
        common::pump_until(TIMEOUT, || controller.generation() > generation);
        common::pump_until(TIMEOUT, || sidebar::bookmarks_loaded(&state));
        assert_eq!(bookmark_text(&sidebar::bookmark_rows(&state).0), expanded);
        // A PDF without bookmarks says so.
        controller.open(
            &common::fixtures()
                .join("pdf/stress.pdf")
                .canonical()
                .unwrap(),
        );
        common::pump_until(TIMEOUT, || {
            controller.pdf().is_some_and(|p| p.ends_with("stress.pdf"))
        });
        common::pump_until(TIMEOUT, || sidebar::bookmarks_loaded(&state));
        assert!(sidebar::bookmark_rows(&state).0.is_empty());
        state.window.destroy();
    }

    /// A rebuild whose outline keeps its titles keeps the bookmark tree (its rows and expansion) and
    /// moves the entries' destinations: the rows' pages and page labels, the row the view selects, a
    /// jump, and the children of an entry that was collapsed, made when it is expanded. The same
    /// outline changes nothing; other titles build the tree again, keeping the expansion.
    fn bookmarks_follow_a_rebuild() {
        let dir = common::temp_dir("bookmarks-rebuild");
        let pdf = dir.join("main.pdf");
        let sizes = vec![(595.0, 842.0); 8];
        // "2.2" on 0-based page `maps`, "3.1" on `examples`.
        let outline = |maps: u32, examples: u32, title: &str| -> Vec<common::OutlineEntry> {
            vec![
                (0, "1. Intro".into(), 0, 72.0),
                (0, "2. Theory".into(), 1, 72.0),
                (1, "2.1. Sets".into(), 1, 400.0),
                (1, format!("2.2. {title}"), maps, 72.0),
                (0, "3. Applications".into(), 4, 72.0),
                (1, "3.1. Examples".into(), examples, 72.0),
                (0, "References".into(), 7, 72.0),
            ]
        };
        common::write_pdf(&pdf, &sizes, &outline(2, 5, "Maps"));
        let state = window(&dir);
        let view = show_pdf(&state, &pdf);
        state.pdf_sidebar.split.set_show_sidebar(true);
        sidebar::show_page(&state, sidebar::Page::Bookmarks);
        common::pump_until(TIMEOUT, || sidebar::bookmarks_loaded(&state));
        let row_of = |title: &str| {
            sidebar::bookmark_rows(&state)
                .0
                .iter()
                .position(|r| r.1 == title)
                .unwrap_or_else(|| panic!("no row {title}")) as u32
        };
        sidebar::set_bookmark_expanded(&state, row_of("2. Theory"), true);
        let controller = state.pdf.get().unwrap();
        let rebuild = |outline: &[common::OutlineEntry]| {
            common::write_pdf(&pdf, &sizes, outline);
            let generation = controller.generation();
            controller.open(&pdf);
            common::pump_until(TIMEOUT, || {
                controller.generation() > generation && sidebar::bookmarks_loaded(&state)
            });
        };
        let builds = sidebar::bookmark_builds(&state);
        let rows = sidebar::bookmark_rows(&state).0;
        rebuild(&outline(2, 5, "Maps"));
        assert_eq!(sidebar::bookmark_builds(&state), builds, "the same outline");
        assert_eq!(sidebar::bookmark_rows(&state).0, rows);

        // "2.2" moves to the fourth page and "3.1" (collapsed) to the seventh.
        rebuild(&outline(3, 6, "Maps"));
        assert_eq!(sidebar::bookmark_builds(&state), builds, "the tree stays");
        assert_eq!(
            bookmark_text(&sidebar::bookmark_rows(&state).0),
            "1. Intro → 1\n2. Theory → 2\n  2.1. Sets → 2\n  2.2. Maps → 4\n3. Applications → 5\n\
             References → 8\n"
        );
        common::pump_until(TIMEOUT, || {
            sidebar::bookmark_page_labels(&state).contains(&("2.2. Maps".into(), "4".into()))
        });
        // On the third page the view is in 2.1 now, no longer in 2.2.
        view.goto_page(2);
        wait_for_pages(&state);
        common::pump_until(TIMEOUT, || {
            sidebar::bookmark_rows(&state).1 == Some(row_of("2.1. Sets"))
        });
        sidebar::select_bookmark(&state, row_of("2.2. Maps"));
        common::pump_until(TIMEOUT, || view.anchor().is_some_and(|a| a.page == 3));
        sidebar::set_bookmark_expanded(&state, row_of("3. Applications"), true);
        assert!(
            bookmark_text(&sidebar::bookmark_rows(&state).0).contains("  3.1. Examples → 7\n"),
            "the children of a collapsed entry take the new destinations"
        );

        // Other titles: the tree is built again, as expanded as it was.
        rebuild(&outline(3, 6, "Functors"));
        assert_eq!(sidebar::bookmark_builds(&state), builds + 1);
        assert_eq!(
            bookmark_text(&sidebar::bookmark_rows(&state).0),
            "1. Intro → 1\n2. Theory → 2\n  2.1. Sets → 2\n  2.2. Functors → 4\n\
             3. Applications → 5\n  3.1. Examples → 7\nReferences → 8\n"
        );
        state.window.destroy();
    }

    /// Acceptance: detaching moves the view into its own window and back, keeping the anchor; in
    /// the PDF window search, SyncTeX, dark pages and reloads (with their anchor) keep working;
    /// closing it re-attaches; showing the pane meanwhile brings it forward.
    fn detach_reattach() {
        let Some(pdf50) = pdf50() else {
            return;
        };
        let dir = common::temp_dir("detach");
        let pdf = dir.join("pdf50.pdf");
        std::fs::copy(&pdf50, &pdf).unwrap();
        let synctex = pdf50.with_extension("synctex.gz");
        let tex = pdf50.with_extension("tex");
        std::fs::copy(&synctex, dir.join("pdf50.synctex.gz")).unwrap();
        let state = window(&dir);
        let view = show_pdf(&state, &pdf);
        let controller = state.pdf.get().unwrap();
        let main_window: gtk::Window = state.window.clone().upcast();
        view.set_scroll_position(0.0, 0.0);
        view.goto_page(30);
        let layout = view.layout().unwrap();
        let y = view.scroll_position().1 + 0.4 * layout.page_size(30).unwrap().1 * view.zoom();
        view.set_scroll_position(0.0, y);
        wait_for_pages(&state);
        let anchor = view.anchor().unwrap();
        println!("  anchor before: {anchor:?}");
        // What follows the view while it is in the main window; the PDF window adds its own while
        // it is open and takes it away again (each runs on every scroll).
        let callbacks = view.changed_callbacks();

        let close = |a: lemma_pdf::Anchor, b: lemma_pdf::Anchor| {
            a.page == b.page && (a.frac - b.frac).abs() < 0.01
        };
        // Detaching while the focus is in the PDF pane (the page entry) moves it out first.
        let page_entry = controller
            .toolbar()
            .observe_children()
            .into_iter()
            .filter_map(|w| w.ok()?.downcast::<gtk::Entry>().ok())
            .next()
            .expect("the page entry");
        page_entry.grab_focus();
        common::pump_until(TIMEOUT, || focus_within(&state.window, &page_entry));
        activate(&state, "win.pdf-detach");
        assert!(detach::is_detached(&state));
        let action_state = |state: &WindowState| {
            state
                .window
                .lookup_action("pdf-detach")
                .unwrap()
                .state()
                .and_then(|v| v.get::<bool>())
        };
        assert_eq!(action_state(&state), Some(true));
        let window = detach::window(&state).expect("the PDF window");
        common::pump_until(TIMEOUT, || window.is_mapped());
        assert!(!focus_within(&state.window, &page_entry));
        assert!(
            focus_within(&window, &view),
            "the PDF window's view has the focus"
        );
        assert_eq!(
            view.root().map(|r| r.upcast::<gtk::Widget>()),
            Some(window.clone().upcast())
        );
        assert!(!state.pdf_pane.is_visible());
        wait_for_pages(&state);
        common::pump_for(Duration::from_millis(200));
        let detached = view.anchor().unwrap();
        println!(
            "  anchor detached: {detached:?} (view {}x{})",
            view.width(),
            view.height()
        );
        assert!(close(anchor, detached), "{anchor:?} vs {detached:?}");
        review_snapshot(&window, "m3-pdf-detached");

        // The toolbar's actions work in the PDF window.
        let dark = view.is_dark();
        WidgetExt::activate_action(&view, "win.pdf-invert", None).expect("shared");
        assert_eq!(view.is_dark(), !dark);
        WidgetExt::activate_action(&view, "win.pdf-invert", None).unwrap();
        assert_eq!(view.is_dark(), dark);
        assert!(
            WidgetExt::activate_action(&view, "win.close-tab", None).is_err(),
            "editing actions stay in the main window"
        );
        // Search.
        search::show(&state);
        let entry = search::entry(&state).unwrap();
        assert_eq!(
            entry.root().map(|r| r.upcast::<gtk::Widget>()),
            Some(window.clone().upcast())
        );
        let status = search_all(&state, "Compare");
        assert_eq!(status.total, 50);
        search::close(&state);
        // SyncTeX forward search highlights in the detached view.
        let line = std::fs::read_to_string(&tex)
            .unwrap()
            .lines()
            .position(|l| l.contains("\\section{Section 12}"))
            .unwrap() as u32
            + 2;
        // The SyncTeX file records the fixture's own source path.
        controller.forward_search(&tex.canonical().unwrap(), line);
        common::pump_until(TIMEOUT, || view.highlight().is_some());
        assert_eq!(view.highlight().unwrap().0, 11);
        wait_for_pages(&state);
        // A reload keeps the anchor.
        view.goto_page(20);
        wait_for_pages(&state);
        let before_reload = view.anchor().unwrap();
        let generation = controller.generation();
        controller.open(&pdf);
        common::pump_until(TIMEOUT, || controller.generation() > generation);
        common::pump_for(Duration::from_millis(50));
        assert!(close(before_reload, view.anchor().unwrap()));
        wait_for_pages(&state);
        // The main window's memory trim (it is in the background) leaves the PDF alone while its
        // window is in use: the pages off screen stay cached.
        view.prefetch(0..2);
        common::pump_until(TIMEOUT, || !view.cached_keys(1).is_empty());
        common::pump_until(TIMEOUT, || window.is_active());
        let cached = view.cache_used();
        state.trim_memory();
        assert_eq!(view.cache_used(), cached, "the PDF window is active");

        // Showing the pane brings the PDF window forward and keeps the pane hidden.
        state.pdf_pane.set_visible(true);
        common::pump_until(TIMEOUT, || !state.pdf_pane.is_visible());
        assert!(detach::is_detached(&state));

        // Re-attaching keeps the anchor.
        view.goto_page(7);
        wait_for_pages(&state);
        let before_attach = view.anchor().unwrap();
        activate(&state, "win.pdf-detach");
        assert!(!detach::is_detached(&state));
        assert_eq!(action_state(&state), Some(false));
        assert!(state.pdf_pane.is_visible());
        assert_eq!(
            view.root().map(|r| r.upcast::<gtk::Widget>()),
            Some(main_window.clone().upcast())
        );
        common::pump_until(TIMEOUT, || !window.is_visible());
        wait_for_pages(&state);
        common::pump_for(Duration::from_millis(200));
        let attached = view.anchor().unwrap();
        println!("  anchor attached: {attached:?}");
        assert!(
            close(before_attach, attached),
            "{before_attach:?} vs {attached:?}"
        );
        assert_eq!(view.changed_callbacks(), callbacks, "after Attach");

        // Closing the PDF window re-attaches the view.
        println!("  closing the PDF window");
        activate(&state, "win.pdf-detach");
        let window = detach::window(&state).unwrap();
        common::pump_until(TIMEOUT, || window.is_mapped());
        assert_eq!(view.changed_callbacks(), callbacks + 1, "while detached");
        window.close();
        common::pump_until(TIMEOUT, || !detach::is_detached(&state));
        assert_eq!(action_state(&state), Some(false));
        assert!(state.pdf_pane.is_visible());
        assert!(view.is_ancestor(&state.pdf_pane));
        assert_eq!(
            view.changed_callbacks(),
            callbacks,
            "after closing the window"
        );
        wait_for_pages(&state);

        // Closing the main window closes the PDF window too.
        println!("  closing the main window");
        activate(&state, "win.pdf-detach");
        let window = detach::window(&state).unwrap();
        common::pump_until(TIMEOUT, || window.is_mapped());
        state.window.destroy();
        common::pump_until(TIMEOUT, || !window.is_visible());
    }

    /// `--demo pdf-search --snapshot` searches pdf50 and shows the matches (`l-pdf-search.png`);
    /// with `LEMMA_DEMO_PDF_STRIP=thumbnails` and no query it shows the strip
    /// (`l-pdf-thumbs.png`).
    fn demo_pdf_search() {
        if pdf50().is_none() {
            return;
        }
        let dir = common::temp_dir("demo");
        for (name, env) in [
            ("search", vec![]),
            (
                "thumbs",
                vec![(search::QUERY_ENV, ""), (search::STRIP_ENV, "thumbnails")],
            ),
        ] {
            let png = dir.join(format!("{name}.png"));
            let mut command = Command::new(env!("CARGO_BIN_EXE_lemma"));
            command
                .arg(repo().join("target/fixtures/pdf50.tex"))
                .args(["--demo", "pdf-search", "--quit-after-ms", "1", "--snapshot"])
                .arg(&png)
                .env("LEMMA_CONFIG", "/dev/null")
                .env("XDG_STATE_HOME", dir.join("state"))
                .env("XDG_CACHE_HOME", dir.join("cache"))
                .env("XDG_DATA_HOME", dir.join("data"));
            for (key, value) in env {
                command.env(key, value);
            }
            let output = command.output().expect("run lemma");
            let stdout = String::from_utf8_lossy(&output.stdout);
            print!("{stdout}");
            eprint!("{}", String::from_utf8_lossy(&output.stderr));
            assert!(output.status.success(), "lemma failed: {:?}", output.status);
            assert!(stdout.contains("demo pdf-search:"), "{stdout}");
            if name == "search" {
                assert!(
                    stdout.contains("\"nulla\":") && stdout.contains("1 of"),
                    "{stdout}"
                );
            } else {
                assert!(stdout.contains("strip: thumbnails of pages 1–"), "{stdout}");
            }
            let texture = gdk::Texture::from_filename(&png).expect("the PNG loads");
            assert!(texture.width() > 0);
        }
    }

    // ----- real key events -----

    mod real_keys {
        //! The PDF's keys on real key events (a private Broadway daemon, see `tests/broadway_input`):
        //! `/`, Enter, `n`, `N` and Escape (Vim style), Ctrl+F, Enter and Shift+Enter (GNOME
        //! style), Alt+Left after a link jump, Left, Right, `h` and `l` (sideways, and the focus
        //! stays in the view), Ctrl+1 and Ctrl+0, and the detached window's Ctrl+F and Alt+Left (and
        //! no Ctrl+W there).

        use super::*;
        use broadway_input::{ALT, Browser, CONTROL, SHIFT};

        pub fn parent() {
            broadway_input::run_child("pdf_m3_real_keys_child", 34);
        }

        fn current(state: &WindowState) -> Option<usize> {
            search::status(state).and_then(|s| s.current)
        }

        pub fn child() {
            let dir = copy_proj("keys");
            let state = window(&dir);
            // The accelerators the application installs at start-up.
            lemma_app::app::set_accels(&state.app, &lemma_config::KeysCfg::default());
            let mut browser = Browser::connect_drawing();
            browser.settle = Duration::from_millis(20);
            let editor = glib::MainContext::default()
                .block_on(state.open_file(&dir.join("main.tex")))
                .expect("open main.tex");
            let view = show_pdf(&state, &dir.join("main.pdf"));
            view.goto_page(0);
            wait_for_pages(&state);
            assert!(view.grab_focus());
            common::pump_until(TIMEOUT, || view.has_focus());

            println!("child: / and n, N, Escape in the view");
            browser.key(gdk::Key::slash, 0);
            common::pump_until(TIMEOUT, || search::entry(&state).is_some());
            let entry = search::entry(&state).unwrap();
            common::pump_until(TIMEOUT, || focus_within(&state.window, &entry));
            browser.text("yoneda");
            browser.key(gdk::Key::Return, 0);
            common::pump_until(TIMEOUT, || {
                search::status(&state)
                    .is_some_and(|s| s.done && s.query.as_deref() == Some("yoneda"))
            });
            let total = search::status(&state).unwrap().total;
            assert!(total >= 3, "{total}");
            common::pump_until(TIMEOUT, || view.has_focus());
            assert_eq!(current(&state), Some(1));
            browser.key(gdk::Key::n, 0);
            common::pump_until(TIMEOUT, || current(&state) == Some(2));
            browser.key(gdk::Key::n, 0);
            common::pump_until(TIMEOUT, || current(&state) == Some(3));
            browser.key(gdk::Key::N, SHIFT);
            common::pump_until(TIMEOUT, || current(&state) == Some(2));
            browser.key(gdk::Key::Escape, 0);
            common::pump_until(TIMEOUT, || !search::status(&state).unwrap().open);
            assert!(view.pages_with_matches().is_empty());
            assert!(view.has_focus());
            // Without a search, n does nothing in the view.
            let anchor = view.anchor();
            browser.key(gdk::Key::n, 0);
            common::pump_for(Duration::from_millis(50));
            assert_eq!(view.anchor(), anchor);

            println!("child: Ctrl+F, Enter and Shift+Enter in the entry");
            browser.key(gdk::Key::f, CONTROL);
            common::pump_until(TIMEOUT, || focus_within(&state.window, &entry));
            browser.text("lemma");
            browser.key(gdk::Key::Return, 0);
            common::pump_until(TIMEOUT, || {
                search::status(&state)
                    .is_some_and(|s| s.done && s.query.as_deref() == Some("lemma"))
            });
            assert_eq!(current(&state), Some(1));
            browser.key(gdk::Key::Return, 0);
            common::pump_until(TIMEOUT, || current(&state) == Some(2));
            assert!(
                focus_within(&state.window, &entry),
                "the focus stays in the entry"
            );
            browser.key(gdk::Key::Return, SHIFT);
            common::pump_until(TIMEOUT, || current(&state) == Some(1));
            browser.key(gdk::Key::Escape, 0);
            common::pump_until(TIMEOUT, || !search::status(&state).unwrap().open);
            common::pump_until(TIMEOUT, || view.has_focus());

            println!("child: Alt+Left after a link jump");
            let links = page_links(&state, 0);
            let link = links
                .iter()
                .find(|l| matches!(l.dest, LinkDest::Page { page, .. } if page > 0))
                .expect("a link to another page");
            let before = view.anchor().unwrap();
            let (x, y) = centre(&view, 0, link.area);
            assert!(links::click(&state, x, y));
            assert_ne!(view.anchor().unwrap().page, before.page);
            browser.key(gdk::Key::Left, ALT);
            common::pump_until(TIMEOUT, || links::history_len(&state) == 0);
            assert_eq!(view.anchor().unwrap().page, before.page);

            println!("child: Left, Right, h and l; Ctrl+1 and Ctrl+0");
            // At fit width there is nothing to scroll sideways, and the keys stay in the view.
            assert!(view.is_fit_width());
            let before = view.scroll_position();
            for key in [gdk::Key::Right, gdk::Key::Left, gdk::Key::l, gdk::Key::h] {
                browser.key(key, 0);
                assert_eq!(view.scroll_position(), before, "{key:?}");
                assert!(view.has_focus(), "{key:?} keeps the focus in the view");
            }
            browser.key(gdk::Key::_1, CONTROL);
            common::pump_until(TIMEOUT, || view.zoom() == 1.0);
            assert!(
                view.layout().unwrap().content_size(1.0).0 > f64::from(view.width()) + 100.0,
                "at 100% the page is wider than the view"
            );
            let x = |view: &PdfView| view.scroll_position().0;
            for (key, right) in [
                (gdk::Key::Right, true),
                (gdk::Key::l, true),
                (gdk::Key::h, false),
                (gdk::Key::Left, false),
            ] {
                let from = x(&view);
                browser.key(key, 0);
                common::pump_until(TIMEOUT, || {
                    if right {
                        x(&view) > from
                    } else {
                        x(&view) < from
                    }
                });
                assert!(view.has_focus(), "{key:?}");
            }
            browser.key(gdk::Key::_0, CONTROL);
            common::pump_until(TIMEOUT, || view.is_fit_width());

            println!("child: the detached window");
            WidgetExt::activate_action(&state.window, "win.pdf-detach", None).unwrap();
            let window = detach::window(&state).unwrap();
            common::pump_until(TIMEOUT, || window.is_mapped());
            window.present();
            common::pump_until(TIMEOUT, || window.is_active());
            assert!(view.grab_focus());
            common::pump_until(TIMEOUT, || view.has_focus());
            browser.key(gdk::Key::f, CONTROL);
            common::pump_until(TIMEOUT, || focus_within(&window, &entry));
            assert!(search::status(&state).unwrap().open);
            browser.key(gdk::Key::Escape, 0);
            common::pump_until(TIMEOUT, || !search::status(&state).unwrap().open);
            common::pump_until(TIMEOUT, || view.has_focus());
            view.goto_page(0);
            wait_for_pages(&state);
            let before = view.anchor().unwrap();
            let (x, y) = centre(&view, 0, link.area);
            assert!(links::click(&state, x, y));
            assert_eq!(links::history_len(&state), 1);
            assert_ne!(view.anchor().unwrap().page, before.page);
            browser.key(gdk::Key::Left, ALT);
            common::pump_until(TIMEOUT, || links::history_len(&state) == 0);
            assert_eq!(view.anchor().unwrap().page, before.page);
            // The editing keys stay in the main window: Ctrl+W closes no tab.
            browser.key(gdk::Key::w, CONTROL);
            common::pump_for(Duration::from_millis(100));
            assert_eq!(state.editors().len(), 1);
            assert!(state.editors()[0].document().path() == editor.document().path());
            state.window.destroy();
            common::pump_until(TIMEOUT, || !window.is_visible());
        }
    }

    /// The outline of [`perf_bookmarks_after_rebuilds`]: `count` top-level entries titled
    /// `"{title} {k}"`, one per page, `y` bp from its top.
    fn flat_outline(count: u32, title: &str, y: f64) -> Vec<common::OutlineEntry> {
        (0..count)
            .map(|k| (0, format!("{title} {k}"), k, y))
            .collect()
    }

    /// What following the view costs the strip per scroll step with a large outline: each step's
    /// change runs `follow_view`, which looks through the bookmark rows for the section the view is
    /// in. A scroll step (`set_scroll_position`, with every handler of the view's change) is timed
    /// with the Bookmarks page shown and with the strip hidden, on 5000 bookmarks (five a page on
    /// 1000 pages, top level) and on 500: the difference ≤ 0.25 ms in a release build (measured
    /// 5.3 and 5.7 µs; 86 µs and 0.94 ms, up to 8 ms, while every step read every row from the
    /// tree).
    fn perf_bookmark_follow() {
        for (pages, per_page) in [(100u32, 5u32), (1000, 5)] {
            let dir = common::temp_dir(&format!("perf-bookmark-follow-{pages}"));
            let pdf = dir.join("main.pdf");
            let sizes = vec![(595.0, 842.0); pages as usize];
            let outline: Vec<common::OutlineEntry> = (0..pages)
                .flat_map(|page| {
                    (0..per_page).map(move |k| {
                        (
                            0,
                            format!("Section {page}.{k}"),
                            page,
                            100.0 + 140.0 * f64::from(k),
                        )
                    })
                })
                .collect();
            common::write_pdf(&pdf, &sizes, &outline);
            let state = window(&dir);
            let view = show_pdf(&state, &pdf);
            state.pdf_sidebar.split.set_show_sidebar(true);
            sidebar::show_page(&state, sidebar::Page::Bookmarks);
            common::pump_until(TIMEOUT, || sidebar::bookmarks_loaded(&state));
            let rows = sidebar::bookmark_rows(&state).0.len();
            assert_eq!(rows, outline.len());
            let steps = |label: &str| {
                view.goto_page(pages / 2);
                common::pump_for(Duration::from_millis(100));
                let (x, y0) = view.scroll_position();
                let mut times = Vec::new();
                for i in 0..300 {
                    let started = std::time::Instant::now();
                    view.set_scroll_position(x, y0 + 40.0 * f64::from(i));
                    times.push(started.elapsed());
                    common::pump_for(Duration::from_millis(1));
                }
                let (median, max) = median_max(&mut times);
                println!(
                    "  {rows} bookmarks, {label}: a scroll step {median:.1?} median, {max:.1?} max"
                );
                median
            };
            let shown = steps("Bookmarks shown");
            // The current section is selected (the follow ran).
            assert!(sidebar::bookmark_rows(&state).1.is_some());
            state.pdf_sidebar.split.set_show_sidebar(false);
            common::pump_for(Duration::from_millis(100));
            let hidden = steps("strip hidden");
            let follow = shown.saturating_sub(hidden);
            println!("  {rows} bookmarks: following the view costs {follow:.1?} a scroll step");
            state.window.destroy();
            if !cfg!(debug_assertions) {
                assert!(follow <= Duration::from_micros(250), "{rows}: {follow:?}");
            }
        }
    }

    /// The median and the largest of `times`.
    fn median_max(times: &mut [Duration]) -> (Duration, Duration) {
        times.sort_unstable();
        (times[times.len() / 2], times[times.len() - 1])
    }

    /// Rebuilds while the strip shows 500 bookmarks (one top-level entry per page): the longest
    /// main-loop iteration (`common::timed_iteration`) from the reload until the outline of the new
    /// generation is shown, and 150 ms after, when the outline is the same (most builds), when only
    /// its destinations moved (text added on a page moves the sections after it), and when its
    /// titles changed (the tree is built again, printed only). The window's frames are left out
    /// and printed apart: Broadway renders a whole frame in software (20–70 ms) about once a second,
    /// whatever changed, while replacing the rows costs the main thread when the outline arrives.
    fn perf_bookmarks_after_rebuilds() {
        const ENTRIES: u32 = 500;
        let dir = common::temp_dir("perf-bookmarks");
        let pdf = dir.join("main.pdf");
        let sizes = vec![(595.0, 842.0); ENTRIES as usize];
        common::write_pdf(&pdf, &sizes, &flat_outline(ENTRIES, "Section", 100.0));
        let state = window(&dir);
        show_pdf(&state, &pdf);
        state.pdf_sidebar.split.set_show_sidebar(true);
        sidebar::show_page(&state, sidebar::Page::Bookmarks);
        common::pump_until(TIMEOUT, || sidebar::bookmarks_loaded(&state));
        assert_eq!(sidebar::bookmark_rows(&state).0.len(), ENTRIES as usize);
        let frame_start: Rc<std::cell::Cell<Option<std::time::Instant>>> = Rc::default();
        let painted: Rc<std::cell::Cell<Duration>> = Rc::default();
        let frames: Rc<RefCell<Vec<Duration>>> = Rc::default();
        let clock = state.window.frame_clock().expect("a frame clock");
        let start = frame_start.clone();
        let before_paint =
            clock.connect_before_paint(move |_| start.set(Some(std::time::Instant::now())));
        let (start, sum, all) = (frame_start.clone(), painted.clone(), frames.clone());
        let after_paint = clock.connect_after_paint(move |_| {
            if let Some(t) = start.take() {
                sum.set(sum.get() + t.elapsed());
                all.borrow_mut().push(t.elapsed());
            }
        });
        let controller = state.pdf.get().unwrap();
        let rebuild = |outline: &[common::OutlineEntry]| -> Duration {
            common::write_pdf(&pdf, &sizes, outline);
            let generation = controller.generation();
            controller.open(&pdf);
            let mut longest = Duration::ZERO;
            let mut iterate = || {
                painted.set(Duration::ZERO);
                let took = common::timed_iteration();
                longest = longest.max(took.saturating_sub(painted.get()));
                std::thread::sleep(Duration::from_millis(1));
            };
            let deadline = std::time::Instant::now() + TIMEOUT;
            while controller.generation() <= generation || !sidebar::bookmarks_loaded(&state) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the rebuild timed out"
                );
                iterate();
            }
            let after = std::time::Instant::now() + Duration::from_millis(150);
            while std::time::Instant::now() < after {
                iterate();
            }
            longest
        };
        let (mut same, mut moved, mut retitled) = (Vec::new(), Vec::new(), Vec::new());
        for run in 0..7 {
            same.push(rebuild(&flat_outline(ENTRIES, "Section", 100.0)));
            moved.push(rebuild(&flat_outline(
                ENTRIES,
                "Section",
                100.0 + 3.0 * f64::from(run + 1),
            )));
            retitled.push(rebuild(&flat_outline(
                ENTRIES,
                &format!("Part {run}"),
                100.0,
            )));
            rebuild(&flat_outline(ENTRIES, "Section", 100.0));
        }
        clock.disconnect(before_paint);
        clock.disconnect(after_paint);
        let frames = frames.take();
        println!(
            "  runs: the same {same:.1?}, moved {moved:.1?}, titles changed {retitled:.1?}; {} \
             window frames, the longest {:.1?} (not counted)",
            frames.len(),
            frames.iter().max()
        );
        let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
        let ((same_median, same_max), (moved_median, moved_max), (retitled_median, retitled_max)) = (
            median_max(&mut same),
            median_max(&mut moved),
            median_max(&mut retitled),
        );
        println!(
            "  {ENTRIES} bookmarks, longest iteration after a rebuild (median / max): the same \
             outline {same_median:.1?} / {same_max:.1?}, destinations moved {moved_median:.1?} / \
             {moved_max:.1?}, titles changed {retitled_median:.1?} / {retitled_max:.1?} (load {})",
            load.split_whitespace().next().unwrap_or("?")
        );
        state.window.destroy();
        if cfg!(debug_assertions) {
            println!("    (debug build: budgets not checked)");
            return;
        }
        for (what, median) in [("the same outline", same_median), ("moved", moved_median)] {
            assert!(
                median <= Duration::from_millis(5),
                "{what}: {median:?} (titles changed: {retitled_median:?})"
            );
        }
    }
}
