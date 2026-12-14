//! Quick open (`win.quick-open`, Ctrl+P), Go to Line (`:line`), Go to Symbol (`@symbol`),
//! and Go to Label (`#label`), built on [`crate::palette::Picker`].

use crate::app::{self, ShortcutGroup};
use crate::cli::parse_positive_u32;
use crate::document::DocRef;
use crate::editor::goto::{self, GotoTarget};
use crate::labels::scan::{LabelNamer, detex};
use crate::palette::{
    Picker, PickerRow, PickerSpec, Ranked, char_positions, matcher, merge_secondary,
};
use crate::ui::add_action;
use crate::weak_cb;
use crate::window::WindowState;
use adw::prelude::*;
use lemma_config::ConfigValue;
use lemma_syntax::{FileIndex, Label, ProjectIndex};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

pub const MAX_WALK_FILES: usize = 20_000;
pub const MAX_WALK_DIRS: usize = 2_000;
pub const MAX_ROWS: usize = 200;
const NAME_BONUS: i32 = 6;
const TAB_BONUS: i32 = 8;
const INDEX_BONUS: i32 = 4;
const META_PENALTY: i32 = 4;
const KIND: &str = "quick-open";

macro_rules! structs {
    ($($(#[$m:meta])* $vis:vis struct $n:ident { $($fv:vis $f:ident: $t:ty),* $(,)? })*) => {
        $($(#[$m])* $vis struct $n { $($fv $f: $t),* })*
    };
}
macro_rules! one_liners {
    ($($(#[$m:meta])* $vis:vis fn $name:ident($($arg:tt)*) $(-> $ret:ty)? { $($body:tt)* })*) => {
        $($(#[$m])* $vis fn $name($($arg)*) $(-> $ret)? { $($body)* })*
    };
}
macro_rules! body {
    ($($t:tt)*) => {{ $($t)* }};
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    Tab,
    Index,
    Walk,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Query<'a> {
    Files(&'a str),
    Line {
        file: Option<&'a str>,
        line: u32,
        column: Option<u32>,
    },
    LineHint,
    Symbol(&'a str),
    Label(&'a str),
}

structs! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct FileCandidate { pub path: PathBuf, pub display: String, pub source: Source, pub dirty: bool }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct SymbolCandidate { pub path: PathBuf, pub display: String, pub line: u32, pub title: String, pub label: Option<String>, pub kind: String }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct LabelCandidate { pub path: PathBuf, pub display: String, pub line: u32, pub name: String, pub detail: String, pub badge: String }
}

one_liners! {
    fn display_path(path: &Path, root: &Path, home: Option<&Path>) -> String {
        if let Ok(rel) = path.strip_prefix(root) { return rel.to_string_lossy().into_owned(); }
        match home {
            Some(h) => match path.strip_prefix(h) { Ok(r) if r.as_os_str().is_empty() => "~".into(), Ok(r) => format!("~/{}", r.to_string_lossy()), Err(_) => path.to_string_lossy().into_owned() },
            None => crate::fsutil::tilde_path(path),
        }
    }
    fn home_dir(state: &WindowState) -> Option<PathBuf> { state.paths.as_ref().map(|p| p.home.clone()) }
    fn listed(path: &Path) -> bool { crate::workspace::is_source_file(path) || path.file_name().is_some_and(|n| n == "latexmkrc") }
    pub fn walk_files(root: &Path, skip: &[PathBuf]) -> Vec<PathBuf> { crate::workspace::walk_project(root, skip, MAX_WALK_FILES, MAX_WALK_DIRS).files.into_iter().filter(|p| listed(p)).collect() }
    fn file_name(display: &str) -> &str { display.rsplit(std::path::is_separator).next().unwrap_or(display) }
    fn file_rows(files: &[FileCandidate], query: &str) -> Vec<PickerRow> { rank_files(files, query).into_iter().take(MAX_ROWS).map(|r| file_row(&files[r.index], &r.positions)).collect() }
    fn line_and_column(s: &str) -> Option<(u32, Option<u32>)> {
        let s = s.strip_suffix(':').unwrap_or(s);
        match s.split_once(':') { Some((l, c)) => Some((parse_positive_u32(l)?, Some(parse_positive_u32(c)?))), None => Some((parse_positive_u32(s)?, None)) }
    }
    pub fn line_key(path: &Path, line: u32, column: Option<u32>) -> String { format!("line:{line}:{}:{}", column.unwrap_or(0), path.to_string_lossy()) }
    fn real_path(files: &[FileCandidate], shown: &Path) -> PathBuf {
        let text = shown.to_string_lossy();
        if text.contains(char::REPLACEMENT_CHARACTER) && let Some(f) = files.iter().find(|f| f.path.to_string_lossy() == text) { return f.path.clone(); }
        shown.to_path_buf()
    }
    fn line_target(key: &str) -> Option<GotoTarget> {
        let mut p = key.strip_prefix("line:")?.splitn(3, ':');
        let (line, column): (u32, u32) = (p.next()?.parse().ok()?, p.next()?.parse().ok()?);
        Some(GotoTarget::LineColumn { path: PathBuf::from(p.next()?), line: line.saturating_sub(1), column: column.checked_sub(1) })
    }
    fn line_count(doc: &DocRef) -> u32 { goto::last_line(doc) + 1 }
    fn line_label(line: u32, col: Option<u32>) -> String { match col { Some(c) => format!("Line {line}, column {c}"), None => format!("Line {line}") } }
    fn lines_subtitle(display: &str, lines: u32) -> String { format!("{display}, {lines} {}", if lines == 1 { "line" } else { "lines" }) }
    fn hint_row(title: &str, subtitle: String) -> PickerRow { PickerRow { title: title.to_owned(), subtitle, enabled: false, ..PickerRow::default() } }
    fn format_titled_symbol(kind: &str, num: Option<&str>, title: &str) -> String {
        match (num, title.is_empty()) { (Some(n), false) => format!("{kind} {n} ({title})"), (Some(n), true) => format!("{kind} {n}"), (None, false) => format!("{kind} ({title})"), (None, true) => kind.to_owned() }
    }
    fn aux_number(index: &ProjectIndex, label: Option<&Label>) -> Option<String> {
        let clean = detex(&index.aux.labels.get(&label?.name)?.0).trim().to_owned();
        (!clean.is_empty()).then_some(clean)
    }
    pub fn project_symbols(index: &ProjectIndex, root: &Path, home: Option<&Path>) -> Vec<SymbolCandidate> {
        let (namer, mut out) = (LabelNamer::new(index), Vec::new());
        for p in index_order(index) { if let Some(f) = index.files.get(&p) { out.extend(file_symbols(index, &namer, &p, &display_path(&p, root, home), f)); } }
        out
    }
    pub fn rank_symbols(symbols: &[SymbolCandidate], query: &str) -> Vec<Ranked> {
        rank_with_meta(symbols, query, |s| &s.title, |s| format!("{} {} {} {}", s.title, s.label.as_deref().unwrap_or(""), s.kind, s.display))
    }
    pub fn rank_labels(labels: &[LabelCandidate], query: &str) -> Vec<Ranked> {
        rank_with_meta(labels, query, |l| &l.name, |l| format!("{} {} {}", l.name, l.detail, l.display))
    }
    fn symbol_rows(symbols: &[SymbolCandidate], query: &str) -> Vec<PickerRow> {
        rank_symbols(symbols, query).into_iter().take(MAX_ROWS).map(|r| {
            let s = &symbols[r.index];
            PickerRow { key: line_key(&s.path, s.line + 1, None), title: s.title.clone(), title_positions: r.positions, subtitle: format!("{}:{}", s.display, s.line + 1), badge: s.label.clone().or_else(|| Some(s.kind.clone())), enabled: true, ..PickerRow::default() }
        }).collect()
    }
    fn label_rows(labels: &[LabelCandidate], query: &str) -> Vec<PickerRow> {
        rank_labels(labels, query).into_iter().take(MAX_ROWS).map(|r| {
            let l = &labels[r.index];
            PickerRow { key: line_key(&l.path, l.line + 1, None), title: l.name.clone(), title_positions: r.positions, subtitle: format!("{} · {}:{}", l.detail, l.display, l.line + 1), badge: Some(l.badge.clone()), enabled: true, ..PickerRow::default() }
        }).collect()
    }
    fn show_prefixed(state: &Rc<WindowState>, prefix: &str) { show(state); if let Some(p) = Picker::current(state).filter(|p| p.kind == KIND) { p.type_query(prefix); } }
    pub fn show_goto_line(state: &Rc<WindowState>) { show_prefixed(state, ":"); }
    pub fn show_goto_symbol(state: &Rc<WindowState>) { show_prefixed(state, "@"); }
    pub fn is_open(state: &WindowState) -> bool { Picker::current(state).is_some_and(|p| p.kind == KIND) }
}

/// Open tabs (active tab last) followed by project-index files.
pub fn candidates(state: &WindowState) -> Vec<FileCandidate> {
    body! {
        let (root, home) = (state.workspace.root().path().to_path_buf(), home_dir(state));
        let (mut seen, mut out) = (HashSet::new(), Vec::new());
        let active = state.active_editor().map(|e| e.document().path().to_path_buf());
        let editors = state.editors();
        let mut tabs: Vec<(PathBuf, bool)> = (0..state.tab_view.n_pages()).filter_map(|i| {
            let child = state.tab_view.nth_page(i).child();
            let ed = editors.iter().find(|e| e.widget().upcast_ref::<gtk::Widget>() == &child)?;
            Some((ed.document().path().to_path_buf(), ed.document().is_dirty()))
        }).collect();
        tabs.sort_by_key(|(p, _)| Some(p) == active.as_ref());
        let mut push = |path: PathBuf, source, dirty| if seen.insert(path.clone()) {
            let display = display_path(&path, &root, home.as_deref());
            out.push(FileCandidate { path, display, source, dirty });
        };
        for (p, dirty) in tabs { push(p, Source::Tab, dirty); }
        for p in index_order(&state.workspace.index.borrow()) { push(p, Source::Index, false); }
        out
    }
}

fn index_order(index: &ProjectIndex) -> Vec<PathBuf> {
    body! {
        let (mut out, mut seen) = (Vec::new(), HashSet::new());
        let mut push = |p: &Path| if seen.insert(p.to_path_buf()) { out.push(p.to_path_buf()); };
        for (root, file) in &index.files {
            if file.has_documentclass { for p in index.project_files(root) { if index.files.contains_key(&p) { push(&p); } } }
        }
        let mut rest: Vec<&PathBuf> = index.files.keys().collect();
        rest.sort_by(|a, b| a.components().count().cmp(&b.components().count()).then_with(|| a.cmp(b)));
        for p in rest { push(p); }
        for p in index.bibs.keys() { push(p); }
        out
    }
}

pub fn rank_files(files: &[FileCandidate], query: &str) -> Vec<Ranked> {
    body! {
        let Some(mut m) = matcher(query) else {
            return (0..files.len()).map(|index| Ranked { index, score: 0, positions: Vec::new() }).collect();
        };
        let paths: Vec<&str> = files.iter().map(|f| f.display.as_str()).collect();
        let names: Vec<&str> = files.iter().map(|f| file_name(&f.display)).collect();
        let mut best: Vec<Option<Ranked>> = vec![None; files.len()];
        for hit in m.match_list_indices(&paths) {
            let i = hit.index as usize;
            best[i] = Some(Ranked { index: i, score: i32::from(hit.score), positions: char_positions(paths[i], &hit.indices) });
        }
        for hit in m.match_list_indices(&names) {
            let (i, score) = (hit.index as usize, i32::from(hit.score) + NAME_BONUS);
            if best[i].as_ref().is_none_or(|b| b.score < score) {
                let off = paths[i].len() - names[i].len();
                best[i] = Some(Ranked { index: i, score, positions: char_positions(names[i], &hit.indices).into_iter().map(|p| p + off).collect() });
            }
        }
        let mut out: Vec<Ranked> = best.into_iter().flatten().map(|mut r| {
            r.score += match files[r.index].source { Source::Tab => TAB_BONUS, Source::Index => INDEX_BONUS, Source::Walk => 0 };
            r
        }).collect();
        out.sort_by(|a, b| b.score.cmp(&a.score).then(files[a.index].display.len().cmp(&files[b.index].display.len())).then(a.index.cmp(&b.index)));
        out
    }
}

fn file_row(file: &FileCandidate, positions: &[usize]) -> PickerRow {
    body! {
        let name = file_name(&file.display);
        let dir_len = file.display.len() - name.len();
        let dir = file.display[..dir_len].trim_end_matches(std::path::is_separator);
        let (dir_pos, name_pos): (Vec<usize>, Vec<usize>) = positions.iter().partition(|&&p| p < dir_len);
        PickerRow {
            key: file.path.to_string_lossy().into_owned(), title: name.to_owned(),
            title_positions: name_pos.into_iter().map(|p| p - dir_len).collect(),
            subtitle: dir.to_owned(), subtitle_positions: dir_pos.into_iter().filter(|&p| p < dir.len()).collect(),
            accel: String::new(), badge: (file.source == Source::Tab).then(|| if file.dirty { "Unsaved" } else { "Open" }.to_owned()),
            checked: false, enabled: true,
        }
    }
}

pub fn parse_query(query: &str) -> Query<'_> {
    body! {
        let q = query.trim();
        if let Some(r) = q.strip_prefix('@') { return Query::Symbol(r.trim_start()); }
        if let Some(r) = q.strip_prefix('#') { return Query::Label(r.trim_start()); }
        if let Some(r) = q.strip_prefix(':') {
            return match line_and_column(r.trim_start()) { Some((line, column)) => Query::Line { file: None, line, column }, None => Query::LineHint };
        }
        let body = q.strip_suffix(':').unwrap_or(q);
        if let Some((head, last)) = body.rsplit_once(':') && let Some(last) = parse_positive_u32(last) {
            let (file, line, column) = match head.rsplit_once(':').and_then(|(f, l)| if f.is_empty() { None } else { parse_positive_u32(l).map(|l| (f, l)) }) {
                Some((f, l)) => (f, l, Some(last)), None => (head, last, None),
            };
            let file = file.strip_prefix("./").or_else(|| file.strip_prefix(".\\")).unwrap_or(file);
            if !file.trim().is_empty() { return Query::Line { file: Some(file), line, column }; }
        }
        Query::Files(body)
    }
}

fn active_line_rows(state: &WindowState, line: Option<(u32, Option<u32>)>) -> Vec<PickerRow> {
    body! {
        let Some(ed) = state.active_editor() else {
            return vec![hint_row("No document is open", "Type a file name before the line number, as in main.tex:12".to_owned())];
        };
        let doc = ed.document();
        let display = display_path(doc.path(), state.workspace.root().path(), home_dir(state).as_deref());
        let lines = line_count(doc);
        let subtitle = lines_subtitle(&display, lines);
        let Some((line, column)) = line else { return vec![hint_row("Type a line number", subtitle)]; };
        let line = line.min(lines);
        vec![PickerRow { key: line_key(doc.path(), line, column), title: format!("Go to {}", line_label(line, column).to_lowercase()), subtitle, enabled: true, ..PickerRow::default() }]
    }
}

fn file_line_rows(
    state: &WindowState,
    files: &[FileCandidate],
    file: &str,
    line: u32,
    column: Option<u32>,
) -> Vec<PickerRow> {
    body! {
        let mut ranked = rank_files(files, file);
        let named = state.workspace.root().path().join(file);
        if let Some(exact) = files.iter().position(|f| f.path == named || f.display == file) {
            let first = ranked.iter().position(|r| r.index == exact).map_or(Ranked { index: exact, score: 0, positions: Vec::new() }, |at| ranked.remove(at));
            ranked.insert(0, first);
        }
        let docs: HashMap<PathBuf, DocRef> = state.workspace.documents().into_iter().map(|d| (d.path().to_path_buf(), d)).collect();
        ranked.into_iter().take(MAX_ROWS).map(|r| {
            let c = &files[r.index];
            let l = docs.get(&c.path).map_or(line, |d| line.min(line_count(d)));
            PickerRow { key: line_key(&c.path, l, column), badge: Some(line_label(l, column)), ..file_row(c, &r.positions) }
        }).collect()
    }
}

fn find_env_label<'a>(file: &'a FileIndex, begin: u32, end: u32, env: &str) -> Option<&'a Label> {
    file.labels
        .iter()
        .find(|l| l.line >= begin && l.line <= end && l.env.as_deref() == Some(env))
}

fn file_symbols(
    index: &ProjectIndex,
    namer: &LabelNamer<'_>,
    path: &Path,
    display: &str,
    file: &FileIndex,
) -> Vec<SymbolCandidate> {
    body! {
        const HEADINGS: [&str; 7] = ["Part", "Chapter", "Section", "Subsection", "Subsubsection", "Paragraph", "Subparagraph"];
        let mut out = Vec::new();
        let mut push = |line, title, label: Option<&Label>, kind: String| {
            out.push(SymbolCandidate { path: path.to_path_buf(), display: display.to_owned(), line, title, label: label.map(|l| l.name.clone()), kind });
        };
        for (idx, item) in file.outline.iter().enumerate() {
            let clean = detex(&item.title).trim().to_owned();
            if item.level < 7 {
                let next_h = file.outline[idx + 1..].iter().find(|o| o.level < 7).map_or(u32::MAX, |o| o.line);
                let label = file.labels.iter().find(|l| l.env.is_none() && l.line >= item.line && l.line < next_h);
                let kind = HEADINGS[usize::from(item.level).min(6)];
                let title = match (aux_number(index, label).as_deref(), clean.is_empty()) {
                    (Some(n), false) => format!("{n} {clean}"), (Some(n), true) => format!("{kind} {n}"),
                    (None, false) => clean, (None, true) => kind.to_owned(),
                };
                push(item.line, title, label, kind.to_owned());
            } else {
                let env = item.env.as_deref().unwrap_or("theorem");
                let end = file.envs.iter().find(|e| e.begin_line == item.line && e.name == env).and_then(|e| e.end_line).unwrap_or(u32::MAX);
                let label = find_env_label(file, item.line, end, env);
                let kind = match label {
                    Some(l) => namer.kind(file, l).0,
                    None => namer.kind(file, &Label { name: String::new(), line: item.line, env: Some(env.to_owned()), title: None }).0,
                };
                let title = format_titled_symbol(&kind, aux_number(index, label).as_deref(), &clean);
                push(item.line, title, label, kind);
            }
        }
        for env in &file.envs {
            let kind = match env.name.strip_suffix('*').unwrap_or(&env.name) {
                "figure" | "wrapfigure" | "SCfigure" => "Figure", "table" | "wraptable" | "longtable" => "Table",
                "algorithm" => "Algorithm", "listing" | "lstlisting" => "Listing", _ => continue,
            };
            let label = find_env_label(file, env.begin_line, env.end_line.unwrap_or(u32::MAX), &env.name);
            let clean = env.caption.as_deref().map(|c| detex(c).trim().to_owned()).unwrap_or_default();
            push(env.begin_line, format_titled_symbol(kind, aux_number(index, label).as_deref(), &clean), label, kind.to_owned());
        }
        for label in &file.labels {
            let info = namer.info(file, label);
            if info.equation { push(label.line, info.title(), Some(label), info.kind); }
        }
        out.sort_by_key(|s| s.line);
        out
    }
}

pub fn project_labels(
    index: &ProjectIndex,
    root: &Path,
    home: Option<&Path>,
) -> Vec<LabelCandidate> {
    body! {
        let (namer, mut out) = (LabelNamer::new(index), Vec::new());
        for path in index_order(index) {
            let Some(file) = index.files.get(&path) else { continue };
            let display = display_path(&path, root, home);
            for label in &file.labels {
                let info = namer.info(file, label);
                let clean = label.title.as_deref().map(|t| detex(t).trim().to_owned()).unwrap_or_default();
                let detail = if !clean.is_empty() && !info.equation { format!("{} ({clean})", info.title()) } else { info.title() };
                let badge = info.annotation().unwrap_or_else(|| info.kind.clone());
                out.push(LabelCandidate { path: path.clone(), display: display.clone(), line: label.line, name: label.name.clone(), detail, badge });
            }
        }
        out
    }
}

fn rank_with_meta<T>(
    items: &[T],
    query: &str,
    primary: impl Fn(&T) -> &str,
    meta: impl Fn(&T) -> String,
) -> Vec<Ranked> {
    body! {
        let Some(mut m) = matcher(query) else {
            return (0..items.len()).map(|index| Ranked { index, score: 0, positions: Vec::new() }).collect();
        };
        let (prims, haystacks): (Vec<&str>, Vec<String>) = (items.iter().map(&primary).collect(), items.iter().map(meta).collect());
        let mut best: Vec<Option<Ranked>> = vec![None; items.len()];
        for hit in m.match_list_indices(&prims) {
            let i = hit.index as usize;
            best[i] = Some(Ranked { index: i, score: i32::from(hit.score), positions: char_positions(prims[i], &hit.indices) });
        }
        merge_secondary(&mut best, &mut m, &haystacks, META_PENALTY, |_| true);
        let mut out: Vec<Ranked> = best.into_iter().flatten().collect();
        out.sort_by(|a, b| b.score.cmp(&a.score).then(primary(&items[a.index]).len().cmp(&primary(&items[b.index]).len())).then(a.index.cmp(&b.index)));
        out
    }
}

fn rows(
    state: &WindowState,
    files: &[FileCandidate],
    syms: &RefCell<Option<Vec<SymbolCandidate>>>,
    lbls: &RefCell<Option<Vec<LabelCandidate>>>,
    query: &str,
) -> Vec<PickerRow> {
    body! {
        match parse_query(query) {
            Query::Files(t) => file_rows(files, t),
            Query::LineHint => active_line_rows(state, None),
            Query::Line { file: None, line, column } => active_line_rows(state, Some((line, column))),
            Query::Line { file: Some(f), line, column } => file_line_rows(state, files, f, line, column),
            Query::Symbol(t) => symbol_rows(syms.borrow_mut().get_or_insert_with(|| project_symbols(&state.workspace.index.borrow(), state.workspace.root().path(), home_dir(state).as_deref())), t),
            Query::Label(t) => label_rows(lbls.borrow_mut().get_or_insert_with(|| project_labels(&state.workspace.index.borrow(), state.workspace.root().path(), home_dir(state).as_deref())), t),
        }
    }
}

/// `win.quick-open` (Ctrl+P).
pub fn show(state: &Rc<WindowState>) {
    body! {
        let reopened = is_open(state);
        let files = Rc::new(RefCell::new(if reopened { Vec::new() } else { candidates(state) }));
        let (syms, lbls, shown, listed, win) = (Rc::default(), Rc::default(), files.clone(), files.clone(), Rc::downgrade(state));
        let picker = Picker::open(state, PickerSpec {
            kind: KIND, placeholder: "Go to file, @symbol, #label, or :line", empty_title: "No Matching Results", accessible_label: "Files",
            filter: Box::new(move |q| win.upgrade().map(|s| rows(&s, &shown.borrow(), &syms, &lbls, q)).unwrap_or_default()),
            choose: Box::new(move |state, row| {
                let (state, real) = (state.clone(), |p: &Path| real_path(&listed.borrow(), p));
                let line = line_target(&row.key).map(|t| match t {
                    GotoTarget::LineColumn { path, line, column } => GotoTarget::LineColumn { path: real(&path), line, column },
                    other => other,
                });
                let path = real(Path::new(&row.key));
                glib::spawn_future_local(async move {
                    let res = match line { Some(t) => goto::navigate(&state, t).await, None => state.open_file(&path).await.map(|_| ()) };
                    if let Err(e) = res { state.toast(&e); }
                });
            }),
        });
        let root = state.workspace.root().path().to_path_buf();
        if reopened || root.parent().is_none() { return; }
        let (home, skip, weak) = (home_dir(state), crate::agent::tools::output_dirs(state), Rc::downgrade(&picker));
        glib::spawn_future_local(async move {
            let wr = root.clone();
            let Ok(walked) = gio::spawn_blocking(move || walk_files(&wr, &skip).iter().map(|p| crate::workspace::normalize(p)).collect::<Vec<_>>()).await else { return };
            let Some(picker) = weak.upgrade() else { return };
            {
                let mut files = files.borrow_mut();
                let mut known: HashSet<PathBuf> = files.iter().map(|f| f.path.clone()).collect();
                for path in walked {
                    if known.insert(path.clone()) {
                        let display = display_path(&path, &root, home.as_deref());
                        files.push(FileCandidate { path, display, source: Source::Walk, dirty: false });
                    }
                }
            }
            picker.refresh();
        });
    }
}

/// Installs `win.goto-symbol` and stateful `win.toggle-equation-numbers` on `state`'s window.
pub fn install(state: &Rc<WindowState>) {
    body! {
        add_action(&state.window, "goto-symbol", weak_cb!(state, |s| show_goto_symbol(&s)));
        app::describe_action("win.goto-symbol", "Go to Symbol…", ShortcutGroup::Navigation, None);
        app::set_default_accels(state, &[("win.goto-symbol", &["<Control><Shift>r"])]);
        let eq = gio::SimpleAction::new_stateful("toggle-equation-numbers", None, &state.config.editor.equation_numbers.into());
        eq.connect_activate(weak_cb!(state, |s, act, _p| {
            let wanted = !act.state().and_then(|v| v.get::<bool>()).unwrap_or(s.config.editor.equation_numbers);
            if s.edit_config_file(|t| crate::prefs::set_keeping_comments(t, "editor", "equation_numbers", ConfigValue::Bool(wanted))).is_err() {
                let mut cfg = (*s.config.get()).clone();
                cfg.editor.equation_numbers = wanted;
                s.set_config(Rc::new(cfg));
            }
            act.set_state(&wanted.into());
        }));
        state.window.add_action(&eq);
        app::describe_action("win.toggle-equation-numbers", "Inline Equation Numbers", ShortcutGroup::Editing, None);
        let act_w = eq.downgrade();
        let hook = state.connect_config_changed(move |s, _| {
            if let Some(a) = act_w.upgrade() && a.state().and_then(|v| v.get::<bool>()) != Some(s.config.editor.equation_numbers) {
                a.set_state(&s.config.editor.equation_numbers.into());
            }
        });
        state.window.connect_destroy(weak_cb!(state, |s, _w| s.disconnect(hook)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(display: &str, source: Source) -> FileCandidate {
        FileCandidate {
            path: PathBuf::from("/p").join(display),
            display: display.into(),
            source,
            dirty: false,
        }
    }

    #[test]
    fn display_paths_and_ranking() {
        body! {
            let (root, home) = (Path::new("/home/u/proj"), Some(Path::new("/home/u")));
            for (p, exp) in [("/home/u/proj/ch/a.tex", "ch/a.tex"), ("/home/u/texmf/x.bib", "~/texmf/x.bib"), ("/usr/x.bib", "/usr/x.bib")] {
                assert_eq!(display_path(Path::new(p), root, home), exp);
            }
            assert!(listed(Path::new("/p/a.tex")) && listed(Path::new("/p/latexmkrc")));
            assert!(!listed(Path::new("/p/fig.png")) && !listed(Path::new("/p/main.pdf")));
            let files = [file("yoneda/notes.md", Source::Walk), file("chapters/yoneda.tex", Source::Walk), file("main.tex", Source::Index), file("appendix.tex", Source::Tab)];
            let ord = |q| rank_files(&files, q).iter().map(|r| files[r.index].display.as_str()).collect::<Vec<_>>();
            assert_eq!((ord("yon")[0], ord(".tex")[0], ord("")[0]), ("chapters/yoneda.tex", "appendix.tex", "yoneda/notes.md"));
            assert_eq!(rank_files(&files, "yon")[0].positions, [9, 10, 11]);
            let rows = file_rows(&files, "yon");
            assert_eq!((rows[0].title.as_str(), rows[0].subtitle.as_str(), rows[0].title_positions.as_slice()), ("yoneda.tex", "chapters", &[0, 1, 2][..]));
            assert_eq!(file_rows(&files, "")[3].badge.as_deref(), Some("Open"));
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_rows_show_name_and_folder() {
        let f = FileCandidate {
            path: r"C:\p\ch\a.tex".into(),
            display: display_path(Path::new(r"C:\p\ch\a.tex"), Path::new(r"C:\p"), None),
            source: Source::Walk,
            dirty: false,
        };
        assert_eq!(file_name(&f.display), "a.tex");
        let r = file_row(&f, &[]);
        assert_eq!((r.title.as_str(), r.subtitle.as_str()), ("a.tex", "ch"));
    }

    #[test]
    fn line_queries() {
        body! {
            use Query::{Files, Line, LineHint};
            let ln = |file, line, column| Line { file, line, column };
            for (q, exp) in [
                (":12", ln(None, 12, None)), (" :12:5 ", ln(None, 12, Some(5))), (":12:", ln(None, 12, None)),
                (":0", ln(None, 1, None)), (":3:0", ln(None, 3, Some(1))), (":99999999999", ln(None, u32::MAX, None)),
                (": 12", ln(None, 12, None)), ("ch/intro.tex:7", ln(Some("ch/intro.tex"), 7, None)), ("yon:3", ln(Some("yon"), 3, None)),
                ("main.tex:12:5", ln(Some("main.tex"), 12, Some(5))), ("./main.tex:12:", ln(Some("main.tex"), 12, None)),
                (r"C:\proj\a.tex:3", ln(Some(r"C:\proj\a.tex"), 3, None)), ("main.tex:", Files("main.tex")),
                ("chapters/yon", Files("chapters/yon")), ("a:b", Files("a:b")), ("", Files("")),
            ] { assert_eq!(parse_query(q), exp, "{q}"); }
            for hint in [":", ":x", ":12x", ":12:x", "::"] { assert_eq!(parse_query(hint), LineHint, "{hint}"); }
            assert_eq!(line_target(&line_key(Path::new("/p/a.tex"), 12, Some(5))), Some(GotoTarget::LineColumn { path: "/p/a.tex".into(), line: 11, column: Some(4) }));
            assert_eq!(line_target(&line_key(Path::new("/p/a:1.tex"), 1, None)), Some(GotoTarget::LineColumn { path: "/p/a:1.tex".into(), line: 0, column: None }));
            assert_eq!(line_target("/p/line:1:2.tex"), None);
            assert_eq!((line_label(3, Some(4)).as_str(), lines_subtitle("a.tex", 1).as_str()), ("Line 3, column 4", "a.tex, 1 line"));
        }
    }

    #[test]
    fn symbol_and_label_queries() {
        body! {
            use std::sync::Arc;
            assert_eq!((parse_query("@"), parse_query(" @ yoneda "), parse_query("#"), parse_query("#lem:yoneda")), (Query::Symbol(""), Query::Symbol("yoneda"), Query::Label(""), Query::Label("lem:yoneda")));
            let main_tex = "\\documentclass{amsart}\n\\newtheorem{lem}{Lemma}\n\\begin{document}\n\\section{Preliminaries}\\label{sec:pre}\n\\input{chapters/yoneda}\n\\end{document}\n";
            let yoneda_tex = "\\begin{lem}[Yoneda]\\label{lem:yoneda}\nEvery functor is representable.\n\\end{lem}\n\\begin{equation}\\label{eq:euler}\ne^{i\\pi} + 1 = 0\n\\end{equation}\n\\begin{figure}\n\\caption{Commutative diagram}\\label{fig:comm}\n\\end{figure}\n";
            let (mut index, root) = (ProjectIndex::default(), PathBuf::from("/p"));
            let yoneda_path = root.join("chapters/yoneda.tex");
            index.update_file(root.join("main.tex"), Arc::new(lemma_syntax::index_file(main_tex)));
            let thms = index.theorem_names();
            index.update_file(yoneda_path.clone(), Arc::new(lemma_syntax::index_file_with_theorems(yoneda_tex, &thms)));
            let mut aux = lemma_syntax::AuxInfo::default();
            for (k, n, p) in [("sec:pre", "1", "1"), ("lem:yoneda", "2.1", "2"), ("eq:euler", "3.2", "2"), ("fig:comm", "1", "3")] { aux.labels.insert(k.into(), (n.into(), p.into())); }
            index.aux = Arc::new(aux);
            let syms = project_symbols(&index, &root, None);
            assert_eq!(syms.iter().map(|s| s.title.as_str()).collect::<Vec<_>>(), ["1 Preliminaries", "Lemma 2.1 (Yoneda)", "Equation (3.2)", "Figure 1 (Commutative diagram)"]);
            let r = &symbol_rows(&syms, "yoneda")[0];
            assert_eq!((r.title.as_str(), r.subtitle.as_str(), r.badge.as_deref()), ("Lemma 2.1 (Yoneda)", "chapters/yoneda.tex:1", Some("lem:yoneda")));
            assert_eq!(line_target(&r.key), Some(GotoTarget::LineColumn { path: yoneda_path, line: 0, column: None }));
            assert_eq!(symbol_rows(&syms, "euler")[0].title, "Equation (3.2)");
            let lbls = project_labels(&index, &root, None);
            let lr = &label_rows(&lbls, "yoneda")[0];
            assert_eq!((lr.title.as_str(), lr.subtitle.as_str(), lr.badge.as_deref()), ("lem:yoneda", "Lemma 2.1 (Yoneda) · chapters/yoneda.tex:1", Some("2.1")));
            assert_eq!((label_rows(&lbls, "3.2")[0].title.as_str(), label_rows(&lbls, "commutative")[0].title.as_str()), ("eq:euler", "fig:comm"));
        }
    }
}
