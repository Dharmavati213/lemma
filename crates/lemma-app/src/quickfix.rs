//! Plain-English explanations and reviewable quick fixes for build errors.

use crate::{diagnostics_panel::Problem, document::DocRef, review_ui, window::WindowState};
use lemma_build::explain::{self, Explanation, FixHint};
use lemma_complete::{CompletionDb, Mode};
use lemma_core::{DiagSource, Origin, TextEdit};
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::LazyLock;

pub fn explanation(p: &Problem) -> Option<Explanation> {
    (p.source == DiagSource::Tex).then(|| explain::explain(&p.message, p.context.as_deref()))?
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proposal {
    pub label: String,
    pub description: String,
}

struct Plan {
    label: String,
    description: String,
    doc: DocRef,
    edits: Vec<TextEdit>,
}

fn mk(label: String, description: String, doc: DocRef, edits: Vec<TextEdit>) -> Option<Plan> {
    Some(Plan {
        label,
        description,
        doc,
        edits,
    })
}

pub fn proposal(
    st: &Rc<WindowState>,
    p: &Problem,
) -> impl Future<Output = Option<Proposal>> + use<> {
    let f = plan(st, p);
    async move {
        f.await.map(|x| Proposal {
            label: x.label,
            description: x.description,
        })
    }
}

pub fn apply(
    st: &Rc<WindowState>,
    p: &Problem,
) -> impl Future<Output = Result<(), String>> + use<> {
    let (st, prob) = (st.clone(), p.clone());
    async move {
        let p = plan(&st, &prob)
            .await
            .ok_or("This quick fix no longer applies to the text")?;
        let (doc, clean) = (p.doc.clone(), !p.doc.is_dirty());
        let first = p.edits.iter().map(|e| e.range.start).min().unwrap_or(0);
        review_ui::start_review(&doc, false);
        let turn = review_ui::begin_named_turn(&st, &format!("Fix: {}", p.label));
        let apply = || doc.apply_edits(&p.edits, Origin::Agent { call: 0 });
        review_ui::in_turn(&doc, turn, apply)
            .map_err(|e| format!("Could not apply the fix: {e}"))?;
        review_ui::recompute(&doc);
        review_ui::show_line(&st, &doc, doc.line_index().line_of(first));
        if clean {
            let nm = doc.display_name();
            doc.save()
                .await
                .map_err(|e| format!("Fixed, but saving {nm} failed: {e}"))?;
        }
        Ok(())
    }
}

fn plan(st: &Rc<WindowState>, p: &Problem) -> impl Future<Output = Option<Plan>> + use<> {
    let (st, prob) = (st.clone(), p.clone());
    async move {
        let (hint, line) = (explanation(&prob)?.fix?, prob.line?);
        let doc = st.workspace.get_or_load(&prob.path).await.ok()?;
        match hint {
            FixHint::WrapInMath => wrap_in_math(&st, &doc, line, &prob),
            FixHint::UndefinedCommand { name } => {
                let r = root_doc(&st, &doc).await;
                undef(&st, &doc, r.as_ref(), line, &name, false)
            }
            FixHint::UndefinedEnvironment { name } => {
                let r = root_doc(&st, &doc).await;
                undef(&st, &doc, r.as_ref(), line, &name, true)
            }
            FixHint::MismatchedEnd { begin, end } => {
                let (s, t) = line_text(&doc, line)?;
                let e = explain::fix_end_edit(&t, s, &begin, &end)?;
                let d = format!("Replaces \\end{{{end}}} by \\end{{{begin}}} on line {line}");
                mk(format!("Change to \\end{{{begin}}}"), d, doc, vec![e])
            }
            FixHint::FileNotFound { name } => file_not_found(&st, doc, line, &name).await,
            FixHint::MissingBeginDocument => {
                let e = doc.with_text(|t| explain::begin_document_edit(t, line))?;
                let d =
                    format!("Starts the document body before line {line}, where the text begins");
                mk("Insert \\begin{document}".into(), d, doc, vec![e])
            }
        }
    }
}

fn line_start(doc: &DocRef, line: u32) -> Option<usize> {
    let idx = doc.line_index();
    (line > 0 && line <= idx.line_count()).then(|| idx.line_start(line - 1))
}

fn line_text(doc: &DocRef, line: u32) -> Option<(usize, String)> {
    Some((line_start(doc, line)?, doc.line_text(line - 1)?))
}

async fn root_doc(st: &Rc<WindowState>, doc: &DocRef) -> Option<DocRef> {
    if let Some(r) = st.build.get().and_then(|b| b.root())
        && let Ok(r) = st.workspace.get_or_load(&r).await
    {
        return Some(r);
    }
    doc.with_text(|t| t.contains("\\documentclass"))
        .then(|| doc.clone())
}

fn project_tables(st: &WindowState, root: Option<&DocRef>) -> CompletionDb {
    let mut db = CompletionDb::empty();
    let mut pkgs = vec!["latex-document".into(), "latex-dev".into()];
    pkgs.extend(st.workspace.index.borrow().packages());
    if let Some(root) = root {
        root.with_text(|t| {
            pkgs.extend(lemma_syntax::index_file(t).packages);
            if let Some(c) = lemma_complete::document_class(t) {
                pkgs.push(format!("class-{c}"));
            }
        });
    }
    db.load_packages(&pkgs);
    db
}

const PREF_STR: &str = "amsmath amssymb amsthm mathtools graphicx xcolor hyperref booktabs tikz tikz-cd geometry enumitem siunitx";
const ALIAS_STR: &str =
    "amsfonts:amssymb amsopn:amsmath amstext:amsmath amsbsy:amsmath tikzlibrarycd:tikz-cd";
const IMG_EXTS: &str = "pdf png jpg jpeg eps svg";

static BUILTIN: LazyLock<CompletionDb> = LazyLock::new(CompletionDb::builtin);
type PkgMaps = (
    HashMap<&'static str, &'static str>,
    HashMap<&'static str, &'static str>,
);
static ALL_PKGS: LazyLock<PkgMaps> = LazyLock::new(|| {
    let (mut cmds, mut envs) = (HashMap::new(), HashMap::new());
    let mut db = CompletionDb::empty();
    let mut fill = |db: &CompletionDb| {
        for c in db.commands() {
            if let Some(p) = loadable(c.package) {
                cmds.entry(c.name).or_insert(p);
            }
        }
        for e in db.environments() {
            if let Some(p) = loadable(e.package) {
                envs.entry(e.name).or_insert(p);
            }
        }
    };
    let pref: Vec<_> = PREF_STR.split(' ').map(str::to_owned).collect();
    db.load_packages(&pref);
    fill(&db);
    let rest: Vec<_> = CompletionDb::available_packages()
        .into_iter()
        .map(str::to_owned)
        .collect();
    db.load_packages(&rest);
    fill(&db);
    envs.entry("proof").or_insert("amsthm");
    for &(c, p) in explain::COMMAND_PACKAGES {
        cmds.entry(c).or_insert(p);
    }
    for &(e, p) in explain::ENVIRONMENT_PACKAGES {
        envs.entry(e).or_insert(p);
    }
    (cmds, envs)
});

fn loadable(pkg: &'static str) -> Option<&'static str> {
    if pkg.is_empty() || pkg.starts_with("latex-") || pkg.starts_with("class-") {
        return None;
    }
    let a = ALIAS_STR
        .split(' ')
        .filter_map(|p| p.split_once(':'))
        .find(|(k, _)| *k == pkg);
    Some(a.map_or(pkg, |(_, v)| v))
}

fn package_for(name: &str, env: bool) -> Option<&'static str> {
    (if env { &ALL_PKGS.1 } else { &ALL_PKGS.0 })
        .get(name)
        .copied()
}

fn wrap_in_math(st: &WindowState, doc: &DocRef, line: u32, prob: &Problem) -> Option<Plan> {
    let (ctx, (start, text)) = (prob.context.as_deref()?, line_text(doc, line)?);
    let mut db = BUILTIN.clone();
    db.load_packages(&st.workspace.index.borrow().packages());
    let is_m = |n: &str| db.command(n).is_some_and(|c| c.mode == Mode::MathOnly);
    let edits = explain::wrap_in_math_edit(&text, start, ctx, &is_m)?;
    let run = &text[edits[1].range.start - start..edits[0].range.start - start];
    let shown = if run.chars().count() <= 24 {
        run.to_owned()
    } else {
        format!("{}…", run.chars().take(23).collect::<String>())
    };
    let d = format!("Makes {run} a formula on line {line}");
    mk(format!("Put {shown} in $…$"), d, doc.clone(), edits)
}

fn undef(
    st: &WindowState,
    doc: &DocRef,
    root: Option<&DocRef>,
    line: u32,
    name: &str,
    env: bool,
) -> Option<Plan> {
    let tables = project_tables(st, root);
    let mut user = vec![];
    for f in st.workspace.index.borrow().files.values() {
        for m in f.macros.iter().filter(|m| m.is_env == env) {
            user.push(m.name.clone());
        }
    }
    let has = if env {
        tables.environment(name).is_some()
    } else {
        tables.command(name).is_some()
    };
    if has || user.iter().any(|m| m == name) {
        return None;
    }
    if env
        && let Some(r) = root
        && !name.ends_with('*')
        && explain::THEOREM_NAMES.iter().any(|(n, _)| *n == name)
    {
        let thms = st.workspace.index.borrow().theorem_names();
        let sh = ["theorem", "thm"]
            .iter()
            .find(|t| thms.iter().any(|s| s == *t))
            .map(|&t| t.to_owned())
            .or_else(|| thms.first().cloned());
        if let Some(edit) = r.with_text(|t| explain::newtheorem_edit(t, name, sh.as_deref())) {
            let ctr = sh.map_or_else(String::new, |s| format!("[{s}]"));
            let d = format!(
                "Adds \\newtheorem{{{name}}}{ctr}{{…}} to the preamble of {}",
                r.display_name()
            );
            return mk(
                format!("Declare \\newtheorem{{{name}}}"),
                d,
                r.clone(),
                vec![edit],
            );
        }
    }
    if let (Some(pkg), Some(r)) = (package_for(name, env), root)
        && let Some(edit) = r.with_text(|t| explain::usepackage_edit(t, pkg))
    {
        let what = if env {
            format!("The environment {name}")
        } else {
            format!("\\{name}")
        };
        let d = format!(
            "{what} comes from the package {pkg}: loads it in {}",
            r.display_name()
        );
        return mk(
            format!("Add \\usepackage{{{pkg}}}"),
            d,
            r.clone(),
            vec![edit],
        );
    }
    if env {
        let known = user
            .iter()
            .map(String::as_str)
            .chain(tables.environments().map(|e| e.name));
        let best = explain::closest(name, known)?.to_owned();
        let s = line_start(doc, line)?;
        let edits = doc.with_text(|t| explain::rename_environment_edits(t, s, name, &best))?;
        let d = format!("Renames the environment {name} to {best} (\\begin and \\end)");
        return mk(format!("Use “{best}”"), d, doc.clone(), edits);
    }
    let known = user
        .iter()
        .map(String::as_str)
        .chain(tables.commands().map(|c| c.name))
        .filter(|c| c.chars().all(|ch| ch.is_ascii_alphabetic()));
    let best = explain::closest(name, known)?.to_owned();
    let (start, text) = line_text(doc, line)?;
    let edits = explain::replace_command_edits(&text, start, name, &best);
    if edits.is_empty() {
        return None;
    }
    let d = format!("Replaces \\{name} by \\{best} on line {line}");
    mk(format!("Use \\{best}"), d, doc.clone(), edits)
}

async fn file_not_found(st: &Rc<WindowState>, doc: DocRef, line: u32, req: &str) -> Option<Plan> {
    let (_, text) = line_text(&doc, line)?;
    let (_, written) = explain::file_argument(&text, 0, req)?;
    let broot = st.build.get().and_then(|b| b.root());
    let base = broot
        .as_deref()
        .and_then(Path::parent)
        .or_else(|| doc.path().parent())?
        .to_path_buf();
    let wanted = PathBuf::from(written.as_str());
    let stem = wanted.file_stem()?.to_str()?.to_owned();
    let ext = wanted
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let gfx = text.contains("\\includegraphics");
    let dir = base.join(wanted.parent().unwrap_or(Path::new("")));
    let names = gio::spawn_blocking(move || {
        let mut out = vec![];
        for e in std::fs::read_dir(&dir).ok().into_iter().flatten().flatten() {
            if e.file_type().is_ok_and(|t| t.is_file())
                && let Ok(n) = e.file_name().into_string()
            {
                out.push(n);
            }
        }
        out
    })
    .await
    .ok()?;
    let mut cands = vec![];
    for n in names {
        let e = Path::new(&n)
            .extension()
            .and_then(|x| x.to_str())
            .map(str::to_ascii_lowercase);
        let ok = match (&ext, gfx) {
            (Some(w), _) => e.as_deref() == Some(w.as_str()),
            (None, true) => e.is_some_and(|x| IMG_EXTS.split(' ').any(|i| i == x)),
            (None, false) => e.as_deref() == Some("tex"),
        };
        if ok && let Some(s) = Path::new(&n).file_stem().and_then(|s| s.to_str()) {
            cands.push((s.to_owned(), n));
        }
    }
    let best = explain::closest(&stem, cands.iter().map(|(s, _)| s.as_str()))?;
    let (_, file) = cands.iter().find(|(s, _)| s == best)?;
    let found = sibling_name(&written, file);
    let repl = explain::replacement_name(&written, &found);
    let (start, text) = line_text(&doc, line)?;
    let (range, _) = explain::file_argument(&text, start, req)?;
    let d = format!("{written} does not exist; {found} does");
    mk(
        format!("Use {repl}"),
        d,
        doc,
        vec![TextEdit { range, text: repl }],
    )
}

fn sibling_name(written: &str, file: &str) -> String {
    written
        .rfind('/')
        .map_or_else(|| file.into(), |i| format!("{}{file}", &written[..=i]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sibling_and_package_lookups() {
        for p in "plot:plots.pdf:plots.pdf figs/plot.png:plot2.png:figs/plot2.png ./a/b/plot:plots.pdf:./a/b/plots.pdf ../figs/plot:plot.pdf:../figs/plot.pdf".split(' ') {
            let mut it = p.split(':');
            assert_eq!(sibling_name(it.next().unwrap(), it.next().unwrap()), it.next().unwrap());
        }
        for (n, env, exp) in [
            ("mathbb", false, Some("amssymb")),
            ("SI", false, Some("siunitx")),
            ("bm", false, Some("bm")),
            ("tikzcd", true, Some("tikz-cd")),
            ("proof", true, Some("amsthm")),
            ("wrapfigure", true, Some("wrapfig")),
            ("definitelyNotACommandXyz", false, None),
        ] {
            assert_eq!(package_for(n, env), exp);
        }
    }
}
