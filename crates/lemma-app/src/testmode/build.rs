//! `--build`: builds the open project and waits for PDF / first error display.

use super::wait_until;
use crate::build_ui::{Reason, status_text};
use crate::window::WindowState;
use lemma_build::{BuildOutcome, BuildStatus};
use lemma_core::Severity;
use std::rc::Rc;
use std::time::Duration;

const BUILD_SLACK: Duration = Duration::from_secs(30);
const SHOW_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn run_build(state: Rc<WindowState>) -> Result<(), String> {
    let build = state.build.get().ok_or("there is no build controller")?;
    let (tx, rx) = async_channel::bounded::<BuildOutcome>(1);
    build.connect_finished(move |o| {
        let _ = tx.try_send(o.clone());
    });
    build.request(Reason::Manual);

    let timeout = Duration::from_secs(state.config.build.timeout_s) + BUILD_SLACK;
    let mut outcome = None;
    wait_until(timeout, "the build to finish", || {
        outcome = rx.try_recv().ok();
        outcome.is_some() || !build.is_busy()
    })
    .await?;
    let outcome =
        outcome.ok_or_else(|| format!("the build did not start: {}", state.status.build.text()))?;
    let (errs, warns, _) = build.diagnostics().counts();
    println!("build: {}", status_text(&outcome, errs, warns));
    match &outcome.status {
        BuildStatus::Success | BuildStatus::Errors => {}
        BuildStatus::Cancelled => return Err("the build was stopped".into()),
        BuildStatus::TimedOut => return Err("the build timed out".into()),
        BuildStatus::SpawnFailed(e) => return Err(format!("could not run compiler: {e}")),
    }
    if let (true, Some(new_pdf), Some(ctrl)) = (outcome.has_output(), &outcome.pdf, state.pdf.get())
    {
        let view = ctrl.view();
        wait_until(SHOW_TIMEOUT, "the new PDF to render", || {
            let vis = view.visible_pages();
            ctrl.shows_requested()
                && ctrl.pdf().as_deref() == Some(new_pdf.as_path())
                && !vis.is_empty()
                && vis.into_iter().all(|p| view.is_page_rendered(p))
        })
        .await?;
    }
    if outcome.status == BuildStatus::Errors {
        let probs = build.diagnostics().problems();
        if let Some(first) = probs.iter().position(|p| p.severity == Severity::Error) {
            build.diagnostics().activate(first);
            let (path, line) = (&probs[first].path, probs[first].line);
            wait_until(SHOW_TIMEOUT, "the first error to open", || {
                state.active_editor().is_some_and(|e| {
                    e.document().path() == path && line.is_none_or(|l| e.cursor_position().0 == l)
                })
            })
            .await?;
            let at = line.map_or_else(String::new, |l| format!(":{l}"));
            println!("build: first error at {}{at}", path.display());
        }
    }
    Ok(())
}
