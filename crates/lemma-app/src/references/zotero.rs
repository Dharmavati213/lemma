//! On-demand Zotero 7 Local API / Better BibTeX JSON-RPC client, attachment resolver,
//! arXiv PDF downloader, and BibTeX formatter.

use crate::bibimport::{self, BibEntry, Identifier, http_agent, pct_encode};
use crate::fsutil::write_atomic_private;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const ZOTERO_API_URL_ENV: &str = "LEMMA_ZOTERO_API_URL";
pub const ARXIV_PDF_URL_ENV: &str = "LEMMA_ARXIV_PDF_URL";
pub const DEFAULT_ZOTERO_API_URL: &str = "http://127.0.0.1:23119";
pub const DEFAULT_ARXIV_PDF_URL: &str = "https://arxiv.org/pdf";

const ZOTERO_TIMEOUT: Duration = Duration::from_secs(3);
const ARXIV_PDF_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ZOTERO_JSON: u64 = 16 << 20;
const MAX_ARXIV_PDF: u64 = 50 << 20;
const NOT_RUNNING: &str = "Zotero is not running locally (enable 'Allow other applications on this computer to communicate with Zotero' in Zotero Settings → Advanced)";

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

structs! {
    #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(default)]
    pub struct ZoteroItem { pub key: String, pub citekey: Option<String>, pub kind: String, pub title: String, pub authors: String, pub year: Option<String>, pub venue: Option<String>, pub doi: Option<String>, pub arxiv: Option<String>, pub url: Option<String>, pub tags: Vec<String>, pub pdf_path: Option<PathBuf> }
}

one_liners! {
    fn env_or(var: &str, fb: &str) -> String { std::env::var(var).ok().map(|s| s.trim().into()).filter(|s: &String| !s.is_empty()).unwrap_or_else(|| fb.into()) }
    pub fn zotero_api_url() -> String { env_or(ZOTERO_API_URL_ENV, DEFAULT_ZOTERO_API_URL) }
    pub fn arxiv_pdf_url() -> String { env_or(ARXIV_PDF_URL_ENV, DEFAULT_ARXIV_PDF_URL) }
    pub fn default_zotero_dir() -> PathBuf { home_dir().unwrap_or_default().join("Zotero") }
    pub(super) fn home_dir() -> Option<PathBuf> { std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from) }
    pub(super) fn is_pdf(p: &Path) -> bool { p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("pdf")) }
    pub(super) fn arxiv_from_url(url: &str) -> Option<String> { let l = url.to_ascii_lowercase(); (l.contains("arxiv.org/abs/") || l.contains("arxiv.org/pdf/")).then(|| normalize_arxiv_id(url))? }
    pub fn download_arxiv_pdf(arxiv_id: &str, dest_dir: &Path) -> Result<PathBuf, String> { download_arxiv_pdf_from(&arxiv_pdf_url(), arxiv_id, dest_dir) }
    pub fn normalize_doi(raw: &str) -> Option<String> { match bibimport::parse_identifier(raw) { Ok(Identifier::Doi(d)) => Some(d), _ => None } }
    pub fn normalize_arxiv_id(raw: &str) -> Option<String> { clean_arxiv(raw).map(|c| bibimport::strip_version(&c).into()) }
    fn clean_arxiv(raw: &str) -> Option<String> { match bibimport::parse_identifier(raw) { Ok(Identifier::Arxiv(a)) => Some(a), _ => None } }
    fn sf<'a>(obj: &'a Value, k: &str) -> Option<&'a str> { obj.get(k).and_then(Value::as_str) }
    fn first_str(obj: &Value, keys: &str) -> Option<String> { keys.split(' ').find_map(|k| sf(obj, k)).map(|s| s.trim().into()).filter(|s: &String| !s.is_empty()) }
    fn read_json(mut resp: ureq::http::Response<ureq::Body>, what: &str) -> Result<Value, String> { let body = resp.body_mut().with_config().limit(MAX_ZOTERO_JSON).read_to_string().map_err(|e| format!("Cannot read {what} response: {e}"))?; serde_json::from_str(&body).map_err(|e| format!("Invalid {what} JSON: {e}")) }
    fn extra_field(extra: &str, labels: &str) -> Option<String> { extra.lines().find_map(|line| { let (lhs, rhs) = line.split_once(':')?; let v = rhs.trim(); (!v.is_empty() && labels.split('|').any(|l| lhs.trim().eq_ignore_ascii_case(l))).then(|| v.into()) }) }
    fn extract_year(s: &str) -> Option<String> { s.as_bytes().windows(4).find_map(|w| { let y = w.iter().all(u8::is_ascii_digit).then(|| std::str::from_utf8(w).ok()?.parse::<u32>().ok())??; (1000..=2999).contains(&y).then(|| y.to_string()) }) }
}

