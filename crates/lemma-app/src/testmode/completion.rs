//! `--demo completion`: shows completion popup after `\fr` in math.

use crate::editor::{Editor, completion};
use crate::window::WindowState;
use gtk::prelude::*;
use lemma_syntax::Context;
use std::rc::Rc;
use std::time::Duration;

const DEMO_TEX: &str = "\\documentclass{article}\n\\usepackage{amsmath,amssymb}\n\
\\newcommand{\\Z}{\\mathbb{Z}}\n\n\\begin{document}\n\\section{Fractions}\\label{sec:fractions}\n\n\
For integers $a, b \\in \\Z$ with $b \\neq 0$ the quotient is\n\\[\n  q = \\fr\n\\]\n\\end{document}\n";
const TIMEOUT: Duration = Duration::from_secs(15);

pub async fn run_demo(state: Rc<WindowState>) -> Result<(), String> {
    let ed = match state.active_editor() {
        Some(e) => e,
        None => {
            let dir = super::demo_dir("lemma-demo-completion-")?;
            let p = dir.join("fractions.tex");
            std::fs::write(&p, DEMO_TEX)
                .map_err(|e| format!("cannot write {}: {e}", p.display()))?;
            state.open_file(&p).await?
        }
    };
    if let Some(im) = ed.vim() {
        crate::editor::vim::feed_key(
            &im,
            ed.view(),
            gtk::gdk::Key::i,
            gtk::gdk::ModifierType::empty(),
        );
    }
    place_after_fr(&ed)?;
    ed.view().grab_focus();
    let buf = ed.buffer();
    let on_screen = super::wait_until(TIMEOUT, "the cursor on screen", || {
        state.window.queue_draw();
        let v = ed.view();
        let cur = v.iter_location(&buf.iter_at_mark(&buf.get_insert()));
        let vis = v.visible_rect();
        let ok =
            v.is_mapped() && cur.y() >= vis.y() && cur.y() + cur.height() <= vis.y() + vis.height();
        if !ok && v.height() > 0 {
            v.scroll_to_mark(&buf.get_insert(), 0.1, true, 0.0, 0.3);
        }
        ok
    })
    .await;
    if let Err(e) = on_screen {
        let (v, vis) = (ed.view(), ed.view().visible_rect());
        return Err(format!(
            "{e} (view {}x{}, mapped {}, visible area y {} height {})",
            v.width(),
            v.height(),
            v.is_mapped(),
            vis.y(),
            vis.height()
        ));
    }
    completion::refresh_project(&state);
    super::wait_until(TIMEOUT, "the project index", || {
        !completion::project_busy(&state)
    })
    .await
    .map_err(|e| format!("{e} ({})", completion::project_feed_state(&state)))?;
    let mut shown = false;
    for _ in 0..4 {
        if !completion::show(&state, &ed) {
            return Err("no proposals after \\fr".into());
        }
        shown = super::wait_until(Duration::from_secs(4), "the completion popup", || {
            state.window.queue_draw();
            completion::popup(&ed).is_some_and(|p| p.is_mapped() && p.width() > 0)
                && !completion::shown_items(&state, &ed).is_empty()
        })
        .await
        .is_ok();
        if shown {
            break;
        }
        state.window.present();
        ed.view().grab_focus();
    }
    if !shown {
        return Err("timed out waiting for the completion popup".into());
    }
    if let Some(p) = completion::popup(&ed) {
        super::wait_for_frames(&p, 1).await;
    }
    Ok(())
}

fn place_after_fr(ed: &Editor) -> Result<(), String> {
    let (doc, buf) = (ed.document(), ed.buffer());
    let text = doc.text();
    let existing = text.match_indices("\\fr").map(|(i, _)| i).find(|&i| {
        !text[i + 3..].starts_with(|c: char| c.is_ascii_alphabetic())
            && doc.context_at_byte(i).is_math()
    });
    if let Some(cur) = existing.and_then(|i| doc.iter_at_byte(i + 3)) {
        buf.place_cursor(&cur);
        return Ok(());
    }
    let (at, ins) = match first_math_position(&text, |o| doc.context_at_byte(o)) {
        Some(o) => (o, "\\fr "),
        None => (
            text.rfind("\\end{document}").unwrap_or(text.len()),
            "\\[\n  q = \\fr\n\\]\n",
        ),
    };
    let mut it = doc
        .iter_at_byte(at)
        .ok_or("the math position is not in the buffer")?;
    buf.insert(&mut it, ins);
    let fr = at + ins.find("\\fr").unwrap_or(0) + 3;
    buf.place_cursor(
        &doc.iter_at_byte(fr)
            .ok_or("the position after \\fr is not in the buffer")?,
    );
    Ok(())
}

fn first_math_position(text: &str, ctx: impl Fn(usize) -> Context) -> Option<usize> {
    let mut cands: Vec<usize> = ["$", "\\[", "\\("]
        .into_iter()
        .flat_map(|op| text.match_indices(op).map(move |(i, _)| i + op.len()))
        .collect();
    for (i, _) in text.match_indices("\\begin{") {
        if let Some(nl) = text[i..].find('\n') {
            cands.push(
                text[i + nl + 1..]
                    .find('\n')
                    .map_or(text.len(), |n| i + nl + 1 + n),
            );
        }
    }
    cands.sort_unstable();
    cands
        .into_iter()
        .filter(|&i| i <= text.len() && text.is_char_boundary(i))
        .find(|&i| ctx(i).is_math())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn math_positions() {
        let math = |r: &'static [(usize, usize)]| {
            move |i| {
                if r.iter().any(|&(a, b)| (a..b).contains(&i)) {
                    Context::Math {
                        display: false,
                        env: None,
                    }
                } else {
                    Context::Text
                }
            }
        };
        assert_eq!(first_math_position("a $x$", math(&[(3, 4)])), Some(3));
        assert_eq!(first_math_position("no math here", math(&[])), None);
        assert_eq!(
            first_math_position("t \\[ x \\] $y$", math(&[(4, 7), (11, 12)])),
            Some(4)
        );
    }
}
