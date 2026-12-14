//! "Add Citation from arXiv ID or DOI…" (`win.add-citation`).

use crate::document::DocRef;
use crate::editor::Editor;
use crate::ui::add_action;
use crate::window::WindowState;
use crate::workspace::{normalize, walk_project};
use crate::{review_ui, weak_cb};
use adw::prelude::*;
use lemma_core::{Origin, TextEdit};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;

pub const DOI_URL_ENV: &str = "LEMMA_DOI_URL";
pub const ARXIV_URL_ENV: &str = "LEMMA_ARXIV_URL";
pub const ACTION: &str = "add-citation";
const TIMEOUT: Duration = Duration::from_secs(20);
const MAX_RESPONSE: u64 = 1 << 20;

macro_rules! set {
    ($w:expr; $($m:ident($($a:expr),*)),* $(,)?) => {{ let w = $w; $(w.$m($($a),*);)* w }};
}
macro_rules! structs {
    ($($(#[$m:meta])* $vis:vis struct $n:ident { $($fv:vis $f:ident: $t:ty),* $(,)? })*) => {
        $($(#[$m])* $vis struct $n { $($fv $f: $t),* })*
    };
}
macro_rules! one_liners {
    ($($vis:vis fn $n:ident $(<$($g:tt),*>)? ($($a:tt)*) $(-> $r:ty)? { $($b:tt)* })*) => {
        $($vis fn $n $(<$($g),*>)? ($($a)*) $(-> $r)? { $($b)* })*
    };
}
macro_rules! body {
    ($($t:tt)*) => {{ $($t)* }};
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Identifier {
    Doi(String),
    Arxiv(String),
}

structs! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Endpoints { pub doi: String, pub arxiv: String }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct BibEntry { pub kind: String, pub key: String, pub fields: Vec<(String, String)> }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Added { pub key: String, pub appended: bool }
    pub struct CitationDialog { state: Weak<WindowState>, pub dialog: adw::Dialog, pub entry: adw::EntryRow, pub bibs: Vec<PathBuf>, pub bib_row: adw::ComboRow, pub cite_row: adw::SwitchRow, pub add_button: gtk::Button, spinner: adw::Spinner, error: gtk::Label, editor: Option<Weak<Editor>>, busy: Cell<bool>, closed: Cell<bool> }
}

thread_local! {
    static DIALOGS: RefCell<Vec<Rc<CitationDialog>>> = const { RefCell::new(Vec::new()) };
}

one_liners! {
    pub(crate) fn strip_version(id: &str) -> &str { let Some(i) = id.rfind('v') else { return id }; let prev = i > 0 && id.as_bytes()[i - 1].is_ascii_digit(); let tail = i + 1 < id.len() && id[i + 1..].bytes().all(|b| b.is_ascii_digit()); if prev && tail { &id[..i] } else { id } }
    pub(crate) fn http_agent(timeout: Duration, https: bool) -> ureq::Agent { ureq::Agent::config_builder().timeout_global(Some(timeout)).https_only(https).http_status_as_error(false).user_agent(concat!("Lemma/", env!("CARGO_PKG_VERSION"), " (LaTeX editor)")).build().into() }
    pub fn existing_keys(bib: &str) -> Vec<String> { lemma_syntax::scan_bib(bib).into_iter().map(|e| e.key).collect() }
    pub fn unique_key(key: &str, existing: &[String]) -> String { let taken = |k: &str| existing.iter().any(|e| e.eq_ignore_ascii_case(k)); if !taken(key) { return key.into(); } ('a'..='z').map(|c| format!("{key}{c}")).chain((2..).map(|n| format!("{key}{n}"))).find(|k| !taken(k)).unwrap_or_else(|| key.into()) }
    pub fn append_edit(bib: &str, entry: &str) -> TextEdit { let sep = if bib.trim().is_empty() || bib.ends_with("\n\n") || bib.ends_with("\n\r\n") { "" } else if bib.ends_with('\n') { "\n" } else { "\n\n" }; let t = format!("{sep}{entry}"); TextEdit::insert(bib.len(), if bib.contains("\r\n") { t.replace("\r\n", "\n").replace('\n', "\r\n") } else { t }) }
    fn xml_text(s: &str) -> String { xml_unescape(s).split_whitespace().collect::<Vec<_>>().join(" ") }
    pub fn citation_dialog(state: &WindowState) -> Option<Rc<CitationDialog>> { DIALOGS.with_borrow(|l| l.iter().find(|d| std::ptr::eq(d.state.as_ptr(), state)).cloned()) }
}

pub fn parse_identifier(input: &str) -> Result<Identifier, String> {
    body! {
        let vis: String = input.chars().filter(|c| !matches!(c, '\u{200B}'..='\u{200D}' | '\u{2060}' | '\u{FEFF}')).collect();
        let (s, low) = (vis.trim(), vis.trim().to_ascii_lowercase());
        let strip = |ps: &str| ps.split(' ').find(|p| low.starts_with(p)).map(|p| s[p.len()..].trim());
        let doi_p = "https://doi.org/ http://doi.org/ https://dx.doi.org/ http://dx.doi.org/ https://www.doi.org/ http://www.doi.org/ doi.org/ www.doi.org/ doi:";
        let ax_p = "https://arxiv.org/abs/ http://arxiv.org/abs/ https://arxiv.org/pdf/ http://arxiv.org/pdf/ https://export.arxiv.org/abs/ http://export.arxiv.org/abs/ arxiv.org/abs/ arxiv.org/pdf/ arxiv:";
        if let Some(d) = strip(doi_p) {
            return if valid_doi(d) { Ok(Identifier::Doi(d.into())) } else { Err(format!("“{d}” is not a DOI")) };
        }
        if let Some(raw) = strip(ax_p) {
            let t = raw.trim_end_matches('/');
            let id = t.strip_suffix(".pdf").or_else(|| t.strip_suffix(".PDF")).unwrap_or(t);
            return if valid_arxiv(id) { Ok(Identifier::Arxiv(id.into())) } else { Err(format!("“{id}” is not an arXiv ID")) };
        }
        if valid_doi(s) { Ok(Identifier::Doi(s.into())) }
        else if valid_arxiv(s) { Ok(Identifier::Arxiv(s.into())) }
        else { Err("Enter an arXiv ID (2301.01234) or a DOI (10.1000/xyz123)".into()) }
    }
}

fn valid_doi(s: &str) -> bool {
    body! {
        let Some((reg, suf)) = s.strip_prefix("10.").and_then(|r| r.split_once('/')) else { return false };
        let r = reg.split('.').next().unwrap_or("");
        (4..=9).contains(&r.len()) && r.bytes().all(|b| b.is_ascii_digit()) && !suf.is_empty() && !s.chars().any(char::is_whitespace)
    }
}

fn valid_arxiv(s: &str) -> bool {
    body! {
        let id = strip_version(s);
        let dig = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
        if let Some((ym, n)) = id.split_once('.') && ym.len() == 4 && (4..=5).contains(&n.len()) && dig(ym) && dig(n) { return true; }
        let Some((a, n)) = id.split_once('/') else { return false };
        let (nm, cl) = a.split_once('.').unwrap_or((a, ""));
        let uc = cl.is_empty() || (cl.len() == 2 && cl.bytes().all(|b| b.is_ascii_uppercase()));
        !nm.is_empty() && nm.bytes().all(|b| b.is_ascii_lowercase() || b == b'-') && uc && n.len() == 7 && dig(n)
    }
}

pub(crate) fn pct_encode(s: &str, slash: bool) -> String {
    body! {
        let mut out = String::with_capacity(s.len());
        for b in s.bytes() {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) || (slash && b == b'/') { out.push(b as char); }
            else { out.push_str(&format!("%{b:02X}")); }
        }
        out
    }
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            doi: "https://doi.org".into(),
            arxiv: "https://export.arxiv.org/api/query".into(),
        }
    }
}

impl Endpoints {
    pub fn from_env() -> Self {
        let d = Self::default();
        Self {
            doi: std::env::var(DOI_URL_ENV).unwrap_or(d.doi),
            arxiv: std::env::var(ARXIV_URL_ENV).unwrap_or(d.arxiv),
        }
    }
    pub fn url(&self, id: &Identifier) -> String {
        match id {
            Identifier::Doi(d) => {
                format!("{}/{}", self.doi.trim_end_matches('/'), pct_encode(d, true))
            }
            Identifier::Arxiv(a) => format!("{}?id_list={}", self.arxiv, pct_encode(a, true)),
        }
    }
}

pub fn fetch(endpoints: &Endpoints, id: &Identifier) -> Result<BibEntry, String> {
    body! {
        let url = endpoints.url(id);
        let (acc, svc) = match id { Identifier::Doi(_) => ("application/x-bibtex", "doi.org"), Identifier::Arxiv(_) => ("application/atom+xml", "arXiv") };
        let mut resp = http_agent(TIMEOUT, url.starts_with("https://")).get(&url).header("Accept", acc).call()
            .map_err(|e| format!("Cannot reach {svc}: {e}"))?;
        let st = resp.status().as_u16();
        let body = resp.body_mut().with_config().limit(MAX_RESPONSE).read_to_string()
            .map_err(|e| format!("Cannot read the answer of {svc}: {e}"))?;
        if !(200..=299).contains(&st) {
            return Err(match id {
                Identifier::Doi(d) if st == 404 => format!("No record found for DOI {d}"),
                _ => format!("{svc} answered with HTTP status {st}"),
            });
        }
        let mut entry = match id {
            Identifier::Doi(d) => parse_bibtex(&body).map_err(|e| format!("doi.org sent no BibTeX for {d}: {e}"))?,
            Identifier::Arxiv(a) => arxiv_to_bibtex(&body, a)?,
        };
        if let Some(k) = make_key(&entry) { entry.key = k; }
        Ok(entry)
    }
}

impl BibEntry {
    pub fn field(&self, name: &str) -> Option<&str> {
        body! {
            let (_, raw) = self.fields.iter().find(|(n, _)| n.eq_ignore_ascii_case(name))?;
            let (v, b) = (raw.trim(), raw.trim().as_bytes());
            let ok = b.len() >= 2 && matches!((b[0], b[b.len() - 1]), (b'{', b'}') | (b'"', b'"'));
            Some(if ok { v[1..v.len() - 1].trim() } else { v })
        }
    }
    pub fn to_bibtex(&self) -> String {
        body! {
            let w = self.fields.iter().map(|(n, _)| n.len()).max().unwrap_or(0);
            let mut out = format!("@{}{{{},\n", self.kind, self.key);
            for (k, v) in &self.fields { out.push_str(&format!("  {k:w$} = {v},\n")); }
            out.push_str("}\n"); out
        }
    }
}

pub fn parse_bibtex(text: &str) -> Result<BibEntry, String> {
    body! {
        let e = lemma_syntax::scan_bib(text).into_iter().next().ok_or("no entry")?;
        let vk = match e.kind.as_str() {
            "inproceedings" | "incollection" | "conference" => "booktitle",
            "book" | "inbook" | "proceedings" => "publisher",
            _ => "journal",
        };
        let raw = [
            ("author", e.author), ("title", e.title), (vk, e.venue), ("volume", e.volume), ("pages", e.pages),
            ("year", e.year), ("eprint", e.eprint), ("archiveprefix", e.archive_prefix), ("primaryclass", e.primary_class),
            ("doi", e.doi), ("url", e.url), ("keywords", e.keywords), ("file", e.file),
        ];
        let fields = raw.into_iter().filter_map(|(k, v)| v.map(|s| (k.into(), format!("{{{s}}}")))).collect();
        Ok(BibEntry { kind: e.kind, key: e.key, fields })
    }
}

fn has_id(hay: &str, needle: &str, allow_v: bool) -> bool {
    body! {
        let (h, n, mut from) = (hay.to_ascii_lowercase(), needle.to_ascii_lowercase(), 0);
        while let Some(i) = h[from..].find(&n) {
            let at = from + i; from = at + n.len();
            let bb = h[..at].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric() || c == '.');
            let ba = h[from..].chars().next().is_some_and(|c| (c.is_ascii_alphanumeric() || "./-_".contains(c)) && !(allow_v && c == 'v'));
            if !bb && !ba { return true; }
        }
        false
    }
}