pub fn fetch_local_items(
    base_url: &str,
    zdir: &Path,
    query: Option<&str>,
) -> Result<Vec<ZoteroItem>, String> {
    body! {
        let base = base_url.trim_end_matches('/');
        let mut url = format!("{base}/api/users/0/items/top?limit=100&format=json");
        if let Some(q) = query.map(str::trim).filter(|q| !q.is_empty()) { url.push_str(&format!("&q={}", pct_encode(q, false))); }
        let resp = http_agent(ZOTERO_TIMEOUT, url.starts_with("https://")).get(&url)
            .header("Accept", "application/json").header("Zotero-API-Version", "3").call()
            .map_err(|_| NOT_RUNNING.to_owned())?;
        match resp.status().as_u16() {
            403 => return Err("Zotero local API access is disabled (enable 'Allow other applications on this computer to communicate with Zotero' in Zotero Settings → Advanced)".into()),
            404 => { drop(resp); return fetch_bbt_items(base, zdir, query.unwrap_or("")).map_err(|_| NOT_RUNNING.into()); }
            s if !(200..=299).contains(&s) => return Err(format!("Zotero local API returned HTTP status {s}")),
            _ => {}
        }
        let root = read_json(resp, "Zotero")?;
        let arr = root.as_array().ok_or("Unexpected Zotero JSON shape (expected array)")?;
        Ok(arr.iter().filter_map(|o| parse_item(o, zdir, false)).collect())
    }
}

pub fn fetch_bbt_items(
    base_url: &str,
    zdir: &Path,
    query: &str,
) -> Result<Vec<ZoteroItem>, String> {
    body! {
        let url = format!("{}/better-bibtex/json-rpc", base_url.trim_end_matches('/'));
        let payload = serde_json::json!({ "jsonrpc": "2.0", "method": "item.search", "params": [query.trim()], "id": 1 });
        let bytes = serde_json::to_vec(&payload).map_err(|e| format!("Cannot encode JSON-RPC request: {e}"))?;
        let resp = http_agent(ZOTERO_TIMEOUT, url.starts_with("https://")).post(&url)
            .header("Content-Type", "application/json").header("Accept", "application/json").send(&bytes[..])
            .map_err(|_| NOT_RUNNING.to_owned())?;
        let st = resp.status().as_u16();
        if !(200..=299).contains(&st) { return Err(format!("Better BibTeX JSON-RPC returned HTTP status {st}")); }
        let root = read_json(resp, "Better BibTeX")?;
        if let Some(err) = root.get("error").filter(|e| !e.is_null()) {
            return Err(format!("Better BibTeX: {}", sf(err, "message").unwrap_or("JSON-RPC error")));
        }
        let arr = root.get("result").and_then(Value::as_array).ok_or("Unexpected Better BibTeX response (missing result array)")?;
        Ok(arr.iter().filter_map(|o| parse_item(o, zdir, true)).collect())
    }
}

