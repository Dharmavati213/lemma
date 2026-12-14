//! `--demo pdf`: opens existing PDF, fills page cache, zooms to show three pages.

use super::wait_until;
use crate::pdf::pdf_view::{PAGE_GAP, PdfView};
use crate::window::WindowState;
use gtk::prelude::*;
use std::rc::Rc;
use std::time::{Duration, Instant};

const LOAD_TIMEOUT: Duration = Duration::from_secs(10);
const FILL_TIMEOUT: Duration = Duration::from_secs(15);
const SHOWN_PAGES: u32 = 3;

pub async fn run_demo(state: Rc<WindowState>) -> Result<(), String> {
    let build = state.build.get().ok_or("there is no build controller")?;
    let ctrl = state.pdf.get().ok_or("there is no PDF preview")?;
    let pdf = build
        .show_existing_pdf()
        .await
        .map_err(|e| format!("no PDF to show ({e}); build the document first"))?;
    let view = ctrl.view();
    wait_until(LOAD_TIMEOUT, "the PDF to open", || {
        ctrl.pdf().as_deref() == Some(pdf.as_path())
            && view.page_count() > 0
            && view.render_scale_q() > 0
    })
    .await?;
    super::wait_for_frames(&state.window, 1).await;

    fill_cache(view).await?;
    let filled = (view.cache_used(), view.page_count());
    let ph = view
        .layout()
        .ok_or("the PDF has no layout")?
        .page_size(0)
        .map_or(842.0, |s| s.1);
    let gaps = (f64::from(SHOWN_PAGES) + 0.5) * PAGE_GAP;
    view.set_zoom(
        (f64::from(view.height()) - gaps) / (f64::from(SHOWN_PAGES) * ph),
        None,
    );
    view.set_scroll_position(0.0, 0.0);
    let shown = 0..SHOWN_PAGES.min(view.page_count());
    wait_until(LOAD_TIMEOUT, "three pages to render", || {
        let vis = view.visible_pages();
        vis.start == 0
            && vis.end >= shown.end
            && view.render_scale_q() == lemma_pdf::scale_q(view.zoom(), view.device_scale())
            && shown.clone().all(|p| view.is_page_rendered(p))
    })
    .await?;
    println!(
        "demo pdf: {} ({} pages); cache filled to {:.1} MiB of {:.0} MiB; showing pages 1–{} at \
         {:.0}% (render scale {:.3}, surface scale {})",
        pdf.display(),
        filled.1,
        filled.0 as f64 / f64::from(1 << 20),
        view.cache_cap() as f64 / f64::from(1 << 20),
        shown.end,
        view.zoom() * 100.0,
        lemma_pdf::scale_of(view.render_scale_q()),
        view.device_scale(),
    );
    Ok(())
}

async fn fill_cache(view: &PdfView) -> Result<(), String> {
    let (deadline, count) = (Instant::now() + FILL_TIMEOUT, view.page_count());
    loop {
        let cached = (0..count).filter(|&p| view.is_page_rendered(p)).count();
        let full = view.cache_used() + view.cache_used() / cached.max(1) > view.cache_cap();
        if cached as u32 == count || (full && view.outstanding_requests() == 0) {
            return Ok(());
        }
        if Instant::now() > deadline {
            return Err(format!(
                "the page cache did not fill within {FILL_TIMEOUT:?} ({} bytes)",
                view.cache_used()
            ));
        }
        if view.outstanding_requests() == 0 {
            view.prefetch(0..count);
        }
        glib::timeout_future(Duration::from_millis(10)).await;
    }
}