pub fn find_duplicate(bib: &str, id: &Identifier) -> Option<String> {
    body! {
        lemma_syntax::scan_bib(bib).into_iter().find_map(|e| {
            let (vals, needle, av) = match id {
                Identifier::Doi(d) => ([e.doi, e.url], d.as_str(), false),
                Identifier::Arxiv(a) => ([e.eprint, e.url], strip_version(a), true),
            };
            vals.into_iter().flatten().any(|v| has_id(&v, needle, av)).then_some(e.key)
        })
    }
}

pub fn make_key(entry: &BibEntry) -> Option<String> {
    body! {
        let first = entry.field("author")?.split(" and ").next()?.trim();
        let last = match first.split_once(',') {
            Some((l, _)) => l.trim(),
            None => first.split_whitespace().rev().find(|w| !matches!(w.trim_end_matches('.'), "Jr" | "Sr" | "II" | "III"))?,
        };
        let last = ascii_word(last);
        let yr: String = entry.field("year").or_else(|| entry.field("date"))?.chars().filter(char::is_ascii_digit).take(4).collect();
        if last.is_empty() || yr.len() != 4 { return None; }
        let skip = "a an the on of and in for to with at by from some its is are le la les des du de sur une un der die das über uber ein eine zur zum";
        let word = entry.field("title").unwrap_or("").split_whitespace().filter(|w| !w.starts_with(['$', '\\']))
            .map(ascii_word).find(|w| !w.is_empty() && !skip.split(' ').any(|s| s == w)).unwrap_or_default();
        Some(format!("{last}{yr}{word}"))
    }
}