fn parse_item(obj: &Value, zdir: &Path, bbt: bool) -> Option<ZoteroItem> {
    body! {
        let d = if bbt { obj } else { obj.get("data").unwrap_or(obj) };
        let itype = sf(d, if bbt { "type" } else { "itemType" }).unwrap_or("misc");
        if !bbt && matches!(itype, "note" | "annotation" | "attachment") { return None; }
        let ex = sf(d, "extra").unwrap_or("");
        let citekey = first_str(d, if bbt { "citekey citation-key id" } else { "citationKey citekey" })
            .or_else(|| (!bbt).then(|| extra_field(ex, "citation key|tex.citationkey|bibtex")).flatten());
        let key = if bbt { first_str(obj, "itemKey key").or_else(|| citekey.clone())? }
            else { sf(obj, "key").or_else(|| sf(d, "key")).filter(|s| !s.is_empty())?.into() };
        let authors = if bbt {
            fmt_creators(obj.get("author"), ("literal", "given", "family"), false)
                .or_else(|| fmt_creators(obj.get("editor"), ("literal", "given", "family"), false))
        } else {
            fmt_creators(d.get("creators"), ("name", "firstName", "lastName"), true)
                .or_else(|| obj.get("meta").and_then(|m| first_str(m, "creatorSummary")))
        }.unwrap_or_default();
        let year = if bbt {
            obj.get("issued").and_then(|v| v.get("date-parts")?.as_array()?.first()?.as_array()?.first())
                .and_then(|y| y.as_i64().map(|n| n.to_string()).or_else(|| y.as_str().map(str::to_owned)))
                .and_then(|s| extract_year(&s))
                .or_else(|| sf(obj, "year").and_then(extract_year))
        } else {
            obj.get("meta").and_then(|m| sf(m, "parsedDate")).and_then(extract_year)
                .or_else(|| sf(d, "date").and_then(extract_year))
        };
        let vkeys = if bbt { "container-title publisher" }
            else { "publicationTitle proceedingsTitle conferenceName bookTitle university institution publisher repository" };
        let doi = first_str(d, "DOI doi").and_then(|s| normalize_doi(&s))
            .or_else(|| (!bbt).then(|| extra_field(ex, "doi").and_then(|s| normalize_doi(&s))).flatten());
        let url = first_str(d, "url URL");
        let arxiv = if bbt { sf(obj, "eprint").and_then(normalize_arxiv_id) } else {
            extra_field(ex, "arxiv").and_then(|s| normalize_arxiv_id(&s)).or_else(|| {
                sf(d, "archive").is_some_and(|a| a.eq_ignore_ascii_case("arxiv"))
                    .then(|| sf(d, "archiveLocation").and_then(normalize_arxiv_id))?
            })
        }.or_else(|| url.as_deref().and_then(arxiv_from_url));
        let pdf_path = if bbt { resolve_bbt_pdf(obj, zdir) } else { resolve_api_pdf(obj, d, &key, zdir) };
        Some(ZoteroItem {
            key, citekey, kind: bibtex_kind(itype).into(), title: sf(d, "title").unwrap_or("").trim().into(),
            authors, year, venue: first_str(d, vkeys), doi, arxiv, url, tags: parse_tags(d.get("tags")), pdf_path,
        })
    }
}

pub fn resolve_zotero_attachment(
    raw: &str,
    bib_dir: Option<&Path>,
    zdir: &Path,
) -> Option<PathBuf> {
    body! {
        let trimmed = raw.trim();
        if trimmed.is_empty() { return None; }
        let (mut pdfs, mut others) = (vec![], vec![]);
        for ps in lemma_syntax::parse_bib_file_field(trimmed) {
            let res = resolve_single_path(&ps, bib_dir, zdir);
            if ps.to_ascii_lowercase().ends_with(".pdf") || res.iter().any(|p| is_pdf(p)) { pdfs.extend(res); } else { others.extend(res); }
        }
        pdfs.iter().find(|p| p.is_file()).or_else(|| others.iter().find(|p| p.is_file()))
            .or_else(|| pdfs.first()).or_else(|| others.first()).cloned()
    }
}

