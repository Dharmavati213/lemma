//! Review controller: accept/reject/navigate actions, chords, banner, summary, turns, and per-doc hooks.

use crate::agent::history::{self, HistoryReason};
use crate::changes_panel::ChangesPanel;
use crate::document::{DocRef, Document};
use crate::editor::Editor;
use crate::editor::review_overlay::{self, ViewReview};
use crate::saver::SaveError;
use crate::ui::{Debouncer, IdleCoalescer, add_action, install_css_once};
use crate::{
    review_persist, weak_cb,
    window::{PAGE_CHANGES, WindowState},
    workspace::Workspace,
};
use adw::prelude::*;
use lemma_core::{Origin, TextEdit};
use lemma_review::{FileReview, HunkDelta, HunkId, ReviewEvent, UndoAction};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;

const USER_DEBOUNCE: Duration = Duration::from_millis(50);
const DECISIONS_KEPT: usize = 100;
const FEEDBACK_QUOTE_MAX: usize = 400;
const FEEDBACK_EVENTS_PER_FILE: usize = 12;
const FEEDBACK_MAX_BYTES: usize = 24 * 1024;
const DROPPED_EVENTS_MAX: usize = 500;

pub const ACCELS: &[(&str, &[&str])] = &[
    ("win.review-next", &["<Alt>bracketright"]),
    ("win.review-prev", &["<Alt>bracketleft"]),
    ("win.review-accept", &["<Alt>y"]),
    ("win.review-reject", &["<Alt>n"]),
    ("win.review-accept-file", &["<Alt><Shift>y"]),
    ("win.review-reject-file", &["<Alt><Shift>n"]),
    ("win.review-accept-all", &["<Control><Alt>y"]),
    ("win.review-reject-all", &["<Control><Alt>n"]),
    ("win.review-undo", &["<Alt>u"]),
    ("win.review-reading-mode", &["<Alt>d"]),
];

const SUMMARY_CSS: &str = "button.lemma-review-summary.pending{color:var(--accent-color);\
background-color:color-mix(in srgb,var(--accent-bg-color) 14%,transparent);}\
button.lemma-review-summary.pending:hover{background-color:color-mix(in srgb,var(--accent-bg-color) 22%,transparent);}\
button.lemma-review-summary.pending:active{background-color:color-mix(in srgb,var(--accent-bg-color) 30%,transparent);}";

const EX_COMMANDS: &[(&str, &str)] = &[
    ("Hnext", "review-next"),
    ("Hprev", "review-prev"),
    ("Accept", "review-accept"),
    ("Reject", "review-reject"),
    ("AcceptAll", "review-accept-file"),
    ("RejectAll", "review-reject-file"),
    ("AgentAcceptAll", "review-accept-all"),
    ("AgentRejectAll", "review-reject-all"),
    ("Hundo", "review-undo"),
];

type WinFn = fn(&Rc<WindowState>);

macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),+ $(,)?) => {{ $($w.$m($($a),*);)+ }};
}
macro_rules! structs {
    ($($(#[$m:meta])* $v:vis struct $n:ident { $($fv:vis $f:ident : $t:ty),* $(,)? })*) => {
        $($(#[$m])* $v struct $n { $($fv $f: $t),* })*
    };
}
macro_rules! one_liners {
    ($($v:vis fn $n:ident($($p:tt)*) $(-> $r:ty)? $b:block)*) => {
        $($v fn $n($($p)*) $(-> $r)? $b)*
    };
}
macro_rules! async_fns {
    ($($v:vis async fn $n:ident ($($p:tt)*) $(-> $r:ty)? $b:block)*) => {
        $($v async fn $n ($($p)*) $(-> $r)? $b)*
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Accept,
    Reject,
}
#[derive(Clone, Debug, PartialEq, Eq)]
enum Source {
    Agent,
    Named(String),
    Several,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum GroupKind {
    Turn(u32),
    Mixed,
    Other,
}
#[derive(Clone, Copy)]
enum Pick<'a> {
    One(HunkId),
    Hunks(&'a [HunkId]),
    Turn(u32),
    All,
}

struct Tracked(Weak<Document>, Debouncer, IdleCoalescer, Option<u64>, bool);
#[derive(Clone, Copy, Default)]
struct Picked(usize, usize, bool);
struct Trashed(u64, PathBuf, FileReview, Rc<Cell<Option<bool>>>);

structs! {
    pub struct ReviewController { inner: Rc<Inner> }
    #[derive(Default)]
    struct State {
        reading: bool, banner_dismissed: bool, next_decision: u64, last_total: usize,
        turn_base: u32, turn: u32, running: Option<u32>, decisions: Vec<(u64, Vec<PathBuf>)>,
        trashed: Vec<Trashed>, panel: Option<Rc<ChangesPanel>>,
        turns: BTreeMap<u32, TurnInfo>, notice: Option<(String, u64)>,
    }
    struct Inner {
        state: Weak<WindowState>, refresh_idle: IdleCoalescer,
        summary_button: gtk::Button, summary_label: gtk::Label, st: RefCell<State>,
    }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct TurnInfo {
        pub label: u32, pub started_unix: u64, pub this_session: bool,
        pub name: Option<String>, pub outside: bool,
    }
    #[derive(Clone, Debug)]
    pub struct GroupFile { pub doc: DocRef, pub hunks: Vec<HunkId>, pub added: u32, pub removed: u32 }
    #[derive(Clone, Debug)]
    pub struct TurnGroup { pub kind: GroupKind, pub label: String, pub files: Vec<GroupFile>, pub hunks: usize, pub running: bool }
    #[derive(Clone, Debug, Default)]
    pub struct ReviewSummary {
        pub docs: Vec<DocRef>, pub files: usize, pub hunks: usize,
        pub groups: Vec<TurnGroup>, pub latest_turn: Option<u32>,
    }
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct TurnOutcome { pub decided: usize, pub partly: usize, pub files: usize, pub mixed: usize }
}

thread_local! {
    static TRACKED: RefCell<Vec<Tracked>> = const { RefCell::new(Vec::new()) };
    static CONTROLLERS: RefCell<Vec<Weak<Inner>>> = const { RefCell::new(Vec::new()) };
    static DROPPED_EVENTS: RefCell<Vec<(PathBuf, ReviewEvent)>> = const { RefCell::new(Vec::new()) };
}

impl GroupKind {
    one_liners! {
        pub fn of(turns: &[u32]) -> Self {
            match turns { [t] if *t > 0 => Self::Turn(*t), [_, _, ..] => Self::Mixed, _ => Self::Other }
        }
    }
}
impl TurnGroup {
    one_liners! {
        pub fn title(&self) -> String {
            format!("{} · {} in {}", self.label, plural(self.hunks, "change", "changes"), plural(self.files.len(), "file", "files"))
        }
    }
}
impl ReviewSummary {
    one_liners! {
        pub fn has_turns(&self) -> bool { self.groups.iter().any(|g| g.kind != GroupKind::Other) }
    }
}
impl ReviewController {
    one_liners! {
        pub fn reading_mode(&self) -> bool { self.inner.st.borrow().reading }
        pub fn set_changes_panel(&self, panel: Rc<ChangesPanel>) { self.inner.st.borrow_mut().panel = Some(panel); self.inner.queue_refresh(); }
        pub fn changes_panel(&self) -> Option<Rc<ChangesPanel>> { self.inner.st.borrow().panel.clone() }
        pub fn summary_button(&self) -> &gtk::Button { &self.inner.summary_button }
        pub fn refresh(&self) { self.inner.refresh(); }
    }
}

impl Inner {
    one_liners! {
        fn agent_review_turn(&self, turn: u32) -> u32 {
            let st = self.st.borrow();
            st.turns.iter().rev()
                .find(|(_, i)| i.this_session && i.name.is_none() && i.label == turn)
                .map_or_else(|| st.turn_base.saturating_add(turn), |(t, _)| *t)
        }
        fn owns(&self, doc: &Document) -> bool {
            self.state.upgrade().is_some_and(|s| s.workspace.documents().iter().any(|d| std::ptr::eq(Rc::as_ptr(d), doc)))
        }
        fn queue_refresh(self: &Rc<Self>) {
            self.refresh_idle.schedule(glib::Priority::DEFAULT_IDLE, weak_cb!(self, |i| i.refresh()));
        }
        fn refresh(&self) {
            let Some(s) = self.state.upgrade() else { return };
            let sum = review_summary(&s);
            let hunks = sum.hunks;
            s.set_sidebar_badge(PAGE_CHANGES, u32::try_from(hunks).unwrap_or(u32::MAX), hunks > 0);
            let (dismissed, notice, panel) = {
                let mut st = self.st.borrow_mut();
                if hunks > st.last_total { st.banner_dismissed = false; }
                st.last_total = hunks;
                if st.notice.as_ref().is_some_and(|(_, fp)| *fp != hunks_fingerprint(&sum.docs)) { st.notice = None; }
                (st.banner_dismissed, st.notice.as_ref().map(|(t, _)| t.clone()), st.panel.clone())
            };
            if hunks == 0 {
                s.banner.set_revealed(false);
                set!(self.summary_button; remove_css_class("pending"), set_visible(false));
            } else {
                let counts = format!("{} · {}", plural(sum.files, "file", "files"), plural(hunks, "hunk", "hunks"));
                let text = match self.source(&sum) {
                    Source::Named(n) => format!("{n} · {counts}"),
                    Source::Several => format!("Changes to review · {counts}"),
                    Source::Agent => format!("{} changed {counts}", crate::agent::bridge::agent_label(s.config.agent.backend, &s.config.agent)),
                };
                set!(s.banner; set_title(notice.as_deref().unwrap_or(&text)), set_revealed(!dismissed));
                self.summary_label.set_text(&plural(hunks, "change", "changes"));
                let tip = format!("{text}. Show the Changes panel");
                set!(self.summary_button; set_tooltip_text(Some(&tip)), add_css_class("pending"), set_visible(true));
            }
            if let Some(p) = panel { p.refresh(&s, &sum); }
            review_persist::changed(&s);
        }
        fn source(&self, summary: &ReviewSummary) -> Source {
            let turns = &self.st.borrow().turns;
            let mut found: Option<Source> = None;
            for doc in &summary.docs {
                let r = doc.review.borrow();
                let Some(r) = r.as_ref() else { continue };
                for h in r.hunks() {
                    if h.turns.is_empty() { return Source::Several; }
                    for t in &h.turns {
                        let src = match turns.get(t).and_then(|i| i.name.as_deref()) {
                            Some(n) => Source::Named(n.to_owned()),
                            None => Source::Agent,
                        };
                        match &found { None => found = Some(src), Some(f) if *f == src => {} Some(_) => return Source::Several }
                    }
                }
            }
            found.unwrap_or(Source::Agent)
        }
        fn record_decision(&self, docs: &[&Document]) {
            if docs.is_empty() { return; }
            let mut st = self.st.borrow_mut();
            if st.decisions.len() == DECISIONS_KEPT { st.decisions.remove(0); }
            let num = st.next_decision;
            st.next_decision += 1;
            st.decisions.push((num, docs.iter().map(|d| d.path().to_path_buf()).collect()));
        }
        fn push_trashed(st: &mut State, tr: Trashed) {
            if st.trashed.len() == DECISIONS_KEPT { st.trashed.remove(0); }
            st.trashed.push(tr);
        }
    }
}

one_liners! {
    fn accel_label(accel: &str) -> Option<String> {
        let (k, m) = gtk::accelerator_parse(accel)?;
        Some(gtk::accelerator_get_label(k, m).to_string()).filter(|l| !l.is_empty())
    }
    pub fn default_shortcut_label(action: &str) -> Option<String> {
        accel_label(ACCELS.iter().find(|(a, _)| *a == action)?.1.first()?)
    }
    pub fn shortcut_label(app: &impl IsA<gtk::Application>, action: &str) -> Option<String> {
        accel_label(app.as_ref().accels_for_action(action).first()?)
    }
    fn keep_dropped_events(path: &Path, events: Vec<ReviewEvent>) {
        if events.is_empty() { return; }
        let trim = |s: &mut String| { if s.len() > 2 * FEEDBACK_QUOTE_MAX { s.truncate(s.floor_char_boundary(2 * FEEDBACK_QUOTE_MAX)); } };
        DROPPED_EVENTS.with_borrow_mut(|d| {
            for mut ev in events {
                if let ReviewEvent::Rejected { proposed, kept, .. } = &mut ev { trim(proposed); trim(kept); }
                d.push((path.to_path_buf(), ev));
            }
            let over = d.len().saturating_sub(DROPPED_EVENTS_MAX);
            d.drain(..over);
        });
    }
    pub fn start_review(doc: &DocRef, mut new_file: bool) {
        if doc.review.borrow().is_none() {
            let (mut r, saved) = review_persist::take_saved(doc).unwrap_or_else(|| (FileReview::new(doc.text()), false));
            new_file |= saved;
            r.set_turn(current_turn_of(doc));
            r.set_in_buffer(doc.is_open());
            doc.review.replace(Some(r));
        }
        if with_tracked(doc, |t| t.4 |= new_file).is_none() {
            TRACKED.with_borrow_mut(|l| l.push(Tracked(Rc::downgrade(doc), Debouncer::new(), IdleCoalescer::new(), None, new_file)));
        }
    }
    pub fn adopt_review(doc: &DocRef, mut review: FileReview) {
        review.set_turn(current_turn_of(doc));
        review.set_in_buffer(doc.is_open());
        doc.review.replace(Some(review));
        start_review(doc, false);
        recompute(doc);
    }
    pub fn drop_review(doc: &DocRef) {
        if let Some(mut r) = doc.review.replace(None) { keep_dropped_events(doc.path(), r.drain_events()); }
        TRACKED.with_borrow_mut(|l| {
            if let Some(i) = l.iter().position(|t| std::ptr::eq(t.0.as_ptr(), Rc::as_ptr(doc))) {
                let e = l.remove(i);
                e.1.cancel();
                e.2.cancel();
            }
        });
        doc.notify_hunks_changed();
        notify_controllers(doc);
    }
    pub fn is_new_file(doc: &Document) -> bool { with_tracked(doc, |t| t.4).unwrap_or(false) }
    pub fn recompute(doc: &DocRef) -> HunkDelta { recompute_with(doc, None) }
    fn recompute_with(doc: &DocRef, text: Option<&str>) -> HunkDelta {
        let delta = with_rev_mut(doc, |r| match text {
            Some(t) => r.recompute(t),
            None if !r.needs_recompute() => HunkDelta::default(),
            None => doc.with_text(|t| r.recompute(t)),
        });
        let Some(delta) = delta else { return HunkDelta::default() };
        let ver = doc.version();
        with_tracked(doc, |t| { t.1.cancel(); t.2.cancel(); t.3 = Some(ver); });
        doc.notify_hunks_changed();
        notify_controllers(doc);
        delta
    }
    pub fn recompute_if_stale(doc: &DocRef) {
        if with_tracked(doc, |t| t.3 != Some(doc.version())).unwrap_or(false) { recompute(doc); }
    }
    pub fn before_edit(doc: &Document, edit: &TextEdit, origin: Origin) { with_rev_mut(doc, |r| r.on_edit(edit, origin)); }
    pub fn before_edits(doc: &Document, edits: &[TextEdit], origin: Origin) { with_rev_mut(doc, |r| r.on_edits(edits, origin)); }
    pub fn after_edit(doc: &Document, origin: Origin) {
        with_tracked(doc, |t| {
            let w = t.0.clone();
            let run = move || { if let Some(d) = w.upgrade() { recompute_if_stale(&d); } };
            if origin == Origin::User { t.1.trigger(USER_DEBOUNCE, run); } else { t.2.schedule(glib::Priority::HIGH_IDLE, run); }
        });
    }
    pub fn reviewed_documents(ws: &Workspace) -> Vec<DocRef> {
        let mut docs = ws.documents();
        docs.retain(|d| hunk_count(d) > 0);
        docs.sort_by(|a, b| a.path().cmp(b.path()));
        docs
    }
    pub fn hunk_count(doc: &Document) -> usize { with_rev(doc, |r| r.hunks().len()).unwrap_or(0) }
    pub fn summary(ws: &Workspace) -> (usize, usize) {
        let docs = reviewed_documents(ws);
        (docs.len(), docs.iter().map(|d| hunk_count(d)).sum())
    }
    pub fn drain_feedback(ws: &Workspace) -> Option<String> {
        let root = ws.root();
        let mut files: BTreeMap<PathBuf, Vec<ReviewEvent>> = BTreeMap::new();
        let dropped = DROPPED_EVENTS.with_borrow_mut(|d| {
            let (t, k) = std::mem::take(&mut *d).into_iter().partition(|(p, _)| p.starts_with(root.path()));
            *d = k;
            t
        });
        for (p, ev) in dropped { files.entry(p).or_default().push(ev); }
        for doc in ws.documents() {
            if let Some(ev) = with_rev_mut(&doc, FileReview::drain_events).filter(|v| !v.is_empty()) {
                files.entry(doc.path().to_path_buf()).or_default().extend(ev);
            }
        }
        let (mut out, mut unlisted, mut unlisted_files) = (String::new(), 0, 0);
        for (path, events) in files {
            if out.len() >= FEEDBACK_MAX_BYTES { unlisted += events.len(); unlisted_files += 1; continue; }
            let (name, mut rest) = (root.agent_name(&path), Vec::new());
            for (i, ev) in events.into_iter().enumerate() {
                let line = match &ev {
                    ReviewEvent::Accepted { lines } => format!("{name}: the user accepted {}\n", line_span(lines)),
                    ReviewEvent::Rejected { lines, proposed, kept } =>
                        format!("{name}: the user rejected {}; your text {} was replaced by {}\n", line_span(lines), quote(proposed), quote(kept)),
                    ReviewEvent::UserEditedInHunk { lines } => format!("{name}: the user edited your change at {}\n", line_span(lines)),
                    ReviewEvent::UndoneByUser { lines } => format!("{name}: the user undid your change at {}\n", line_span(lines)),
                };
                if i < FEEDBACK_EVENTS_PER_FILE && out.len() + line.len() <= FEEDBACK_MAX_BYTES { out.push_str(&line); } else { rest.push(ev); }
            }
            if !rest.is_empty() { let _ = writeln!(out, "{name}: {}", feedback_summary(&rest)); }
        }
        if unlisted > 0 {
            let _ = writeln!(out, "…and {} in {} more (not listed)", plural(unlisted, "review event", "review events"), plural(unlisted_files, "file", "files"));
        }
        (!out.is_empty()).then(|| format!("<review_feedback>\n{out}</review_feedback>"))
    }
    fn feedback_summary(events: &[ReviewEvent]) -> String {
        let lines_of = |e: &ReviewEvent| match e {
            ReviewEvent::Accepted { lines } | ReviewEvent::Rejected { lines, .. }
            | ReviewEvent::UserEditedInHunk { lines } | ReviewEvent::UndoneByUser { lines } => lines.clone(),
        };
        let what = |verb: &str, pick: fn(&ReviewEvent) -> bool| {
            let p: Vec<_> = events.iter().filter(|e| pick(e)).map(lines_of).collect();
            let (a, b) = (p.iter().map(|l| l.start).min()?, p.iter().map(|l| l.end.max(l.start + 1)).max()?);
            Some(format!("{verb} {} of your changes ({})", p.len(), line_span(&(a..b))))
        };
        let parts: Vec<_> = [
            what("rejected", |e| matches!(e, ReviewEvent::Rejected { .. })),
            what("accepted", |e| matches!(e, ReviewEvent::Accepted { .. })),
            what("edited", |e| matches!(e, ReviewEvent::UserEditedInHunk { .. })),
            what("undid", |e| matches!(e, ReviewEvent::UndoneByUser { .. })),
        ].into_iter().flatten().collect();
        format!("and {} more: the user {}", events.len(), parts.join(", "))
    }
    fn line_span(l: &Range<u32>) -> String {
        if l.len() <= 1 { format!("line {}", l.start + 1) } else { format!("lines {}–{}", l.start + 1, l.end) }
    }
    fn quote(text: &str) -> String {
        if text.len() <= FEEDBACK_QUOTE_MAX { format!("{text:?}") } else { format!("{:?}…", &text[..text.floor_char_boundary(FEEDBACK_QUOTE_MAX)]) }
    }
    fn plural(n: usize, one: &str, many: &str) -> String { format!("{n} {}", if n == 1 { one } else { many }) }
    fn hunks_fingerprint(docs: &[DocRef]) -> u64 {
        let mut parts = Vec::new();
        for doc in docs {
            parts.push(doc.path().as_os_str().as_encoded_bytes().to_vec());
            if let Some(ids) = with_rev(doc, |r| r.hunks().iter().flat_map(|h| h.id.0.to_le_bytes()).collect()) { parts.push(ids); }
        }
        let slices: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
        lemma_core::fnv1a64(&slices)
    }
    fn notify_controllers(doc: &Document) {
        let cs: Vec<_> = CONTROLLERS.with_borrow_mut(|c| { c.retain(|w| w.strong_count() > 0); c.iter().filter_map(Weak::upgrade).collect() });
        cs.into_iter().filter(|i| i.owns(doc)).for_each(|i| i.queue_refresh());
    }
    fn controller(state: &WindowState) -> Option<&Rc<Inner>> { state.review.get().map(|c| &c.inner) }
    pub fn install(state: &Rc<WindowState>) -> ReviewController {
        if let Some(d) = gtk::gdk::Display::default() { review_overlay::install_css(&d); }
        install_css_once("lemma-review-summary", SUMMARY_CSS);
        let summary_label = gtk::Label::new(None);
        let bx = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        set!(bx; append(&gtk::Image::from_icon_name("document-edit-symbolic")), append(&summary_label));
        let summary_button = gtk::Button::new();
        set!(summary_button; set_child(Some(&bx)), add_css_class("flat"), add_css_class("lemma-review-summary"), set_visible(false));
        summary_button.connect_clicked(weak_cb!(state, |s, _b| show_changes_panel(&s)));
        state.header.review_summary.set_child(Some(&summary_button));
        set!(state.banner; set_button_label(Some("_Review")), set_use_markup(false));
        state.banner.connect_button_clicked(weak_cb!(state, |s, _b| {
            if let Some(i) = controller(&s) { let mut st = i.st.borrow_mut(); (st.banner_dismissed, st.notice) = (true, None); }
            s.banner.set_revealed(false);
            show_changes_panel(&s);
            if let Some(doc) = reviewed_documents(&s.workspace).first()
                && let Some(line) = hunk_starts(doc).and_then(|v| v.first().copied()) { show_line(&s, doc, line); }
        }));
        let actions: &[(&str, WinFn)] = &[
            ("review-next", |s| goto_next(s, true)), ("review-prev", |s| goto_next(s, false)),
            ("review-accept", |s| decide_at_cursor(s, Decision::Accept)), ("review-reject", |s| decide_at_cursor(s, Decision::Reject)),
            ("review-accept-file", |s| decide_active(s, Decision::Accept)), ("review-reject-file", |s| decide_active(s, Decision::Reject)),
            ("review-accept-all", |s| decide_everything(s, Decision::Accept)), ("review-reject-all", |s| decide_everything(s, Decision::Reject)),
            ("review-undo", undo_last), ("review-show-changes", show_changes_panel), ("review-undo-turn", |s| { undo_last_turn(s); }),
        ];
        for &(name, run) in actions { add_action(&state.window, name, weak_cb!(state, |s| run(&s))); }
        let reading = gio::SimpleAction::new_stateful("review-reading-mode", None, &false.into());
        reading.connect_activate(weak_cb!(state, |s, a, _p| set_reading_mode(&s, !a.state().and_then(|v| v.get::<bool>()).unwrap_or(false))));
        state.window.add_action(&reading);
        for (name, dec) in [("review-keep-turn", Decision::Accept), ("review-reject-turn", Decision::Reject)] {
            let act = gio::SimpleAction::new(name, Some(glib::VariantTy::UINT32));
            act.connect_activate(weak_cb!(state, |s, _a, p| if let Some(t) = p.and_then(|v| v.get::<u32>()) { decide_turn(&s, t, dec); }));
            state.window.add_action(&act);
        }
        crate::app::set_default_accels(state, ACCELS);
        let inner = Rc::new(Inner {
            state: Rc::downgrade(state), refresh_idle: IdleCoalescer::new(), summary_button, summary_label, st: RefCell::default(),
        });
        CONTROLLERS.with_borrow_mut(|c| c.push(Rc::downgrade(&inner)));
        ReviewController { inner }
    }
    fn decide_active(s: &Rc<WindowState>, dec: Decision) { if let Some(e) = s.active_editor() { decide_document(s, e.document(), dec); } }
    pub fn attach_editor(state: &Rc<WindowState>, editor: &Rc<Editor>) {
        let (weak, doc) = (Rc::downgrade(state), Rc::downgrade(editor.document()));
        let rv = ViewReview::attach(editor.view(), editor.document(), editor.buffer(), Box::new(move |id, dec| {
            if let (Some(s), Some(d)) = (weak.upgrade(), doc.upgrade()) { decide_and_advance(&s, &d, id, dec); }
        }));
        rv.set_reading(controller(state).is_some_and(|c| c.st.borrow().reading));
        rv.set_shortcuts(
            shortcut_label(&state.app, "win.review-accept").as_deref(),
            shortcut_label(&state.app, "win.review-reject").as_deref(),
        );
        review_persist::editor_attached(state);
    }
    pub fn detach_editor(state: &Rc<WindowState>, editor: &Rc<Editor>) {
        if let Some(r) = editor.view().review_state() { r.detach(); }
        let doc = editor.document();
        match with_rev(doc, FileReview::is_clean) {
            Some(true) => drop_review(doc),
            Some(false) if !text_is_saved(doc) => {
                let (st, doc) = (Rc::downgrade(state), doc.clone());
                glib::spawn_future_local(async move {
                    if doc.is_open() || doc.review.borrow().is_none() { return; }
                    if let Err(e) = doc.reload().await {
                        drop_review(&doc);
                        if let Some(s) = st.upgrade() {
                            s.workspace.release(&doc);
                            s.toast(&format!("{e}. The review of “{}” was dropped.", doc.display_name()));
                        }
                    }
                });
            }
            _ => {}
        }
    }
    fn text_is_saved(doc: &Document) -> bool {
        let cs = doc.charset();
        doc.with_text(|t| crate::saver::encoded_hash(t, cs.as_deref())).is_some_and(|h| doc.is_own_write(h))
    }
    pub fn ex_command(state: &Rc<WindowState>, _: &Rc<Editor>, command: &str) -> bool {
        let trimmed = command.trim().trim_start_matches(':').trim();
        let mut words = trimmed.split_whitespace();
        let Some(cmd) = words.next() else { return false };
        let turn_cmd = match cmd {
            "KeepTurn" => Some(Some(Decision::Accept)),
            "RejectTurn" => Some(Some(Decision::Reject)),
            "UndoTurn" => Some(None),
            _ => None,
        };
        if let Some(decision) = turn_cmd {
            let num = words.next().map(str::parse::<u32>);
            glib::idle_add_local_once(weak_cb!(state, |s| {
                let turn = match num {
                    Some(Ok(n)) => controller(&s).map(|c| c.agent_review_turn(n)),
                    Some(Err(_)) => return s.toast("Usage: :KeepTurn [n], :RejectTurn [n]"),
                    None => review_summary(&s).latest_turn,
                };
                match (decision, turn) {
                    (None, _) => { undo_last_turn(&s); }
                    (Some(d), Some(t)) => { decide_turn(&s, t, d); }
                    (Some(_), None) => s.toast("No agent turn has pending changes"),
                }
            }));
            return true;
        }
        let Some((_, act)) = EX_COMMANDS.iter().find(|(c, _)| *c == trimmed) else { return false };
        glib::idle_add_local_once(weak_cb!(state, |s| ActionGroupExt::activate_action(&s.window, act, None)));
        true
    }
    pub fn review_summary(state: &WindowState) -> ReviewSummary {
        let docs = reviewed_documents(&state.workspace);
        let (mut groups, mut hunks, mut latest) = (BTreeMap::<GroupKind, Vec<GroupFile>>::new(), 0, None);
        let outside: HashSet<u32> = controller(state).map_or_else(HashSet::new, |c| {
            c.st.borrow().turns.iter().filter(|(_, i)| i.outside).map(|(t, _)| *t).collect()
        });
        for doc in &docs {
            let r = doc.review.borrow();
            let Some(r) = r.as_ref() else { continue };
            let mut by_g: BTreeMap<GroupKind, GroupFile> = BTreeMap::new();
            for h in r.hunks() {
                hunks += 1;
                latest = latest.max(h.turns.iter().copied().filter(|t| *t > 0 && !outside.contains(t)).max());
                let f = by_g.entry(GroupKind::of(&h.turns)).or_insert_with(|| GroupFile {
                    doc: doc.clone(), hunks: Vec::new(), added: 0, removed: 0,
                });
                f.hunks.push(h.id);
                f.added += h.cur_lines.len() as u32;
                f.removed += h.base_lines.len() as u32;
            }
            for (k, f) in by_g { groups.entry(k).or_default().push(f); }
        }
        let running = controller(state).and_then(|c| running_turn(state, c));
        let mut out: Vec<_> = groups.into_iter().map(|(kind, files)| TurnGroup {
            label: match kind {
                GroupKind::Turn(t) => turn_label(state, t),
                GroupKind::Mixed => "Several turns".into(),
                GroupKind::Other => "Other changes".into(),
            },
            hunks: files.iter().map(|f| f.hunks.len()).sum(),
            running: matches!(kind, GroupKind::Turn(t) if Some(t) == running),
            kind, files,
        }).collect();
        out.sort_by_key(|g| match g.kind {
            GroupKind::Turn(t) => (0, std::cmp::Reverse(t)),
            GroupKind::Mixed => (1, std::cmp::Reverse(0)),
            GroupKind::Other => (2, std::cmp::Reverse(0)),
        });
        ReviewSummary { files: docs.len(), docs, hunks, groups: out, latest_turn: latest }
    }
    pub fn turn_label(state: &WindowState, turn: u32) -> String {
        match controller(state).and_then(|c| c.st.borrow().turns.get(&turn).cloned()) {
            Some(TurnInfo { name: Some(n), .. }) => n,
            Some(i) if i.this_session => format!("Turn {}", i.label),
            Some(i) => {
                let when = i64::try_from(i.started_unix).ok()
                    .and_then(|u| glib::DateTime::from_unix_local(u).ok())
                    .and_then(|d| d.format("%-d %b %H:%M").ok());
                format!("Turn {} · {}", i.label, when.as_deref().unwrap_or("earlier"))
            }
            None => format!("Turn {turn}"),
        }
    }
    fn running_turn(s: &WindowState, i: &Inner) -> Option<u32> {
        let r = i.st.borrow().running?;
        s.agent_controller().is_some_and(|c| c.is_running()).then_some(r)
    }
    pub fn is_turn_running(state: &WindowState, turn: u32) -> bool {
        controller(state).and_then(|c| running_turn(state, c)) == Some(turn)
    }
    pub fn group_hunks(doc: &Document, kind: GroupKind) -> Vec<HunkId> {
        with_rev(doc, |r| r.hunks().iter().filter(|h| GroupKind::of(&h.turns) == kind).map(|h| h.id).collect()).unwrap_or_default()
    }
    fn current_turn_of(doc: &Document) -> u32 {
        let cs: Vec<_> = CONTROLLERS.with_borrow(|c| c.iter().filter_map(Weak::upgrade).collect());
        cs.iter().find(|i| i.owns(doc)).map_or(0, |i| i.st.borrow().turn)
    }
    pub fn on_turn_started(state: &Rc<WindowState>, turn: u32) {
        let Some(inner) = controller(state) else { return };
        let rt = {
            let mut st = inner.st.borrow_mut();
            let rt = st.turn_base.saturating_add(turn);
            (st.turn, st.running, st.notice) = (rt, Some(rt), None);
            st.turns.insert(rt, TurnInfo { label: turn, started_unix: crate::fsutil::unix_now(), this_session: true, name: None, outside: false });
            rt
        };
        for doc in state.workspace.documents() { with_rev_mut(&doc, |r| { r.begin_turn(); r.set_turn(rt); }); }
        inner.queue_refresh();
    }
    pub fn on_turn_ended(state: &Rc<WindowState>, turn: u32) {
        let Some(inner) = controller(state) else { return };
        let expected = inner.agent_review_turn(turn);
        { let mut st = inner.st.borrow_mut(); if st.running == Some(expected) { st.running = None; } }
        inner.queue_refresh();
    }
    pub fn begin_named_turn(state: &Rc<WindowState>, name: &str) -> u32 { begin_named(state, name, false) }
    pub fn begin_named_change(state: &Rc<WindowState>, name: &str) -> u32 { begin_named(state, name, true) }
    fn begin_named(state: &Rc<WindowState>, name: &str, outside: bool) -> u32 {
        let Some(inner) = controller(state) else { return 0 };
        let agent_turn = state.agent_controller().map_or(0, |c| c.turn_id());
        let in_reviews = state.workspace.documents().iter()
            .filter_map(|d| with_rev(d, |r| r.hunks().iter().flat_map(|h| &h.turns).copied().chain([r.turn()]).max())?)
            .max().unwrap_or(0);
        let turn = {
            let mut st = inner.st.borrow_mut();
            let top = [st.turn, st.turn_base.saturating_add(agent_turn), st.turns.keys().copied().max().unwrap_or(0), in_reviews]
                .into_iter().max().unwrap_or(0);
            let t = top.saturating_add(1);
            st.turn_base = t.saturating_sub(agent_turn);
            st.turns.insert(t, TurnInfo { label: 0, started_unix: crate::fsutil::unix_now(), this_session: true, name: Some(name.into()), outside });
            t
        };
        inner.queue_refresh();
        turn
    }
    pub fn turn_infos(state: &WindowState) -> BTreeMap<u32, TurnInfo> {
        controller(state).map_or_else(BTreeMap::new, |c| c.st.borrow().turns.clone())
    }
    pub fn restore_turns(state: &WindowState, turns: &BTreeMap<u32, TurnInfo>, max: u32) {
        let Some(inner) = controller(state) else { return };
        let (base, cur) = { let st = inner.st.borrow(); (st.turn_base, st.turn) };
        if max > base {
            let mv = |t: u32| if t > base { t + (max - base) } else { t };
            if cur > base {
                for doc in state.workspace.documents() { with_rev_mut(&doc, |r| { r.remap_turns(mv); r.set_turn(mv(r.turn())); }); }
            }
            let mut st = inner.st.borrow_mut();
            if cur > base {
                let old = std::mem::take(&mut st.turns);
                st.turns.extend(old.into_iter().map(|(t, i)| (mv(t), i)));
                st.running = st.running.map(mv);
            }
            (st.turn, st.turn_base) = (mv(st.turn), max);
        }
        {
            let mut st = inner.st.borrow_mut();
            for (t, info) in turns { st.turns.entry(*t).or_insert_with(|| TurnInfo { this_session: false, ..info.clone() }); }
        }
        inner.queue_refresh();
    }
    pub fn announce_restored(state: &WindowState, restored: usize) {
        let Some(inner) = controller(state) else { return };
        if summary(&state.workspace).1 != restored { return inner.queue_refresh(); }
        let text = format!("Restored {} from your last session", plural(restored, "pending change", "pending changes"));
        let fp = hunks_fingerprint(&reviewed_documents(&state.workspace));
        { let mut st = inner.st.borrow_mut(); (st.notice, st.banner_dismissed) = (Some((text, fp)), false); }
        inner.queue_refresh();
    }
    fn apply_decision(state: &Rc<WindowState>, doc: &DocRef, pick: Pick<'_>, decision: Decision) -> Result<Picked, String> {
        if matches!(pick, Pick::Turn(_) | Pick::Hunks(_)) { recompute_if_stale(doc); }
        if decision == Decision::Reject { doc.settle_user_action(); }
        let before = hunk_count(doc);
        let own = |d: &Document| match pick { Pick::Turn(t) => with_rev(d, |r| r.hunks_of_turn(t).len()).unwrap_or(0), _ => 0 };
        let own_before = own(doc);
        let empty = match pick { Pick::Turn(_) => own_before == 0, Pick::Hunks(ids) => ids.is_empty(), Pick::All => before == 0, Pick::One(_) => false };
        if empty { return Ok(Picked::default()); }
        if doc.review.borrow().is_none() {
            return match pick { Pick::One(_) => Err("this file is not under review".into()), _ => Ok(Picked::default()) };
        }
        let text = doc.text();
        if decision == Decision::Accept {
            let err = with_rev_mut(doc, |r| match pick {
                Pick::One(id) => r.accept(id, &text).err(),
                Pick::Hunks(ids) => { r.accept_hunks(ids, &text); None }
                Pick::Turn(t) => { r.accept_turn(t, &text); None }
                Pick::All => { r.accept_all(&text); None }
            }).flatten();
            recompute_with(doc, Some(&text));
            if let Some(e) = err { return Err(format!("Could not accept the change: {e}")); }
            return Ok(Picked(before.saturating_sub(hunk_count(doc)), 0, true));
        }
        let prepared = with_rev_mut(doc, |r| match pick {
            Pick::One(id) => {
                let t = r.hunk(id).is_some_and(|h| h.user_touched);
                match r.reject(id, &text) {
                    Ok(ed) if ed.range.is_empty() && ed.text.is_empty() => Ok((Vec::new(), false)),
                    Ok(ed) => Ok((vec![ed], t)),
                    Err(e) => Err(format!("Could not reject the change: {e}")),
                }
            }
            Pick::All => Ok((r.reject_all(&text), r.hunks().iter().any(|h| h.user_touched))),
            Pick::Turn(t) => {
                let ids: HashSet<_> = r.hunks_of_turn(t).iter().map(|h| h.id).collect();
                Ok((r.reject_turn(t, &text), r.hunks().iter().any(|h| h.user_touched && ids.contains(&h.id))))
            }
            Pick::Hunks(ids) => {
                let set: HashSet<_> = ids.iter().copied().collect();
                Ok((r.reject_hunks(ids, &text), r.hunks().iter().any(|h| h.user_touched && set.contains(&h.id))))
            }
        }).expect("checked");
        let (edits, touched) = match prepared {
            Ok(v) if !v.0.is_empty() => v,
            Ok(_) => { recompute(doc); return Ok(Picked::default()); }
            Err(e) => { recompute(doc); return Err(e); }
        };
        if let Err(e) = doc.apply_edits(&edits, Origin::Review) {
            recompute(doc);
            return match pick {
                Pick::One(_) => Err(format!("Could not reject the change: {e}")),
                _ => { state.toast(&format!("Could not reject the changes: {e}")); Ok(Picked::default()) }
            };
        }
        recompute(doc);
        finish_reject(state, doc, touched, &text);
        let decided = before.saturating_sub(hunk_count(doc));
        let partly = if matches!(pick, Pick::Turn(_)) {
            let p = own_before.saturating_sub(decided + own(doc));
            if decided + p == 0 { 1 } else { p }
        } else { 0 };
        Ok(Picked(decided, partly, true))
    }
    fn undo_toast(state: &WindowState, title: String) {
        let t = adw::Toast::new(&title);
        set!(t; set_use_markup(false), set_button_label(Some("_Undo")), set_action_name(Some("win.review-undo")));
        state.toasts.add_toast(t);
    }
    pub fn decide_turn(state: &Rc<WindowState>, turn: u32, decision: Decision) -> TurnOutcome {
        let (mut out, label) = (TurnOutcome::default(), turn_label(state, turn));
        if is_turn_running(state, turn) { state.toast(&format!("{label} is still running; stop it first")); return out; }
        let mut decided_docs = Vec::new();
        for doc in reviewed_documents(&state.workspace) {
            let p = apply_decision(state, &doc, Pick::Turn(turn), decision).unwrap_or_default();
            out.mixed += with_rev(&doc, |r| r.hunks().iter().filter(|h| h.turns.contains(&turn)).count()).unwrap_or(0);
            if p.0 + p.1 > 0 { out.decided += p.0; out.partly += p.1; out.files += 1; decided_docs.push(doc); }
        }
        let docs: Vec<&Document> = decided_docs.iter().map(|d| &**d).collect();
        record_decision(state, &docs, decision);
        let shared = match out.mixed {
            0 => String::new(),
            n => format!(" · {} shared with other edits {} left to review", plural(n, "change", "changes"), if n == 1 { "is" } else { "are" }),
        };
        let files = plural(out.files, "file", "files");
        let sent = label.strip_prefix("Turn ").map_or_else(|| label.clone(), |r| format!("turn {r}"));
        let ch = |n| plural(n, "change", "changes");
        let msg = match (out.decided, out.partly, decision) {
            (0, 0, _) if out.mixed > 0 => format!(
                "{label} has no changes of its own: its {} shared with other edits; decide {} one by one",
                plural(out.mixed, "change is", "changes are"), if out.mixed == 1 { "it" } else { "them" }
            ),
            (0, 0, _) => format!("{label} has no pending changes"),
            (n, _, Decision::Accept) => format!("Kept {sent}: {} in {files}{shared}", ch(n)),
            (n, 0, Decision::Reject) => format!("Rejected {sent}: {} in {files}{shared}", ch(n)),
            (0, p, Decision::Reject) => format!("Rejected {sent}'s part of {} in {files} (the other edits there are left to review){shared}", ch(p)),
            (n, p, Decision::Reject) => format!("Rejected {sent}: {}, and its part of {p} more (the other edits there are left to review), in {files}{shared}", ch(n)),
        };
        if out.decided + out.partly > 0 { undo_toast(state, msg); } else { state.toast(&msg); }
        out
    }
    pub fn undo_last_turn(state: &Rc<WindowState>) -> TurnOutcome {
        match review_summary(state).latest_turn {
            Some(t) => decide_turn(state, t, Decision::Reject),
            None => { state.toast("No agent turn has pending changes"); TurnOutcome::default() }
        }
    }
    fn decide_one(s: &Rc<WindowState>, d: &DocRef, p: Pick<'_>, dec: Decision) -> Result<(), String> {
        if apply_decision(s, d, p, dec)?.2 { record_decision(s, &[&**d], dec); }
        Ok(())
    }
    pub fn decide_hunks(state: &Rc<WindowState>, doc: &DocRef, ids: &[HunkId], decision: Decision) { let _ = decide_one(state, doc, Pick::Hunks(ids), decision); }
    pub fn decide(s: &Rc<WindowState>, d: &DocRef, id: HunkId, dec: Decision) -> Result<(), String> { decide_one(s, d, Pick::One(id), dec) }
    pub fn decide_document(state: &Rc<WindowState>, doc: &DocRef, decision: Decision) { let _ = decide_one(state, doc, Pick::All, decision); }
    pub fn decide_everything(state: &Rc<WindowState>, decision: Decision) {
        let docs: Vec<_> = reviewed_documents(&state.workspace).into_iter()
            .filter(|d| apply_decision(state, d, Pick::All, decision).is_ok_and(|p| p.2)).collect();
        let refs: Vec<&Document> = docs.iter().map(|d| &**d).collect();
        record_decision(state, &refs, decision);
    }
    pub fn hunk_at_cursor(editor: &Editor) -> Option<HunkId> { hunk_for_line(editor.document(), cursor_line(editor)) }
    pub(crate) fn hunk_for_line(doc: &Document, line: u32) -> Option<HunkId> {
        with_rev(doc, |r| {
            if let Some(h) = r.hunk_at_line(line) { return Some(h.id); }
            let last = doc.line_index().line_count().saturating_sub(1);
            (line + 1 == last).then(|| r.hunk_at_line(last)).flatten().filter(|h| h.cur_lines.is_empty()).map(|h| h.id)
        }).flatten()
    }
    fn cursor_line(ed: &Editor) -> u32 {
        let (b, d) = (ed.buffer(), ed.document());
        d.line_index().line_of(d.byte_offset(&b.iter_at_mark(&b.get_insert())))
    }
    fn record_decision(state: &Rc<WindowState>, docs: &[&Document], decision: Decision) {
        if let Some(i) = controller(state) { i.record_decision(docs); }
        if docs.is_empty() { return; }
        let reason = match decision { Decision::Accept => HistoryReason::Accept, Decision::Reject => HistoryReason::Reject };
        let files: Vec<_> = docs.iter()
            .filter(|d| !(decision == Decision::Reject && is_new_file(d) && d.with_text(str::is_empty)))
            .map(|d| (d.path().to_path_buf(), d.text())).collect();
        if !files.is_empty() { history::record_batch(state, files, reason); }
    }
    fn finish_reject(state: &Rc<WindowState>, doc: &DocRef, touched: bool, before: &str) {
        let clean = with_rev(doc, FileReview::is_clean).unwrap_or(false);
        let trashed = clean && is_new_file(doc) && doc.with_text(str::is_empty);
        if trashed { trash_new_file(state, doc, before); } else { save_quietly(state, doc); }
        if touched {
            let title = if trashed {
                format!("Rejected {}: the new file went to the trash with your edits in it", doc.display_name())
            } else { "Rejected — your edits in this hunk were discarded".into() };
            undo_toast(state, title);
        }
    }
    fn save_quietly(state: &Rc<WindowState>, doc: &DocRef) {
        let (save, st, name, doc) = (doc.save(), Rc::downgrade(state), doc.display_name(), Rc::downgrade(doc));
        glib::spawn_future_local(async move {
            let (Err(e), Some(s)) = (save.await, st.upgrade()) else { return };
            match (e, doc.upgrade()) {
                (SaveError::ExternallyModified, Some(d)) => s.offer_overwrite(&d),
                (e, _) => s.toast(&format!("Could not save “{name}”: {e}")),
            }
        });
    }
    fn trash_new_file(state: &Rc<WindowState>, doc: &DocRef, before: &str) {
        let dec = controller(state).map_or(0, |i| i.st.borrow().next_decision);
        let (st, doc, before) = (Rc::downgrade(state), doc.clone(), before.to_owned());
        glib::idle_add_local_once(move || {
            let Some(state) = st.upgrade() else { return };
            let done = Rc::new(Cell::new(None));
            if let Some(mut r) = doc.review.replace(None) {
                keep_dropped_events(doc.path(), r.drain_events());
                if let Some(i) = controller(&state) {
                    Inner::push_trashed(&mut i.st.borrow_mut(), Trashed(dec, doc.path().to_path_buf(), r, done.clone()));
                }
            }
            if !before.is_empty() { history::record(&state, doc.path(), &before, HistoryReason::Reject); }
            drop_review(&doc);
            match state.editor_for(&doc) { Some(ed) => state.close_editor(&ed, true), None => state.workspace.release(&doc) }
            let path = doc.path().to_path_buf();
            glib::spawn_future_local(async move {
                let gone = match gio::File::for_path(&path).trash_future(glib::Priority::DEFAULT).await {
                    Ok(()) => true,
                    Err(e) if e.matches(gio::IOErrorEnum::NotSupported) => match std::fs::remove_file(&path) {
                        Ok(()) => { undo_toast(&state, format!("{} was deleted: this folder has no trash", crate::fsutil::display_name(&path))); true }
                        Err(e) => { state.toast(&format!("Could not delete {}: {e}", path.display())); false }
                    },
                    Err(e) => { state.toast(&format!("Could not move {} to the trash: {}", path.display(), e.message())); false }
                };
                done.set(Some(gone));
            });
        });
    }
    pub fn decide_and_advance(state: &Rc<WindowState>, doc: &DocRef, id: HunkId, decision: Decision) {
        let Some(line) = with_rev(doc, |r| r.hunk(id).map(|h| h.cur_lines.start)).flatten() else { return };
        match decide(state, doc, id, decision) { Ok(()) => advance(state, doc, line), Err(e) => state.toast(&e) }
    }
    fn decide_at_cursor(state: &Rc<WindowState>, decision: Decision) {
        let Some(ed) = state.active_editor() else { return };
        match hunk_at_cursor(&ed) { Some(id) => decide_and_advance(state, ed.document(), id, decision), None => state.toast("No change at the cursor") }
    }
    fn advance(state: &Rc<WindowState>, doc: &DocRef, line: u32) {
        let target = with_rev(doc, |r| {
            let h = r.hunks();
            h.iter().find(|x| x.cur_lines.start >= line).or_else(|| h.first()).map(|x| x.cur_lines.start)
        }).flatten();
        match target {
            Some(l) => show_line(state, doc, l),
            None if !reviewed_documents(&state.workspace).is_empty() => goto_next(state, true),
            None => {}
        }
    }
    pub fn undo_last(state: &Rc<WindowState>) {
        let Some(inner) = controller(state) else { return };
        let Some((num, paths)) = inner.st.borrow_mut().decisions.pop() else { return state.toast("Nothing to undo") };
        let (mut first, mut gone, mut stuck, mut untrashed) = (None, Vec::new(), Vec::new(), false);
        for path in &paths {
            let doc = state.workspace.documents().into_iter().find(|d| d.path() == path && d.review.borrow().is_some());
            let Some(doc) = doc else {
                let tr = {
                    let mut st = inner.st.borrow_mut();
                    st.trashed.iter().rposition(|t| t.0 == num && t.1 == *path).map(|i| st.trashed.remove(i))
                };
                match tr {
                    Some(tr) => { untrashed = true; glib::spawn_future_local(restore_trashed(state.clone(), tr)); }
                    None => gone.push(relative_name(state, path)),
                }
                continue;
            };
            match undo_in(state, &doc) {
                Some(line) if first.is_none() => first = Some((doc, line)),
                Some(_) => {}
                None => stuck.push(relative_name(state, path)),
            }
        }
        if let Some((doc, Some(line))) = &first { show_line(state, doc, *line); }
        let restored = first.is_some() || untrashed;
        let msg = match (gone.as_slice(), stuck.as_slice()) {
            ([], []) => return,
            ([n], []) if !restored => format!("Cannot undo the last decision: {n} is no longer under review"),
            ([], [n]) if !restored => format!("Cannot undo the last decision: {n} was edited since"),
            _ if !restored => "Cannot undo the last decision".into(),
            _ => format!("The last decision was not undone in {}", gone.into_iter().chain(stuck).collect::<Vec<_>>().join(", ")),
        };
        state.toast(&msg);
    }
    fn undo_in(state: &Rc<WindowState>, doc: &DocRef) -> Option<Option<u32>> {
        doc.settle_user_action();
        let text = doc.text();
        let action = with_rev_mut(doc, |r| r.undo_last_review_action(&text)).flatten()?;
        let delta = match action {
            UndoAction::Unaccepted => recompute_with(doc, Some(&text)),
            UndoAction::Edits(edits) => {
                if let Err(e) = doc.apply_edits(&edits, Origin::Review) { state.toast(&format!("Could not restore the change: {e}")); }
                let d = recompute(doc);
                save_quietly(state, doc);
                d
            }
        };
        Some(delta.added.first().and_then(|id| with_rev(doc, |r| r.hunk(*id).map(|h| h.cur_lines.start)).flatten()))
    }
    pub fn goto_next(state: &Rc<WindowState>, forward: bool) {
        let docs = reviewed_documents(&state.workspace);
        if docs.is_empty() { return state.toast("No changes to review"); }
        let cur = state.active_editor().map(|e| (e.document().clone(), cursor_line(&e)));
        if let Some((doc, line)) = &cur
            && let Some(target) = hunk_starts(doc).and_then(|s| if forward { s.into_iter().find(|x| x > line) } else { s.into_iter().rev().find(|x| x < line) })
        {
            return show_line(state, doc, target);
        }
        let n = docs.len();
        let start = match &cur {
            Some((doc, _)) => {
                let at = docs.partition_point(|d| d.path() < doc.path());
                let here = docs.get(at).is_some_and(|d| Rc::ptr_eq(d, doc));
                if forward { at + usize::from(here) } else { at + n - 1 }
            }
            None if forward => 0,
            None => n - 1,
        };
        let doc = &docs[start % n];
        if let Some(line) = hunk_starts(doc).and_then(|s| if forward { s.first() } else { s.last() }.copied()) { show_line(state, doc, line); }
    }
    fn hunk_starts(doc: &Document) -> Option<Vec<u32>> {
        let s = with_rev(doc, |r| r.hunks().iter().map(|h| h.cur_lines.start).collect::<Vec<_>>())?;
        (!s.is_empty()).then_some(s)
    }
    pub fn show_line(state: &Rc<WindowState>, doc: &DocRef, line: u32) {
        if let Some(ed) = state.editor_for(doc) { state.select_editor(&ed); return place_cursor(&ed, line); }
        let (state, path) = (state.clone(), doc.path().to_path_buf());
        glib::spawn_future_local(async move {
            match state.open_file(&path).await {
                Ok(ed) => {
                    place_cursor(&ed, line);
                    ed.after_first_frame(|ed| ed.view().scroll_to_mark(&ed.buffer().get_insert(), 0.0, true, 0.0, 0.5));
                }
                Err(e) => state.toast(&e),
            }
        });
    }
    fn place_cursor(editor: &Editor, line: u32) {
        let doc = editor.document();
        let off = { let idx = doc.line_index(); idx.line_start(line.min(idx.line_count().saturating_sub(1))) };
        let Some(iter) = doc.iter_at_byte(off) else { return };
        let buf = editor.buffer();
        buf.place_cursor(&iter);
        editor.view().scroll_to_mark(&buf.get_insert(), 0.0, true, 0.0, 0.5);
    }
    pub fn show_changes_panel(state: &Rc<WindowState>) { state.sidebar.show_page(PAGE_CHANGES); }
    pub fn set_reading_mode(state: &Rc<WindowState>, on: bool) {
        if let Some(i) = controller(state) { i.st.borrow_mut().reading = on; }
        if let Some(a) = state.window.lookup_action("review-reading-mode").and_then(|a| a.downcast::<gio::SimpleAction>().ok()) {
            a.set_state(&on.into());
        }
        for ed in state.editors() { if let Some(r) = ed.view().review_state() { r.set_reading(on); } }
    }
    pub fn relative_name(state: &WindowState, path: &Path) -> String {
        state.workspace.root().relative(path).unwrap_or(path).display().to_string()
    }
}

fn with_rev<R>(doc: &Document, f: impl FnOnce(&FileReview) -> R) -> Option<R> {
    doc.review.borrow().as_ref().map(f)
}
fn with_rev_mut<R>(doc: &Document, f: impl FnOnce(&mut FileReview) -> R) -> Option<R> {
    doc.review.borrow_mut().as_mut().map(f)
}
fn with_tracked<R>(doc: &Document, f: impl FnOnce(&mut Tracked) -> R) -> Option<R> {
    TRACKED.with_borrow_mut(|l| {
        l.retain(|t| t.0.strong_count() > 0);
        l.iter_mut()
            .find(|t| std::ptr::eq(t.0.as_ptr(), doc))
            .map(f)
    })
}
pub fn in_turn<R>(doc: &Document, turn: u32, f: impl FnOnce() -> R) -> R {
    let prev = with_rev_mut(doc, |r| {
        let p = r.turn();
        r.set_turn(turn);
        p
    });
    let out = f();
    if let Some(p) = prev {
        with_rev_mut(doc, |r| r.set_turn(p));
    }
    out
}

async_fns! {
    async fn restore_trashed(state: Rc<WindowState>, tr: Trashed) {
        let (path, name) = (tr.1.clone(), relative_name(&state, &tr.1));
        let retry = |tr: Trashed, why: String| {
            state.toast(&format!("Cannot undo the last decision: {why}"));
            let Some(i) = controller(&state) else { return };
            let mut st = i.st.borrow_mut();
            match st.decisions.last_mut() {
                Some((n, _)) if *n > tr.0 => return,
                Some((n, ps)) if *n == tr.0 => ps.push(tr.1.clone()),
                _ => st.decisions.push((tr.0, vec![tr.1.clone()])),
            }
            Inner::push_trashed(&mut st, tr);
        };
        let t0 = std::time::Instant::now();
        while tr.3.get().is_none() && t0.elapsed() < Duration::from_secs(5) {
            glib::timeout_future(Duration::from_millis(10)).await;
        }
        let Some(done) = tr.3.get() else { return retry(tr, format!("{name} is still being moved to the trash")) };
        if state.workspace.get(&path).is_some() || (done && path.exists()) { return retry(tr, format!("{name} exists again")); }
        let created = path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| std::fs::write(&path, ""));
        if let Err(e) = created { return retry(tr, format!("{name}: {e}")); }
        let doc = match state.open_file(&path).await {
            Ok(ed) => ed.document().clone(),
            Err(e) => return state.toast(&format!("Cannot undo the last decision: {e}")),
        };
        if doc.review.borrow().is_some() || !doc.with_text(str::is_empty) {
            return state.toast(&format!("Cannot undo the last decision: {name} was edited since"));
        }
        adopt_review(&doc, tr.2);
        start_review(&doc, true);
        match undo_in(&state, &doc) {
            Some(Some(line)) => show_line(&state, &doc, line),
            Some(None) => {}
            None => state.toast(&format!("Cannot undo the last decision in {name}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_feedback_quotes_and_ex_commands() {
        assert_eq!(
            (line_span(&(2..5)), line_span(&(2..3)), line_span(&(4..4))),
            ("lines 3–5".into(), "line 3".into(), "line 5".into())
        );
        let rej = |l| ReviewEvent::Rejected {
            lines: l..l + 1,
            proposed: "a".into(),
            kept: "b".into(),
        };
        let evs = [
            rej(40),
            rej(1199),
            ReviewEvent::Accepted { lines: 2..3 },
            ReviewEvent::UndoneByUser { lines: 5..5 },
        ];
        assert_eq!(
            feedback_summary(&evs),
            "and 4 more: the user rejected 2 of your changes (lines 41–1200), accepted 1 of your changes (line 3), undid 1 of your changes (line 6)"
        );
        assert_eq!(quote("a\"b\n"), "\"a\\\"b\\n\"");
        let long = "é".repeat(FEEDBACK_QUOTE_MAX);
        assert!(quote(&long).ends_with('…') && quote(&long).len() < long.len());
        for (_, act) in EX_COMMANDS {
            assert!(
                ACCELS
                    .iter()
                    .any(|(a, _)| a.strip_prefix("win.") == Some(*act)),
                "{act} has no chord"
            );
        }
        let mut names: Vec<_> = ACCELS.iter().map(|(a, _)| *a).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), ACCELS.len());
    }
}