fn ascii_word(s: &str) -> String {
    body! {
        let fold = "àáâãäåÀÁÂÃÄÅ:a çÇčČćĆ:c èéêëÈÉÊËěĚ:e ìíîïÌÍÎÏ:i ñÑňń:n òóôõöøÒÓÔÕÖØ:o ùúûüÙÚÛÜů:u ýÿÝ:y šŠś:s žŽźż:z řŘ:r łŁ:l ß:ss æÆ:ae œŒ:oe";
        let mut out = String::new();
        for c in s.chars() {
            if c.is_ascii_alphanumeric() { out.push(c.to_ascii_lowercase()); }
            else if let Some((_, r)) = fold.split(' ').filter_map(|p| p.split_once(':')).find(|(k, _)| k.contains(c)) { out.push_str(r); }
        }
        out
    }
}

pub fn arxiv_to_bibtex(atom: &str, id: &str) -> Result<BibEntry, String> {
    body! {
        let entry = element(atom, "entry").ok_or_else(|| format!("No arXiv record for {id}"))?;
        let eid = element(entry, "id").map(xml_text).unwrap_or_default();
        if eid.contains("/api/errors") {
            let w = element(entry, "summary").map(xml_text).unwrap_or_default();
            return Err(format!("arXiv: {}", if w.is_empty() { "unknown ID" } else { &w }));
        }
        let title = element(entry, "title").map(xml_text).filter(|t| !t.is_empty()).ok_or_else(|| format!("No arXiv record for {id}"))?;
        let (mut aus, mut rest) = (vec![], entry);
        while let Some(a) = element(rest, "author") {
            if let Some(n) = element(a, "name") { aus.push(xml_text(n)); }
            rest = &rest[a.as_ptr() as usize - rest.as_ptr() as usize + a.len()..];
        }
        let yr: String = element(entry, "published").map(xml_text).unwrap_or_default().chars().take(4).collect();
        let rec = eid.rsplit_once("/abs/").map(|(_, r)| r).filter(|r| valid_arxiv(r)).unwrap_or(id);
        let ep = strip_version(rec).to_owned();
        let br = |s: &str| format!("{{{}}}", bib_text(s));
        let mut fields = vec![("author".into(), br(&aus.join(" and "))), ("title".into(), br(&title))];
        if yr.len() == 4 { fields.push(("year".into(), br(&yr))); }
        fields.push(("eprint".into(), br(&ep)));
        fields.push(("archiveprefix".into(), "{arXiv}".into()));
        for (k, v) in [
            ("primaryclass", attribute(entry, "arxiv:primary_category", "term")),
            ("doi", element(entry, "arxiv:doi").map(xml_text)),
            ("note", element(entry, "arxiv:journal_ref").map(xml_text)),
        ] {
            if let Some(s) = v.filter(|s| !s.is_empty()) { fields.push((k.into(), br(&s))); }
        }
        fields.push(("url".into(), format!("{{https://arxiv.org/abs/{ep}}}")));
        let mut out = BibEntry { kind: "misc".into(), key: format!("arXiv:{ep}"), fields };
        if let Some(k) = make_key(&out) { out.key = k; }
        Ok(out)
    }
}