fn sorted_pdfs(dir: &Path) -> Vec<PathBuf> {
    body! {
        let Ok(rd) = std::fs::read_dir(dir) else { return vec![] };
        let mut ps: Vec<_> = rd.flatten().filter_map(|e| { let p = e.path(); (e.file_type().ok()?.is_file() && is_pdf(&p)).then_some(p) }).collect();
        ps.sort(); ps
    }
}

pub fn scan_zotero_storage_pdfs(zdir: &Path, limit: usize) -> Vec<PathBuf> {
    body! {
        if limit == 0 { return vec![]; }
        let Ok(rd) = std::fs::read_dir(zdir.join("storage")) else { return vec![] };
        let mut dirs: Vec<_> = rd.flatten().filter_map(|e| e.file_type().ok()?.is_dir().then(|| e.path())).collect();
        dirs.sort();
        let mut out = vec![];
        for d in dirs {
            if out.len() >= limit { break; }
            out.extend(sorted_pdfs(&d).into_iter().take(limit - out.len()));
        }
        out
    }
}

pub fn download_arxiv_pdf_from(
    base: &str,
    arxiv_id: &str,
    dest_dir: &Path,
) -> Result<PathBuf, String> {
    body! {
        let clean = clean_arxiv(arxiv_id).ok_or_else(|| format!("“{}” is not a valid arXiv ID", arxiv_id.trim()))?;
        let url = format!("{}/{clean}.pdf", base.trim_end_matches('/'));
        let mut resp = http_agent(ARXIV_PDF_TIMEOUT, url.starts_with("https://")).get(&url)
            .header("Accept", "application/pdf").call().map_err(|e| format!("Cannot download arXiv PDF for {clean}: {e}"))?;
        let st = resp.status().as_u16();
        if !(200..=299).contains(&st) { return Err(format!("arXiv returned HTTP status {st} for {clean}.pdf")); }
        let bytes = resp.body_mut().with_config().limit(MAX_ARXIV_PDF).read_to_vec()
            .map_err(|e| format!("Cannot read arXiv PDF for {clean}: {e}"))?;
        if !bytes.starts_with(b"%PDF-") {
            return Err(format!("arXiv did not return a valid PDF for {clean} (missing %PDF- header)"));
        }
        let stem: String = clean.chars().map(|c| if c.is_ascii_alphanumeric() || ".-_".contains(c) { c } else { '_' }).collect();
        let stem = stem.trim_matches('.');
        let dest = dest_dir.join(format!("{}.pdf", if stem.is_empty() { "paper" } else { stem }));
        write_atomic_private(&dest, &bytes).map_err(|e| format!("Cannot save PDF to {}: {e}", dest.display()))?;
        Ok(dest)
    }
}

pub fn item_to_bibtex(item: &ZoteroItem) -> String {
    body! {
        let kind = bibtex_kind(&item.kind);
        let br = |s: &str| format!("{{{}}}", bibimport::bib_text(s.trim()));
        let mut fields = vec![];
        let mut push = |k: &str, v: &str| if !v.trim().is_empty() { fields.push((k.into(), br(v))); };
        push("author", &item.authors);
        push("title", &item.title);
        let vk = match kind {
            "article" => "journal", "inproceedings" | "incollection" => "booktitle", "book" => "publisher",
            "phdthesis" | "mastersthesis" => "school", "techreport" => "institution", _ => "howpublished",
        };
        for (k, v) in [(vk, &item.venue), ("year", &item.year), ("doi", &item.doi), ("url", &item.url)] {
            if let Some(s) = v.as_deref() { push(k, s); }
        }
        if let Some(a) = item.arxiv.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            push("eprint", a);
            push("archiveprefix", "arXiv");
        }
        let kw: Vec<_> = item.tags.iter().map(|t| t.trim()).filter(|t| !t.is_empty()).collect();
        push("keywords", &kw.join(", "));
        let san = |s: &str| -> String { s.chars().filter(|c| !c.is_whitespace() && !",{}()@\\".contains(*c)).collect() };
        let mut entry = BibEntry { kind: kind.into(), key: String::new(), fields };
        entry.key = item.citekey.as_deref().map(san).filter(|k| !k.is_empty())
            .or_else(|| bibimport::make_key(&entry))
            .unwrap_or_else(|| { let fb = san(&item.key); if fb.is_empty() { "reference".into() } else { fb } });
        entry.to_bibtex()
    }
}

