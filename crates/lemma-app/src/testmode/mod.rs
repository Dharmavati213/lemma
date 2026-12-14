//! Scripted runs (`--demo`, `--apply-as-agent`, `--build`, `--sidebar`, `--mem-report`,
//! `--snapshot`, `--quit-after-ms`) and helper binary lookup.

pub mod agent;
pub mod build;
pub mod completion;
pub mod pdf;
pub mod review;

use crate::cli::{Demo, Options};
use crate::{memreport, window::WindowState};
use gtk::prelude::*;
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

const FRAME_TIMEOUT: Duration = Duration::from_secs(5);
pub const FAKE_AGENT_ENV: &str = "LEMMA_FAKE_AGENT";
const POPOVER_TAIL: f32 = 12.0;

pub async fn run(state: &Rc<WindowState>, opts: &Options, started: Instant) -> Result<(), String> {
    let mut fails = Vec::new();
    if let Some(demo) = opts.demo
        && let Err(e) = run_demo(state, demo).await
    {
        fails.push(format!("--demo {}: {e}", demo.name()));
    }
    if let Some(json) = &opts.apply_as_agent
        && let Err(e) = review::run_apply_as_agent(state.clone(), json.clone()).await
    {
        fails.push(format!("--apply-as-agent: {e}"));
    }
    if opts.build
        && let Err(e) = build::run_build(state.clone()).await
    {
        fails.push(format!("--build: {e}"));
    }
    if let Some(page) = opts.sidebar {
        state.sidebar.show_page(page.name());
    }
    if !wait_for_frames(&state.window, 1).await {
        tracing::warn!("no frames were drawn within {FRAME_TIMEOUT:?}");
    }
    let deadline = opts.quit_after.map(|after| started + after);
    if let Some(dl) = deadline {
        glib::timeout_future(dl.saturating_duration_since(Instant::now())).await;
    }
    if opts.mem_report {
        memreport::print_report(&format!("after {} ms", started.elapsed().as_millis()));
    }
    if let Some(png) = &opts.snapshot {
        match snapshot_next_frame(&state.window, png).await {
            Ok((w, h)) => println!("snapshot: {} ({w}x{h})", png.display()),
            Err(e) => fails.push(e),
        }
    }
    if deadline.is_some() {
        state.app.quit();
    }
    if fails.is_empty() {
        Ok(())
    } else {
        Err(fails.join("; "))
    }
}

async fn run_demo(state: &Rc<WindowState>, demo: Demo) -> Result<(), String> {
    let s = state.clone();
    match demo {
        Demo::Review => review::run_demo(s).await,
        Demo::Pdf => pdf::run_demo(s).await,
        Demo::Agent => agent::run_demo(s).await,
        Demo::Completion => completion::run_demo(s).await,
        Demo::Outline => crate::outline_panel::run_demo(s).await,
        Demo::HoverRef => crate::labels::run_hover_ref_demo(s).await,
        Demo::MathPreview => crate::editor::math_preview::run_demo(s).await,
        Demo::PdfSearch => crate::pdf::search::run_demo(s).await,
        Demo::Palette => crate::palette::run_demo(s).await,
        Demo::Search => crate::search_panel::run_demo(s).await,
        Demo::Prefs => crate::prefs::run_demo(s).await,
        Demo::Pairs => crate::editor::pairs::run_demo(s).await,
        Demo::Templates => crate::templates::run_demo(s).await,
    }
}

pub fn demo_dir(prefix: &str) -> Result<PathBuf, String> {
    let dir = crate::fsutil::private_temp_dir(prefix)
        .map_err(|e| format!("cannot create a temporary directory: {e}"))?;
    crate::fsutil::remove_at_exit(&dir);
    Ok(dir)
}

pub fn sibling_binary(name: &str) -> Option<PathBuf> {
    sibling_of(&std::env::current_exe().ok()?, name)
}

pub fn cargo_profile_dir(exe: &Path) -> Option<PathBuf> {
    const LOCKS: [&str; 3] = [".cargo-lock", ".cargo-artifact-lock", ".cargo-build-lock"];
    exe.ancestors()
        .skip(1)
        .find(|d| LOCKS.iter().any(|l| d.join(l).is_file()))
        .map(Path::to_path_buf)
}