fn element<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    body! {
        let (open, mut from) = (format!("<{name}"), 0);
        loop {
            let at = xml[from..].find(&open)? + from;
            let after = &xml[at + open.len()..];
            from = at + open.len();
            if !matches!(after.chars().next(), Some('>' | ' ' | '\n' | '\t' | '\r' | '/')) { continue; }
            let gt = after.find('>')?;
            if after[..gt].ends_with('/') { return Some(&after[gt..gt]); }
            let inner = &after[gt + 1..];
            return inner.find(&format!("</{name}>")).map(|e| &inner[..e]);
        }
    }
}

fn attribute(xml: &str, name: &str, attr: &str) -> Option<String> {
    body! {
        let at = xml.find(&format!("<{name}"))?;
        let tag = &xml[at..at + xml[at..].find('>')?];
        let k = format!("{attr}=");
        let v = &tag[tag.find(&k)? + k.len()..];
        let q = v.chars().next().filter(|c| matches!(c, '"' | '\''))?;
        Some(xml_unescape(&v[1..1 + v[1..].find(q)?]))
    }
}

fn xml_entity(e: &str) -> Option<char> {
    match e {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ => e
            .strip_prefix("#x")
            .or_else(|| e.strip_prefix("#X"))
            .and_then(|h| u32::from_str_radix(h, 16).ok())
            .or_else(|| e.strip_prefix('#').and_then(|d| d.parse().ok()))
            .and_then(char::from_u32),
    }
}

fn xml_unescape(s: &str) -> String {
    body! {
        let (mut out, mut rest) = (String::with_capacity(s.len()), s);
        while let Some(at) = rest.find('&') {
            out.push_str(&rest[..at]); rest = &rest[at..];
            let dec = rest.find(';').filter(|&i| i <= 10).and_then(|semi| Some((xml_entity(&rest[1..semi])?, semi + 1)));
            let (c, n) = dec.unwrap_or(('&', 1));
            out.push(c); rest = &rest[n..];
        }
        out.push_str(rest); out
    }
}