fn fmt_creators(
    val: Option<&Value>,
    (lit, first, last): (&str, &str, &str),
    auth_only: bool,
) -> Option<String> {
    body! {
        let arr = val?.as_array()?;
        let one = |c: &Value| -> Option<String> {
            if let Some(n) = sf(c, lit).map(str::trim).filter(|s| !s.is_empty()) { return Some(n.into()); }
            let (f, l) = (sf(c, first).map(str::trim).unwrap_or(""), sf(c, last).map(str::trim).unwrap_or(""));
            match (f.is_empty(), l.is_empty()) {
                (false, false) => Some(format!("{f} {l}")), (true, false) => Some(l.into()),
                (false, true) => Some(f.into()), (true, true) => None,
            }
        };
        if auth_only {
            let aus: Vec<_> = arr.iter().filter(|c| sf(c, "creatorType").is_none_or(|t| t == "author")).filter_map(one).collect();
            if !aus.is_empty() { return Some(aus.join(" and ")); }
        }
        let all: Vec<_> = arr.iter().filter_map(one).collect();
        (!all.is_empty()).then(|| all.join(" and "))
    }
}

fn parse_tags(val: Option<&Value>) -> Vec<String> {
    body! {
        let (mut seen, mut out) = (HashSet::new(), vec![]);
        for item in val.and_then(Value::as_array).into_iter().flatten() {
            let raw = item.as_str().or_else(|| sf(item, "tag")).map(str::trim);
            if let Some(t) = raw.filter(|s| !s.is_empty()) && seen.insert(t.to_ascii_lowercase()) { out.push(t.into()); }
        }
        out
    }
}

fn resolve_bbt_pdf(obj: &Value, zdir: &Path) -> Option<PathBuf> {
    body! {
        obj.get("attachments").and_then(Value::as_array).and_then(|atts| {
            atts.iter().find_map(|a| {
                let raw = sf(a, "path")?;
                let ok = sf(a, "contentType").is_none_or(|c| c.eq_ignore_ascii_case("application/pdf")) || raw.to_ascii_lowercase().ends_with(".pdf");
                ok.then(|| resolve_zotero_attachment(raw, None, zdir))?
            })
        }).or_else(|| sf(obj, "file").and_then(|f| resolve_zotero_attachment(f, None, zdir)))
    }
}

fn resolve_api_pdf(obj: &Value, data: &Value, key: &str, zdir: &Path) -> Option<PathBuf> {
    body! {
        if let Some(att) = obj.get("links").and_then(|l| l.get("attachment"))
            && sf(att, "attachmentType").is_none_or(|t| t.eq_ignore_ascii_case("application/pdf"))
            && let Some(ak) = sf(att, "href").and_then(|h| h.trim_end_matches('/').rsplit('/').next()).filter(|s| !s.is_empty())
            && let Some(p) = find_pdf_in_storage(zdir, ak, sf(att, "title"))
        {
            return Some(p);
        }
        sf(data, "file").and_then(|f| resolve_zotero_attachment(f, None, zdir))
            .or_else(|| find_pdf_in_storage(zdir, key, None))
    }
}