fn sibling_of(exe: &Path, name: &str) -> Option<PathBuf> {
    let dir = exe.parent()?;
    let bin = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    [
        Some(dir.join(&bin)),
        dir.parent().map(|d| d.join(&bin)),
        cargo_profile_dir(exe).map(|d| d.join(&bin)),
    ]
    .into_iter()
    .flatten()
    .find(|p| p.is_file() && crate::fsutil::is_executable(p))
}

pub fn fake_agent_binary() -> Option<PathBuf> {
    match std::env::var_os(FAKE_AGENT_ENV) {
        Some(p) => {
            let p = PathBuf::from(p);
            (p.is_file() && crate::fsutil::is_executable(&p)).then_some(p)
        }
        None => sibling_binary("lemma-fake-agent"),
    }
}

pub async fn wait_until(
    timeout: Duration,
    what: &str,
    mut done: impl FnMut() -> bool,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    while !done() {
        if Instant::now() > deadline {
            return Err(format!("timed out waiting for {what}"));
        }
        glib::timeout_future(Duration::from_millis(10)).await;
    }
    Ok(())
}

pub async fn wait_for_frames(widget: &impl IsA<gtk::Widget>, frames: u32) -> bool {
    let Some(clock) = widget.frame_clock() else {
        return false;
    };
    let (tx, rx) = async_channel::bounded(1);
    let painted = Cell::new(0);
    let h = clock.connect_after_paint(move |_| {
        painted.set(painted.get() + 1);
        if painted.get() == frames {
            let _ = tx.try_send(());
        }
    });
    widget.queue_draw();
    let ok = glib::future_with_timeout(FRAME_TIMEOUT, rx.recv())
        .await
        .is_ok_and(|r| r.is_ok());
    clock.disconnect(h);
    ok
}

pub async fn snapshot_next_frame(
    widget: &impl IsA<gtk::Widget>,
    path: &Path,
) -> Result<(i32, i32), String> {
    let w = widget.as_ref().clone();
    let clock = w
        .frame_clock()
        .ok_or("snapshot: the window is not realized")?;
    let (tx, rx) = async_channel::bounded(1);
    let taken = Cell::new(false);
    let (target, path) = (w.clone(), path.to_owned());
    let h = clock.connect_after_paint(move |_| {
        if !taken.replace(true) {
            let _ = tx.try_send(snapshot_png(&target, &path));
        }
    });
    w.queue_draw();
    let res = glib::future_with_timeout(FRAME_TIMEOUT, rx.recv()).await;
    clock.disconnect(h);
    match res {
        Ok(Ok(r)) => r,
        _ => Err(format!(
            "snapshot: no frame was drawn within {FRAME_TIMEOUT:?}"
        )),
    }
}

pub fn snapshot_png(widget: &impl IsA<gtk::Widget>, path: &Path) -> Result<(i32, i32), String> {
    let w = widget.as_ref();
    let (width, height) = (w.width(), w.height());
    if width <= 0 || height <= 0 {
        return Err("snapshot: the window has no size yet".into());
    }
    let snap = gtk::Snapshot::new();
    gtk::WidgetPaintable::new(Some(w)).snapshot(&snap, f64::from(width), f64::from(height));
    snapshot_popovers(w, &snap);
    let node = snap
        .to_node()
        .ok_or("snapshot: the window has not drawn anything")?;
    let rend = gtk::gsk::CairoRenderer::new();
    rend.realize(None)
        .map_err(|e| format!("snapshot: cannot start the cairo renderer: {e}"))?;
    let vp = gtk::graphene::Rect::new(0.0, 0.0, width as f32, height as f32);
    let tex = rend.render_texture(&node, Some(&vp));
    rend.unrealize();
    tex.save_to_png(path)
        .map_err(|e| format!("snapshot: cannot write {}: {e}", path.display()))?;
    Ok((width, height))
}