pub(crate) fn bib_text(s: &str) -> String {
    body! {
        let (mut out, mut prev, mut d, mut ok) = (String::with_capacity(s.len()), '\0', 0i32, true);
        for c in s.chars() {
            if "&%#".contains(c) && prev != '\\' { out.push('\\'); }
            out.push(c); prev = c;
            d += i32::from(c == '{') - i32::from(c == '}');
            ok &= d >= 0;
        }
        if ok && d == 0 { out } else { out.replace(['{', '}'], "") }
    }
}

pub(crate) async fn apply_bib_edit(
    st: &Rc<WindowState>,
    doc: &DocRef,
    edit: TextEdit,
    new_file: bool,
) -> Result<(), String> {
    body! {
        if let Some(cs) = doc.charset() {
            let miss = crate::saver::unwritable(&edit.text, &cs);
            if !miss.is_empty() {
                if new_file && !doc.is_open() { st.workspace.release(doc); }
                let (nm, ch) = (doc.display_name(), crate::saver::quoted_chars(&miss));
                return Err(format!("Nothing was added: {nm} is in the {cs} encoding, which cannot hold {ch} of the new entry"));
            }
        }
        review_ui::start_review(doc, new_file);
        let turn = review_ui::begin_named_change(st, "Add Citation");
        review_ui::in_turn(doc, turn, || doc.apply_edits(&[edit], Origin::Agent { call: 0 }))
            .map_err(|e| format!("Cannot add the entry to {}: {e}", doc.display_name()))?;
        review_ui::recompute(doc);
        if let Err(e) = doc.save().await {
            let nm = doc.display_name();
            if new_file && !doc.is_open() {
                review_ui::drop_review(doc); st.workspace.release(doc);
                return Err(format!("Could not create {nm}: {e}"));
            }
            return Err(format!("Added, but saving {nm} failed: {e}"));
        }
        Ok(())
    }
}

pub(crate) async fn discover_bibs(state: &WindowState, default_new: bool) -> Vec<PathBuf> {
    body! {
        let root = state.workspace.root().path().to_path_buf();
        let od = state.config.get().build.outdir.clone();
        let skip = root.join(if od.trim().is_empty() { ".build" } else { od.trim() });
        let named = state.active_editor().map(|e| e.document().with_text(named_bibs)).unwrap_or_default();
        gio::spawn_blocking(move || {
            let mut bibs: Vec<_> = walk_project(&root, &[skip], 5000, 500).files.into_iter()
                .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("bib"))).collect();
            bibs.sort_by_key(|p| {
                let st = p.file_stem().map(|s| s.to_string_lossy().into_owned());
                (!named.iter().any(|n| Some(n) == st.as_ref()), p.clone())
            });
            if default_new && bibs.is_empty() { bibs.push(root.join("references.bib")); }
            bibs
        }).await.unwrap_or_default()
    }
}

pub(crate) fn named_bibs(text: &str) -> Vec<String> {
    body! {
        let mut out = vec![];
        for cmd in ["\\bibliography{", "\\addbibresource{"] {
            let mut rest = text;
            while let Some(at) = rest.find(cmd) {
                rest = &rest[at + cmd.len()..];
                let Some(end) = rest.find('}') else { break };
                for n in rest[..end].split(',') {
                    let n = n.trim().rsplit('/').next().unwrap_or("");
                    out.push(n.strip_suffix(".bib").unwrap_or(n).into());
                }
            }
        }
        out
    }
}

pub async fn add_citation(
    state: &Rc<WindowState>,
    input: &str,
    bib: &Path,
    cite: Option<&Rc<Editor>>,
) -> Result<Added, String> {
    add_citation_unless(state, input, bib, cite, &|| false).await
}

async fn add_citation_unless(
    state: &Rc<WindowState>,
    input: &str,
    bib: &Path,
    cite: Option<&Rc<Editor>>,
    cancelled: &dyn Fn() -> bool,
) -> Result<Added, String> {
    body! {
        let (id, bib) = (parse_identifier(input)?, normalize(bib));
        let is_new = |p: &Path| state.workspace.get(p).is_none() && !p.exists();
        let existing = if is_new(&bib) { None } else { Some(state.workspace.get_or_load(&bib).await?) };
        let added = match existing.as_ref().and_then(|d| d.with_text(|t| find_duplicate(t, &id))) {
            Some(key) => Added { key, appended: false },
            None => {
                let (ep, fid) = (Endpoints::from_env(), id.clone());
                let mut entry = gio::spawn_blocking(move || fetch(&ep, &fid)).await
                    .unwrap_or_else(|_| Err("Fetching the entry failed".into()))?;
                if cancelled() { return Err("The entry arrived after the dialog was closed".into()); }
                let existing = existing.filter(|d| state.workspace.get(&bib).is_some_and(|n| Rc::ptr_eq(&n, d)));
                let new_file = existing.is_none() && is_new(&bib);
                let doc = match existing {
                    Some(d) => d,
                    None if new_file => state.workspace.create_closed(&bib),
                    None => state.workspace.get_or_load(&bib).await?,
                };
                let edit = doc.with_text(|t| match find_duplicate(t, &id) {
                    Some(k) => Err(k),
                    None => { entry.key = unique_key(&entry.key, &existing_keys(t)); Ok(append_edit(t, &entry.to_bibtex())) }
                });
                match edit {
                    Err(key) => Added { key, appended: false },
                    Ok(edit) => { apply_bib_edit(state, &doc, edit, new_file).await?; Added { key: entry.key, appended: true } }
                }
            }
        };
        if let Some(ed) = cite && ed.document().is_open() && !cancelled() {
            let buf = ed.buffer();
            buf.begin_user_action(); buf.insert_at_cursor(&format!("\\cite{{{}}}", added.key)); buf.end_user_action();
        }
        Ok(added)
    }
}