fn find_pdf_in_storage(zdir: &Path, key: &str, pref: Option<&str>) -> Option<PathBuf> {
    body! {
        if key.contains(['/', '\\']) || key.contains("..") { return None; }
        let dir = zdir.join("storage").join(key);
        if let Some(n) = pref.map(str::trim).filter(|n| !n.is_empty()) {
            let p = dir.join(n);
            if p.is_file() && is_pdf(&p) { return Some(p); }
        }
        sorted_pdfs(&dir).into_iter().next()
    }
}

fn resolve_single_path(raw: &str, bib_dir: Option<&Path>, zdir: &Path) -> Vec<PathBuf> {
    body! {
        let s = raw.trim();
        let s = s.strip_prefix("file://").map(pct_decode).unwrap_or_else(|| s.into());
        if let Some(rel) = s.strip_prefix("storage:").map(|r| r.trim_start_matches(['/', '\\'])) {
            if rel.is_empty() { return vec![]; }
            let mut out = vec![zdir.join("storage").join(rel)];
            if !rel.contains(['/', '\\']) && let Ok(rd) = std::fs::read_dir(zdir.join("storage"))
                && let Some(p) = rd.flatten().map(|e| e.path().join(rel)).find(|p| p.is_file())
            {
                out.push(p);
            }
            return out;
        }
        if let Some(rel) = s.strip_prefix("attachments:").map(|r| r.trim_start_matches(['/', '\\'])) {
            let mut out: Vec<_> = bib_dir.map(|d| d.join(rel)).into_iter().collect();
            out.push(zdir.join("storage").join(rel));
            return out;
        }
        if let Some(rest) = s.strip_prefix("~/") && let Some(home) = home_dir() { return vec![home.join(rest)]; }
        let p = PathBuf::from(&s);
        if p.is_absolute() { return vec![p]; }
        let mut out: Vec<_> = bib_dir.map(|d| d.join(&p)).into_iter().collect();
        out.push(zdir.join(&p)); out
    }
}

fn bibtex_kind(k: &str) -> &'static str {
    match k.trim().to_ascii_lowercase().as_str() {
        "journalarticle" | "article-journal" | "article" => "article",
        "conferencepaper" | "paper-conference" | "inproceedings" => "inproceedings",
        "book" => "book",
        "booksection" | "chapter" | "incollection" => "incollection",
        "inbook" => "inbook",
        "thesis" | "phdthesis" => "phdthesis",
        "mastersthesis" => "mastersthesis",
        "report" | "techreport" => "techreport",
        "webpage" | "blogpost" | "online" => "online",
        "unpublished" => "unpublished",
        _ => "misc",
    }
}

