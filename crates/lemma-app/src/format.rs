//! Formatting with `latexindent`: "Format Document" and "Format Selection".

use crate::editor::{Editor, envtools};
use crate::ui::add_action;
use crate::{review_ui, weak_cb, window::WindowState};
use adw::prelude::*;
use lemma_core::{Origin, TextEdit};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

pub const TIMEOUT: Duration = Duration::from_secs(20);
pub const TURN_NAME: &str = "Format";
const ACTIONS: &[(&str, &str)] = &[
    ("format-document", "Format Document"),
    ("format-selection", "Format Selection"),
];
const NOT_FORMATTABLE: &str = "Formatting works in LaTeX and BibTeX documents";
const NOT_STARTED: &str = "did not start";

static OVERRIDE: Mutex<Option<(PathBuf, Duration)>> = Mutex::new(None);
thread_local! {
    static DETECTED: std::cell::RefCell<Vec<(glib::WeakRef<adw::ApplicationWindow>, bool)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

pub fn formattable(path: &Path) -> bool {
    crate::document::language_for(path)
        .is_some_and(|l| matches!(l.id().as_str(), "latex" | "bibtex"))
}

pub fn set_program(program: Option<(PathBuf, Duration)>) {
    *crate::fsutil::lock(&OVERRIDE) = program;
}

fn program() -> (PathBuf, Duration) {
    crate::fsutil::lock(&OVERRIDE)
        .clone()
        .unwrap_or_else(|| (PathBuf::from("latexindent"), TIMEOUT))
}

pub fn detection_done(state: &WindowState) -> Option<bool> {
    DETECTED.with_borrow(|d| {
        d.iter()
            .find(|(w, _)| w.upgrade().is_some_and(|w| w == state.window))
            .map(|(_, ok)| *ok)
    })
}

fn follow_active_tab(state: &WindowState) {
    let en = state
        .active_editor()
        .is_some_and(|e| formattable(e.document().path()));
    for &(name, _) in ACTIONS {
        if let Some(a) = state
            .window
            .lookup_action(name)
            .and_then(|a| a.downcast::<gio::SimpleAction>().ok())
        {
            a.set_enabled(en);
        }
    }
}

pub fn install(state: &Rc<WindowState>) {
    let (prog, timeout) = program();
    let weak = Rc::downgrade(state);
    glib::spawn_future_local(async move {
        let chk = gio::spawn_blocking(move || {
            run(
                &prog,
                &["--version"],
                "",
                timeout.min(Duration::from_secs(10)),
            )
        })
        .await
        .unwrap_or_else(|_| Err(format!("latexindent {NOT_STARTED}")));
        let ok = match chk {
            Ok(_) => true,
            Err(e) if e.contains(NOT_STARTED) => false,
            Err(e) => {
                tracing::info!("latexindent fails: {e}");
                true
            }
        };
        let Some(state) = weak.upgrade() else { return };
        DETECTED.with_borrow_mut(|d| {
            d.retain(|(w, _)| w.upgrade().is_some());
            d.push((state.window.downgrade(), ok));
        });
        if !ok {
            tracing::info!("latexindent is missing: Format Document is hidden");
            return;
        }
        for &(name, label) in ACTIONS {
            let sel = name == "format-selection";
            add_action(
                &state.window,
                name,
                weak_cb!(&state, |s| {
                    if let Some(ed) = s.active_editor() {
                        glib::spawn_future_local(async move {
                            if let Err(msg) = format_in(&s, &ed, sel).await {
                                s.toast(&msg);
                            }
                        });
                    }
                }),
            );
            crate::app::describe_action(
                &format!("win.{name}"),
                label,
                crate::app::ShortcutGroup::Editing,
                Some(NOT_FORMATTABLE),
            );
        }
        crate::app::set_default_accels(&state, &[("win.format-document", &["<Alt><Shift>f"])]);
        state
            .tab_view
            .connect_selected_page_notify(weak_cb!(&state, |s, _tv| follow_active_tab(&s)));
        follow_active_tab(&state);
    });
}

fn run(prog: &Path, args: &[&str], input: &str, timeout: Duration) -> Result<String, String> {
    let mut b = tempfile::Builder::new();
    b.prefix("lemma-latexindent-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        b.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let dir = b
        .tempdir()
        .map_err(|e| format!("cannot create a temporary directory: {e}"))?;
    let name = prog.display();
    let mut cmd = lemma_core::process::command(prog);
    cmd.args(args).current_dir(dir.path());
    let out =
        lemma_core::process::run_with_timeout(&mut cmd, Some(input.as_bytes()), timeout, None)
            .map_err(|e| format!("{name} {NOT_STARTED}: {e}"))?;
    if out.timed_out {
        return Err(format!("{name} took longer than {} s", timeout.as_secs()));
    }
    let st = out
        .status
        .ok_or_else(|| format!("{name} stopped unexpectedly"))?;
    if !st.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let first = err.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
        return Err(format!("{name} failed ({st}): {first}"));
    }
    String::from_utf8(out.stdout).map_err(|_| format!("{name} wrote text that is not UTF-8"))
}

pub fn run_latexindent(program: &Path, input: &str, timeout: Duration) -> Result<String, String> {
    run(program, &["-s", "--cruft=."], input, timeout)
}

pub fn line_edits(old: &str, new: &str, base: usize) -> Vec<TextEdit> {
    let diff = similar::TextDiff::from_lines(old, new);
    let old_l: Vec<&str> = old.split_inclusive('\n').collect();
    let new_l: Vec<&str> = new.split_inclusive('\n').collect();
    let off = |i: usize| old_l[..i].iter().map(|l| l.len()).sum::<usize>();
    let mut edits: Vec<TextEdit> = diff
        .ops()
        .iter()
        .filter(|op| op.tag() != similar::DiffTag::Equal)
        .map(|op| {
            let (o, n) = (op.old_range(), op.new_range());
            TextEdit {
                range: base + off(o.start)..base + off(o.end),
                text: new_l[n].concat(),
            }
        })
        .collect();
    edits.reverse();
    edits
}

fn common_indent(text: &str) -> &str {
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let Some(first) = lines.next() else { return "" };
    let mut ind = envtools::indent_of(first);
    for l in lines {
        let n = ind
            .bytes()
            .zip(l.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        ind = &ind[..n];
    }
    ind
}

fn dedent(text: &str, indent: &str) -> String {
    text.split_inclusive('\n')
        .map(|l| l.strip_prefix(indent).unwrap_or(l))
        .collect()
}

fn fit(input: &str, output: &str, selection: bool) -> String {
    let mut out = output.to_owned();
    match (input.ends_with('\n'), out.ends_with('\n')) {
        (false, true) => {
            out.pop();
        }
        (true, false) => out.push('\n'),
        _ => {}
    }
    let ind = if selection { common_indent(input) } else { "" };
    if ind.is_empty() {
        return out;
    }
    out.split_inclusive('\n')
        .map(|l| {
            if l.trim().is_empty() {
                l.to_owned()
            } else {
                format!("{ind}{l}")
            }
        })
        .collect()
}

pub async fn format_in(
    state: &Rc<WindowState>,
    editor: &Rc<Editor>,
    selection: bool,
) -> Result<(), String> {
    let doc = editor.document().clone();
    if !formattable(doc.path()) {
        return Err(NOT_FORMATTABLE.to_owned());
    }
    let (version, text) = (doc.version(), doc.text());
    let range = if selection {
        let (a, b) = editor
            .buffer()
            .selection_bounds()
            .ok_or("Select the lines to format first")?;
        let (a, b) = (doc.byte_offset(&a), doc.byte_offset(&b));
        let start = envtools::line_bounds(&text, a).start;
        let last = if b > a && text[..b].ends_with('\n') {
            b - 1
        } else {
            b
        };
        start..(envtools::line_bounds(&text, last).end + 1).min(text.len())
    } else {
        0..text.len()
    };
    let input = text[range.clone()].to_owned();
    let (prog, timeout) = program();
    let sent = if selection {
        dedent(&input, common_indent(&input))
    } else {
        input.clone()
    };
    let out = gio::spawn_blocking(move || run_latexindent(&prog, &sent, timeout))
        .await
        .map_err(|_| "latexindent stopped unexpectedly".to_owned())??;
    if out.trim().is_empty() && !input.trim().is_empty() {
        return Err("latexindent gave back no text; nothing was changed".to_owned());
    }
    if doc.version() != version {
        return Err("The text changed while latexindent ran; format again".to_owned());
    }
    let edits = line_edits(&input, &fit(&input, &out, selection), range.start);
    if edits.is_empty() {
        state.toast("Already formatted");
        return Ok(());
    }
    let (first, clean) = (edits.last().map_or(0, |e| e.range.start), !doc.is_dirty());
    review_ui::start_review(&doc, false);
    let turn = review_ui::begin_named_turn(state, TURN_NAME);
    review_ui::in_turn(&doc, turn, || {
        envtools::without_live_rename(|| doc.apply_edits(&edits, Origin::Agent { call: 0 }))
    })
    .map_err(|e| format!("Could not apply the formatting: {e}"))?;
    review_ui::recompute(&doc);
    review_ui::show_line(state, &doc, doc.line_index().line_of(first));
    if clean {
        doc.save()
            .await
            .map_err(|e| format!("Formatted, but saving {} failed: {e}", doc.display_name()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_edit_and_fit() {
        for (old, new) in [
            ("a\nb\nc\n", "a\nB\nc\n"),
            ("a\n  b\nc", "a\nb\nc\n"),
            ("", "x\n"),
            ("x\ny\n", ""),
            ("same\n", "same\n"),
            ("1\n2\n3\n4\n5\n", "1\n2a\n3\n5\n6\n"),
        ] {
            let edits = line_edits(old, new, 0);
            assert!(edits.windows(2).all(|w| w[1].range.end <= w[0].range.start));
            let mut s = old.to_owned();
            for e in &edits {
                s.replace_range(e.range.clone(), &e.text);
            }
            assert_eq!(s, new);
        }
        assert!(line_edits("same\n", "same\n", 0).is_empty());
        assert_eq!(line_edits("b\n", "c\n", 10)[0].range, 10..12);
        assert_eq!(fit("a", "a\n", false), "a");
        assert_eq!(fit("a\n", "a", false), "a\n");
        assert_eq!(fit("  x\n  y\n", "x\n\ny\n", true), "  x\n\n  y\n");
        assert_eq!(fit("  x\n    y\n", "x\n  z\n", true), "  x\n    z\n");
        assert_eq!(
            (
                common_indent("  a\n\n    b\n  c"),
                common_indent("\ta\n  b")
            ),
            ("  ", "")
        );
        assert_eq!(dedent("  a\n    b\nc\n", "  "), "a\n  b\nc\n");
        assert_eq!(fit("x\n", "x\n", true), "x\n");
    }

    #[cfg(unix)]
    #[test]
    fn running_and_private_tempdir() {
        let sh = Path::new("/bin/sh");
        assert_eq!(
            run(sh, &["-c", "tr a-z A-Z"], "abc\n", TIMEOUT).as_deref(),
            Ok("ABC\n")
        );
        assert!(
            run(sh, &["-c", "echo oops >&2; exit 3"], "", TIMEOUT)
                .unwrap_err()
                .contains("oops")
        );
        let t = std::time::Instant::now();
        assert!(
            run(sh, &["-c", "sleep 5"], "", Duration::from_millis(200))
                .unwrap_err()
                .contains("took longer")
        );
        assert!(t.elapsed() < Duration::from_secs(3));
        assert!(run(Path::new("/nonexistent/latexindent"), &[], "", TIMEOUT).is_err());

        let planted: Vec<_> = (0..64)
            .map(|n| {
                std::env::temp_dir().join(format!("lemma-latexindent-{}-{n:x}", std::process::id()))
            })
            .filter(|d| std::fs::create_dir(d).is_ok())
            .collect();
        for d in &planted {
            std::fs::write(d.join("planted"), "").unwrap();
        }
        let out = run(sh, &["-c", "ls -A; stat -c %a ."], "", TIMEOUT);
        for d in &planted {
            let _ = std::fs::remove_dir_all(d);
        }
        let out = out.unwrap();
        assert!(!out.contains("planted") && out.trim() == "700", "{out}");
    }
}