pub fn install(state: &Rc<WindowState>) {
    body! {
        add_action(&state.window, ACTION, weak_cb!(state, |st| show(&st)));
        let det = format!("win.{ACTION}");
        crate::app::describe_action(&det, "Add Citation from arXiv ID or DOI", crate::app::ShortcutGroup::Editing, None);
        state.header.menu_files.append(Some("Add _Citation from arXiv ID or DOI…"), Some(&det));
    }
}

pub fn show(state: &Rc<WindowState>) {
    body! {
        if let Some(open) = citation_dialog(state) { return open.dialog.present(Some(&state.window)); }
        let state = state.clone();
        glib::spawn_future_local(async move {
            let (ed, bibs) = (state.active_editor(), discover_bibs(&state, true).await);
            if citation_dialog(&state).is_some() || bibs.is_empty() { return; }
            let d = CitationDialog::new(&state, bibs, ed.as_ref());
            DIALOGS.with_borrow_mut(|l| l.push(d.clone()));
            d.dialog.connect_closed(|dlg| DIALOGS.with_borrow_mut(|l| l.retain(|d| { let hit = &d.dialog == dlg; if hit { d.closed.set(true); } !hit })));
            d.dialog.set_focus(Some(&d.entry));
            d.dialog.present(Some(&state.window));
        });
    }
}

impl CitationDialog {
    fn new(state: &Rc<WindowState>, bibs: Vec<PathBuf>, editor: Option<&Rc<Editor>>) -> Rc<Self> {
        body! {
            let names: Vec<_> = {
                let ws_root = state.workspace.root();
                bibs.iter().map(|p| {
                    let n = p.strip_prefix(ws_root.path()).unwrap_or(p).display().to_string();
                    if p.exists() { n } else { format!("{n} (new)") }
                }).collect()
            };
            let refs: Vec<&str> = names.iter().map(String::as_str).collect();
            let entry = set! { adw::EntryRow::new(); set_title("arXiv ID or DOI"), set_activates_default(true) };
            let bib_row = set! { adw::ComboRow::new(); set_title("Bibliography"), set_model(Some(&gtk::StringList::new(&refs))) };
            let tex_ed = editor.filter(|e| e.document().path().extension().is_some_and(|x| x.eq_ignore_ascii_case("tex")));
            let cite_row = set! { adw::SwitchRow::new(); set_title("Insert \\cite at the cursor"), set_active(tex_ed.is_some()), set_sensitive(tex_ed.is_some()) };
            let group = set! { adw::PreferencesGroup::new(); set_description(Some("The entry is fetched from doi.org or arXiv and added to the bibliography as a change to review.")), add(&entry), add(&bib_row), add(&cite_row) };
            let spinner = set! { adw::Spinner::new(); set_visible(false) };
            let error = set! { gtk::Label::new(None); set_xalign(0.0), set_wrap(true), set_visible(false), add_css_class("error") };
            let status = set! { gtk::Box::new(gtk::Orientation::Horizontal, 8); append(&spinner), append(&error) };
            let page = set! { gtk::Box::new(gtk::Orientation::Vertical, 12); set_margin_top(12), set_margin_bottom(18), set_margin_start(18), set_margin_end(18), append(&group), append(&status) };
            let add_button = set! { gtk::Button::with_mnemonic("_Add"); set_sensitive(false), add_css_class("suggested-action") };
            let header = set! { adw::HeaderBar::new(); pack_end(&add_button) };
            let toolbar = set! { adw::ToolbarView::new(); add_top_bar(&header), set_content(Some(&page)) };
            let dialog = set! { adw::Dialog::new(); set_title("Add Citation"), set_content_width(460), set_child(Some(&toolbar)), set_default_widget(Some(&add_button)) };
            let this = Rc::new(Self {
                state: Rc::downgrade(state), dialog, entry, bibs, bib_row, cite_row, add_button, spinner, error,
                editor: tex_ed.map(Rc::downgrade), busy: Cell::new(false), closed: Cell::new(false),
            });
            this.entry.connect_changed(weak_cb!(&this, |t, e| {
                t.add_button.set_sensitive(parse_identifier(&e.text()).is_ok() && !t.busy.get());
                t.show_error(None);
            }));
            this.add_button.connect_clicked(weak_cb!(&this, |t, _| t.add()));
            this
        }
    }