fn pct_decode(s: &str) -> String {
    body! {
        let (b, mut out, mut i) = (s.as_bytes(), Vec::with_capacity(s.len()), 0);
        while i < b.len() {
            if b[i] == b'%' && i + 2 < b.len() && let Ok(h) = std::str::from_utf8(&b[i + 1..i + 3]) && let Ok(v) = u8::from_str_radix(h, 16) {
                out.push(v); i += 3; continue;
            }
            out.push(b[i]); i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bibimport::mock_http;

    #[test]
    fn zotero_bbt_storage_download_and_bibtex() {
        body! {
            let dir = tempfile::tempdir().unwrap();
            let pdf = dir.path().join("storage/ATTACH99/paper.pdf");
            let _ = std::fs::create_dir_all(pdf.parent().unwrap());
            std::fs::write(&pdf, b"%PDF-1.7\n").unwrap();
            let z7 = r#"[{"key":"I1","links":{"attachment":{"href":"http://x/items/ATTACH99","attachmentType":"application/pdf","title":"paper.pdf"}},"meta":{"parsedDate":"1905-06-30"},"data":{"key":"I1","itemType":"journalArticle","title":"Electrodynamics","creators":[{"creatorType":"author","firstName":"Albert","lastName":"Einstein"}],"publicationTitle":"Annalen","DOI":"10.1002/andp.19053221004","extra":"Citation Key: einstein1905\narXiv: 2301.01234v2","tags":[{"tag":"physics"},{"tag":"Physics"},{"tag":"relativity"}]}},{"key":"N2","data":{"itemType":"note"}}]"#;
            let bbt = r#"{"jsonrpc":"2.0","id":1,"result":[{"citekey":"knuth1984tex","type":"book","title":"The TeXbook","author":[{"given":"Donald E.","family":"Knuth"}],"issued":{"date-parts":[[1984]]},"publisher":"AW"}]}"#;
            let (base, rx) = mock_http(vec![
                (200, "application/json", z7.as_bytes().to_vec()),
                (404, "text/plain", b"no".to_vec()),
                (200, "application/json", bbt.as_bytes().to_vec()),
            ]);
            let items = fetch_local_items(&base, dir.path(), Some("einstein")).unwrap();
            assert!(rx.recv().unwrap().contains("q=einstein "));
            let it = &items[0];
            assert_eq!((items.len(), &*it.key, it.citekey.as_deref()), (1, "I1", Some("einstein1905")));
            assert_eq!((&*it.authors, it.arxiv.as_deref(), it.pdf_path.as_deref()), ("Albert Einstein", Some("2301.01234"), Some(pdf.as_path())));
            assert_eq!(it.tags, ["physics", "relativity"]);
            let bi = fetch_local_items(&base, dir.path(), Some("knuth")).unwrap();
            assert_eq!((bi.len(), bi[0].citekey.as_deref(), &*bi[0].authors), (1, Some("knuth1984tex"), "Donald E. Knuth"));
            let cl = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = cl.local_addr().unwrap();
            drop(cl);
            assert!(fetch_local_items(&format!("http://{addr}"), dir.path(), None).unwrap_err().contains("not running"));
            assert_eq!(resolve_zotero_attachment("storage:ATTACH99/paper.pdf", None, dir.path()), Some(pdf.clone()));
            let jab = format!("S:p.html:text/html;Full:{}:application/pdf", pdf.display());
            assert_eq!(resolve_zotero_attachment(&jab, None, dir.path()), Some(pdf.clone()));
            assert_eq!(scan_zotero_storage_pdfs(dir.path(), 10), vec![pdf]);
            let dest = dir.path().join("pdfs");
            let (dl, drx) = mock_http(vec![
                (200, "application/pdf", b"%PDF-1.7\nbody".to_vec()),
                (200, "text/html", b"<html>limit</html>".to_vec()),
                (404, "text/plain", b"no".to_vec()),
            ]);
            let sv = download_arxiv_pdf_from(&dl, "arXiv:math/0211159v1", &dest).unwrap();
            assert!(drx.recv().unwrap().starts_with("GET /math/0211159v1.pdf HTTP/1.1|"));
            assert_eq!(sv, dest.join("math_0211159v1.pdf"));
            assert!(download_arxiv_pdf_from(&dl, "2301.01234", &dest).unwrap_err().contains("%PDF-"));
            assert!(download_arxiv_pdf_from(&dl, "2301.99999", &dest).unwrap_err().contains("404"));
            assert!(download_arxiv_pdf_from(&dl, "../etc/passwd", &dest).unwrap_err().contains("not a valid"));
            let bib = item_to_bibtex(&ZoteroItem {
                key: "Z".into(), kind: "journalArticle".into(), title: "Schemes & Stacks: 100% Pure".into(),
                authors: "Jean-Pierre Müller and Ada Lovelace".into(), year: Some("2024".into()),
                venue: Some("JAG".into()), doi: Some("10.1000/xyz".into()), arxiv: Some("2301.01234".into()),
                tags: vec!["algebra".into()], ..Default::default()
            });
            assert!(bib.starts_with("@article{muller2024schemes,\n") && bib.contains("Schemes \\& Stacks: 100\\% Pure"));
        }
    }
}