fn snapshot_popovers(widget: &gtk::Widget, snap: &gtk::Snapshot) {
    let mut stack = vec![widget.clone()];
    while let Some(parent) = stack.pop() {
        let mut child = parent.first_child();
        while let Some(c) = child {
            child = c.next_sibling();
            stack.push(c.clone());
            let Ok(pop) = c.clone().downcast::<gtk::Popover>() else {
                continue;
            };
            if !pop.is_mapped() {
                continue;
            }
            let (w, h) = (pop.width(), pop.height());
            if let Some(origin) = popover_origin(widget, &pop).filter(|_| w > 0 && h > 0) {
                snap.save();
                snap.translate(&origin);
                gtk::WidgetPaintable::new(Some(&c)).snapshot(snap, f64::from(w), f64::from(h));
                snap.restore();
            }
        }
    }
}

fn popover_origin(widget: &gtk::Widget, pop: &gtk::Popover) -> Option<gtk::graphene::Point> {
    let native = pop.native()?;
    let popup = native.surface()?.downcast::<gtk::gdk::Popup>().ok()?;
    let ((px, py), (wx, wy)) = (
        native.surface_transform(),
        widget.native()?.surface_transform(),
    );
    let (mut x, mut y) = (
        (f64::from(popup.position_x()) + px - wx) as f32,
        (f64::from(popup.position_y()) + py - wy) as f32,
    );
    if let (Some(a), Some(c)) = (
        popover_anchor(widget, pop),
        pop.first_child().and_then(|k| k.compute_bounds(pop)),
    ) {
        let tail = if pop.has_arrow() { POPOVER_TAIL } else { 0.0 };
        let (w, h) = (pop.width() as f32, pop.height() as f32);
        if y + h <= a.y() + 1.0 {
            y = a.y() - (c.y() + c.height() + tail);
        } else if y >= a.y() + a.height() - 1.0 {
            y = a.y() + a.height() - (c.y() - tail);
        } else if x + w <= a.x() + 1.0 {
            x = a.x() - (c.x() + c.width() + tail);
        } else if x >= a.x() + a.width() - 1.0 {
            x = a.x() + a.width() - (c.x() - tail);
        }
    }
    Some(gtk::graphene::Point::new(x, y))
}

fn popover_anchor(widget: &gtk::Widget, pop: &gtk::Popover) -> Option<gtk::graphene::Rect> {
    let parent = pop.parent()?;
    let (pointing, r) = pop.pointing_to();
    let (rx, ry, rw, rh) = if pointing {
        (
            r.x() as f32,
            r.y() as f32,
            r.width() as f32,
            r.height() as f32,
        )
    } else {
        (0.0, 0.0, parent.width() as f32, parent.height() as f32)
    };
    let o = parent.compute_point(widget, &gtk::graphene::Point::new(rx, ry))?;
    Some(gtk::graphene::Rect::new(o.x(), o.y(), rw, rh))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn sibling_binaries_next_to_the_executable_or_above_deps() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::fsutil::private_temp_dir("lemma-sibling-").unwrap();
        let deps = dir.join("deps");
        std::fs::create_dir_all(&deps).unwrap();
        let (tool, plain) = (dir.join("lemma-mcp"), dir.join("not-executable"));
        std::fs::write(&tool, "#!/bin/sh\n").unwrap();
        std::fs::write(&plain, "").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            sibling_of(&dir.join("lemma"), "lemma-mcp"),
            Some(tool.clone())
        );
        assert_eq!(
            sibling_of(&deps.join("gtk_test-1234"), "lemma-mcp"),
            Some(tool.clone())
        );
        let out = dir.join("build/lemma-app/0123abcd/out");
        std::fs::create_dir_all(&out).unwrap();
        let test = out.join("gtk_test-0123abcd");
        assert_eq!(
            (sibling_of(&test, "lemma-mcp"), cargo_profile_dir(&test)),
            (None, None)
        );
        std::fs::write(dir.join(".cargo-lock"), "").unwrap();
        assert_eq!(cargo_profile_dir(&test).as_deref(), Some(dir.as_path()));
        assert_eq!(sibling_of(&test, "lemma-mcp"), Some(tool));
        assert_eq!(sibling_of(&dir.join("lemma"), "not-executable"), None);
        assert_eq!(sibling_of(&dir.join("lemma"), "missing"), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