    one_liners! {
        pub fn bib(&self) -> Option<PathBuf> { self.bibs.get(self.bib_row.selected() as usize).cloned() }
        pub fn error_text(&self) -> Option<String> { self.error.is_visible().then(|| self.error.label().into()) }
        pub fn is_busy(&self) -> bool { self.busy.get() }
        fn show_error(&self, msg: Option<&str>) { self.error.set_visible(msg.is_some()); self.error.set_label(msg.unwrap_or("")); }
    }

    pub fn add(self: &Rc<Self>) {
        body! {
            let (Some(state), Some(bib)) = (self.state.upgrade(), self.bib()) else { return };
            let input = self.entry.text().to_string();
            if let Err(e) = parse_identifier(&input) { return self.show_error(Some(&e)); }
            if self.busy.replace(true) { return; }
            self.add_button.set_sensitive(false); self.spinner.set_visible(true); self.show_error(None);
            let ed = self.cite_row.is_active().then(|| self.editor.as_ref().and_then(Weak::upgrade)).flatten();
            let this = self.clone();
            glib::spawn_future_local(async move {
                let res = add_citation_unless(&state, &input, &bib, ed.as_ref(), &|| this.closed.get()).await;
                this.busy.set(false); this.spinner.set_visible(false); this.add_button.set_sensitive(true);
                match res {
                    Ok(added) => {
                        if !this.closed.get() { this.dialog.close(); }
                        let nm = bib.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        let msg = if added.appended { format!("Added {} to {nm}: review the new entry", added.key) }
                            else { format!("{nm} already has this entry as {}", added.key) };
                        let toast = set! { adw::Toast::new(&msg); set_use_markup(false), set_button_label(Some("_Show")) };
                        toast.connect_button_clicked(weak_cb!(&state, |st, _| {
                            let bib = bib.clone();
                            glib::spawn_future_local(async move { if let Err(e) = st.open_file(&bib).await { st.toast(&e); } });
                        }));
                        state.toasts.add_toast(toast);
                    }
                    Err(e) => this.show_error(Some(&e)),
                }
            });
        }
    }
}

