//! Scripted review runs: `--apply-as-agent JSON` and `--demo review`.

use crate::{agent_edits, window::WindowState};
use gio::prelude::*;
use lemma_agent::EditorRequest;
use serde::Deserialize;
use std::path::PathBuf;
use std::rc::Rc;

pub use crate::agent::tools::reply_text;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(tag = "tool", rename_all = "snake_case", deny_unknown_fields)]
pub enum ScriptedCall {
    Edit {
        file_path: PathBuf,
        old_string: String,
        new_string: String,
        #[serde(default)]
        replace_all: bool,
    },
    Write {
        file_path: PathBuf,
        content: String,
    },
    ReadFile {
        file_path: PathBuf,
        #[serde(default)]
        offset: Option<u32>,
        #[serde(default)]
        limit: Option<u32>,
    },
}

impl From<ScriptedCall> for EditorRequest {
    fn from(c: ScriptedCall) -> Self {
        match c {
            ScriptedCall::Edit {
                file_path: path,
                old_string,
                new_string,
                replace_all,
            } => Self::Edit {
                path,
                old_string,
                new_string,
                replace_all,
            },
            ScriptedCall::Write {
                file_path: path,
                content,
            } => Self::Write { path, content },
            ScriptedCall::ReadFile {
                file_path: path,
                offset,
                limit,
            } => Self::ReadFile {
                path,
                offset,
                limit,
            },
        }
    }
}

pub fn parse_script(json: &str) -> Result<Vec<ScriptedCall>, String> {
    serde_json::from_str(json).map_err(|e| format!("invalid agent script: {e}"))
}

pub async fn run_apply_as_agent(state: Rc<WindowState>, json: PathBuf) -> Result<(), String> {
    let (bytes, _) = gio::File::for_path(&json)
        .load_contents_future()
        .await
        .map_err(|e| format!("cannot read {}: {}", json.display(), e.message()))?;
    let text =
        std::str::from_utf8(&bytes).map_err(|_| format!("{} is not UTF-8 text", json.display()))?;
    run_script(&state, parse_script(text)?).await
}

pub async fn run_script(state: &Rc<WindowState>, calls: Vec<ScriptedCall>) -> Result<(), String> {
    for (i, call) in calls.into_iter().enumerate() {
        let n = i as u64 + 1;
        let reply = agent_edits::apply(&state.workspace, n, call.into()).await;
        let text = reply_text(&reply);
        if reply.is_error {
            return Err(format!("call {n} failed: {text}"));
        }
        tracing::info!("agent call {n}:\n{text}");
    }
    let (tx, rx) = async_channel::bounded(1);
    glib::idle_add_local_full(glib::Priority::DEFAULT_IDLE, move || {
        let _ = tx.try_send(());
        glib::ControlFlow::Break
    });
    let _ = rx.recv().await;
    if let Some(r) = state.review.get() {
        r.refresh();
    }
    Ok(())
}

const DEMO_TEX: &str = "\\documentclass{article}\n\\usepackage{amsmath,amssymb}\n\\begin{document}\n\n\
\\section{Setup}\\label{sec:setup}\nLet $X$ be a scheme.\nEvery affine scheme is quasi-compact.\n\
This paragraph is obsolete.\nIt will be removed.\n\n\\section{Results}\n\\begin{theorem}\n  \
The functor $\\Gamma(X, -)$ is left exact.\n\\end{theorem}\n\n\\end{document}\n";

pub async fn run_demo(state: Rc<WindowState>) -> Result<(), String> {
    if !state.workspace.is_empty() {
        return Err("the review demo opens its own document; run it without FILE".into());
    }
    let path = super::demo_dir("lemma-review-demo-")?.join("demo.tex");
    let p2 = path.clone();
    gio::spawn_blocking(move || {
        if let Some(d) = p2.parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::write(&p2, DEMO_TEX)
    })
    .await
    .unwrap_or_else(|_| Err(std::io::Error::other("the write job panicked")))
    .map_err(|e| format!("cannot write the demo document: {e}"))?;
    state.open_file(&path).await?;
    let edit = |old: &str, new: &str| ScriptedCall::Edit {
        file_path: "demo.tex".into(),
        old_string: old.into(),
        new_string: new.into(),
        replace_all: false,
    };
    run_script(
        &state,
        vec![
            edit(
                "Let $X$ be a scheme.",
                "Let $X$ be a Noetherian scheme and $\\mathcal{F}$ a coherent sheaf on $X$.",
            ),
            edit(
                "\\section{Results}\n",
                "\\section{Results}\nWe keep the notation of Section~\\ref{sec:setup}.\n",
            ),
            edit("This paragraph is obsolete.\nIt will be removed.\n", ""),
            edit("is quasi-compact.", "is quasi-compact and quasi-separated."),
        ],
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_parse() {
        let calls = parse_script(
            r#"[{"tool":"edit","file_path":"a.tex","old_string":"x","new_string":"y"},
                {"tool":"write","file_path":"b.tex","content":"z\n"},
                {"tool":"read_file","file_path":"a.tex","limit":3}]"#,
        )
        .unwrap();
        assert_eq!(
            calls,
            vec![
                ScriptedCall::Edit {
                    file_path: "a.tex".into(),
                    old_string: "x".into(),
                    new_string: "y".into(),
                    replace_all: false
                },
                ScriptedCall::Write {
                    file_path: "b.tex".into(),
                    content: "z\n".into()
                },
                ScriptedCall::ReadFile {
                    file_path: "a.tex".into(),
                    offset: None,
                    limit: Some(3)
                },
            ]
        );
        for bad in [
            r#"[{"tool":"delete","file_path":"a.tex"}]"#,
            r#"[{"tool":"edit","file_path":"a.tex","old_string":"x"}]"#,
            r#"[{"tool":"write","file_path":"a","content":"","extra":1}]"#,
        ] {
            assert!(parse_script(bad).is_err());
        }
    }
}