#[cfg(test)]
pub(crate) fn mock_http(
    answers: Vec<(u16, &'static str, Vec<u8>)>,
) -> (String, std::sync::mpsc::Receiver<String>) {
    body! {
        use std::io::{BufRead, BufReader, Read, Write};
        let lst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (base, (tx, rx)) = (format!("http://{}", lst.local_addr().unwrap()), std::sync::mpsc::channel());
        std::thread::spawn(move || {
            for (st, ct, body) in answers {
                let Ok((mut s, _)) = lst.accept() else { return };
                let (mut r, mut seen, mut cl) = (BufReader::new(s.try_clone().unwrap()), String::new(), 0usize);
                loop {
                    let mut l = String::new();
                    if r.read_line(&mut l).unwrap_or(0) == 0 || l == "\r\n" { break; }
                    let low = l.to_ascii_lowercase();
                    if seen.is_empty() || low.starts_with("accept:") { seen.push_str(l.trim_end()); seen.push('|'); }
                    if let Some(v) = low.strip_prefix("content-length:") { cl = v.trim().parse().unwrap_or(0); }
                }
                if cl > 0 { let _ = r.read_exact(&mut vec![0u8; cl]); }
                let _ = tx.send(seen);
                let h = format!("HTTP/1.1 {st} OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = s.write_all(h.as_bytes()).and_then(|_| s.write_all(&body)).and_then(|_| s.flush());
                let _ = s.shutdown(std::net::Shutdown::Write);
            }
        });
        (base, rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CROSSREF: &str = " @article{Grothendieck_1957, title={Sur quelques points d’algèbre homologique, I}, volume={9}, DOI={10.2748/tmj/1178244839}, journal={Tohoku Mathematical Journal}, author={Grothendieck, Alexander}, year={1957}, pages={119–221} }\n";
    const ATOM: &str = r#"<?xml version="1.0" encoding="UTF-8"?><feed xmlns="http://www.w3.org/2005/Atom" xmlns:arxiv="http://arxiv.org/schemas/atom"><entry><id>http://arxiv.org/abs/2301.01234v2</id><published>2023-01-03T18:00:00Z</published><title>On the Étale Cohomology of
      Schemes &amp; Stacks with 100% $\mathbb{Z}$-coefficients</title><author><name>Jean-Pierre Müller</name></author><author><name>Ada Lovelace</name></author><arxiv:doi>10.1000/xyz</arxiv:doi><arxiv:journal_ref>J. Alg. Geom. 1 (2024)</arxiv:journal_ref><arxiv:primary_category term="math.AG" scheme="http://arxiv.org/schemas/atom"/></entry></feed>"#;

    #[test]
    fn bibimport_core_and_http() {
        body! {
            let (doi, ax) = (|s: &str| Identifier::Doi(s.into()), |s: &str| Identifier::Arxiv(s.into()));
            for p in "10.1007/BF02684778|10.1007/BF02684778; doi:10.1000/x.y(z) |10.1000/x.y(z);https://www.doi.org/10.1000/x|10.1000/x;\u{feff}10.1000/\u{200b}x|10.1000/x".split(';') {
                let (r, e) = p.split_once('|').unwrap(); assert_eq!(parse_identifier(r), Ok(doi(e)));
            }
            for p in "2301.01234|2301.01234;arXiv:2301.01234v2|2301.01234v2;math.AG/0211159v1|math.AG/0211159v1;https://arxiv.org/pdf/2301.01234v1.pdf|2301.01234v1".split(';') {
                let (r, e) = p.split_once('|').unwrap(); assert_eq!(parse_identifier(r), Ok(ax(e)));
            }
            for bad in ";hello;10.12/x;10.1000/;2301.123;doi:2301.01234;10.1000/a b".split(';') { assert!(parse_identifier(bad).is_err()); }
            assert!(Endpoints::default().url(&doi("10.1016/a(b)")).ends_with("10.1016/a%28b%29"));
            let mut e = parse_bibtex(CROSSREF).unwrap();
            e.key = make_key(&e).unwrap();
            assert_eq!((&*e.key, e.field("doi")), ("grothendieck1957quelques", Some("10.2748/tmj/1178244839")));
            assert_eq!(parse_bibtex(&e.to_bibtex()).unwrap(), e);
            assert!(parse_bibtex("<html></html>").is_err() && parse_bibtex("@a{k,t={open").is_err());
            let bib = "@article{s20, doi={10.1000/ABC}}\n@misc{J21a, eprint={2301.01234}}\n";
            let ks = existing_keys(bib);
            assert_eq!((ks.as_slice(), unique_key("S20", &ks).as_str()), (&["s20".into(), "J21a".into()][..], "S20a"));
            assert_eq!(find_duplicate(bib, &doi("10.1000/abc")).as_deref(), Some("s20"));
            assert_eq!(find_duplicate(bib, &doi("10.1000/ab")), None);
            assert_eq!(find_duplicate(bib, &ax("2301.01234v3")).as_deref(), Some("J21a"));
            assert_eq!(find_duplicate(bib, &ax("2301.0123")), None);
            let u = format!("@book{{a,publisher={{{}}}}}\n@article{{b,doi={{10.1000/y}}}}", "İ".repeat(20));
            assert_eq!(find_duplicate(&u, &doi("10.1000/Y")).as_deref(), Some("b"));
            assert_eq!(append_edit("@a{x,}\r\n", "@m{k,}\n").text, "\r\n@m{k,}\r\n");
            assert_eq!(named_bibs("\\bibliography{r, d/m}\\addbibresource{l.bib}"), ["r", "m", "l"]);
            let ae = arxiv_to_bibtex(ATOM, "2301.01234").unwrap();
            assert_eq!((&*ae.key, ae.field("eprint"), ae.field("primaryclass")), ("muller2023etale", Some("2301.01234"), Some("math.AG")));
            let odd = ATOM.replace("2301.01234v2", "a}b,c").replace("term=\"math.AG\"", "term=é\"x\"");
            let ae2 = arxiv_to_bibtex(&odd, "2301.01234").unwrap();
            assert_eq!((ae2.field("eprint"), ae2.field("primaryclass")), (Some("2301.01234"), None));
            assert!(arxiv_to_bibtex("<feed></feed>", "1").is_err());

            let (base, rx) = mock_http(vec![
                (200, "application/x-bibtex", CROSSREF.as_bytes().to_vec()), (404, "text/plain", b"No".to_vec()),
                (200, "application/atom+xml", ATOM.as_bytes().to_vec()), (500, "text/plain", b"err".to_vec()),
            ]);
            let ep = Endpoints { doi: base.clone(), arxiv: format!("{base}/api/query") };
            assert_eq!(fetch(&ep, &doi("10.2748/tmj/1178244839")).unwrap().key, "grothendieck1957quelques");
            let req = rx.recv().unwrap();
            assert!(req.contains("GET /10.2748/tmj/1178244839 ") && req.contains("application/x-bibtex"));
            assert!(fetch(&ep, &doi("10.1000/none")).unwrap_err().contains("No record found"));
            assert_eq!(fetch(&ep, &ax("2301.01234")).unwrap().key, "muller2023etale");
            let _ = rx.recv().unwrap();
            assert!(rx.recv().unwrap().contains("GET /api/query?id_list=2301.01234 "));
            assert!(fetch(&ep, &ax("2301.01234")).unwrap_err().contains("500"));
        }
    }
}
