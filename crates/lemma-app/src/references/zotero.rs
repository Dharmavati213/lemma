//! On-demand Zotero 7 Local API & Better BibTeX JSON-RPC client, Zotero storage path resolver,
//! arXiv PDF downloader, and BibTeX formatter.
//!
//! No network call is ever performed automatically: callers invoke [`fetch_local_items`],
//! [`fetch_bbt_items`], or [`download_arxiv_pdf`] only in response to an explicit user action.
//! Tests override the endpoints via [`ZOTERO_API_URL_ENV`] / [`ARXIV_PDF_URL_ENV`] or pass a
//! local mock server URL directly.

use crate::fsutil::write_atomic_private;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Environment variable overriding the local Zotero API base URL (tests / custom port).
pub const ZOTERO_API_URL_ENV: &str = "LEMMA_ZOTERO_API_URL";
/// Environment variable overriding the arXiv PDF base URL (tests / mirror).
pub const ARXIV_PDF_URL_ENV: &str = "LEMMA_ARXIV_PDF_URL";

/// Default Zotero 7 local HTTP server base URL.
pub const DEFAULT_ZOTERO_API_URL: &str = "http://127.0.0.1:23119";
/// Default arXiv PDF download base URL.
pub const DEFAULT_ARXIV_PDF_URL: &str = "https://arxiv.org/pdf";

/// Short timeout for local Zotero API requests on localhost.
const ZOTERO_TIMEOUT: Duration = Duration::from_secs(3);
/// Timeout for downloading a PDF from arXiv.
const ARXIV_PDF_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum JSON payload accepted from local Zotero (16 MiB).
const MAX_ZOTERO_JSON_BYTES: u64 = 16 << 20;
/// Maximum PDF size accepted from arXiv (50 MiB).
const MAX_ARXIV_PDF_BYTES: u64 = 50 << 20;

const ZOTERO_NOT_RUNNING_MSG: &str = "Zotero is not running locally (enable 'Allow other applications on this computer to communicate with Zotero' in Zotero Settings → Advanced)";

/// Effective Zotero API base URL (`LEMMA_ZOTERO_API_URL`, or [`DEFAULT_ZOTERO_API_URL`]).
pub fn zotero_api_url() -> String {
    std::env::var(ZOTERO_API_URL_ENV)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_ZOTERO_API_URL.to_owned())
}

/// Effective arXiv PDF base URL (`LEMMA_ARXIV_PDF_URL`, or [`DEFAULT_ARXIV_PDF_URL`]).
pub fn arxiv_pdf_url() -> String {
    std::env::var(ARXIV_PDF_URL_ENV)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_ARXIV_PDF_URL.to_owned())
}

/// Default Zotero data directory (`~/Zotero`).
pub fn default_zotero_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
        .join("Zotero")
}

/// A bibliographic reference fetched from a local Zotero instance.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ZoteroItem {
    pub key: String,
    pub citekey: Option<String>,
    pub kind: String,
    pub title: String,
    pub authors: String,
    pub year: Option<String>,
    pub venue: Option<String>,
    pub doi: Option<String>,
    pub arxiv: Option<String>,
    pub url: Option<String>,
    pub tags: Vec<String>,
    pub pdf_path: Option<PathBuf>,
}

/// Fetches top-level items from the local Zotero 7 API at `base_url`, resolving PDF attachments
/// against `zotero_dir/storage/`. Falls back to Better BibTeX JSON-RPC if `/api/users/0/...`
/// returns HTTP 404 (e.g. Zotero 6 with BBT).
///
/// **Blocking** (local HTTP): call from a worker thread.
pub fn fetch_local_items(
    base_url: &str,
    zotero_dir: &Path,
    query: Option<&str>,
) -> Result<Vec<ZoteroItem>, String> {
    let base = base_url.trim_end_matches('/');
    let mut url = format!("{base}/api/users/0/items/top?limit=100&format=json");
    if let Some(q) = query.map(str::trim).filter(|q| !q.is_empty()) {
        url.push_str("&q=");
        url.push_str(&percent_encode_query(q));
    }

    let agent = http_agent(ZOTERO_TIMEOUT, url.starts_with("https://"));
    let mut response = agent
        .get(&url)
        .header("Accept", "application/json")
        .header("Zotero-API-Version", "3")
        .call()
        .map_err(|_| ZOTERO_NOT_RUNNING_MSG.to_owned())?;

    let status = response.status().as_u16();
    if status == 403 {
        return Err(
            "Zotero local API access is disabled (enable 'Allow other applications on this computer to communicate with Zotero' in Zotero Settings → Advanced)"
                .into(),
        );
    }
    if status == 404 {
        drop(response);
        if let Ok(items) = fetch_bbt_items(base, zotero_dir, query.unwrap_or("")) {
            return Ok(items);
        }
        return Err(ZOTERO_NOT_RUNNING_MSG.to_owned());
    }
    if !(200..=299).contains(&status) {
        return Err(format!("Zotero local API returned HTTP status {status}"));
    }

    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_ZOTERO_JSON_BYTES)
        .read_to_string()
        .map_err(|e| format!("Cannot read Zotero response: {e}"))?;

    parse_zotero_api_items(&body, zotero_dir)
}

/// Queries Better BibTeX's local JSON-RPC endpoint (`POST {base_url}/better-bibtex/json-rpc`)
/// using `item.search`.
///
/// **Blocking** (local HTTP): call from a worker thread.
pub fn fetch_bbt_items(
    base_url: &str,
    zotero_dir: &Path,
    query: &str,
) -> Result<Vec<ZoteroItem>, String> {
    let url = format!("{}/better-bibtex/json-rpc", base_url.trim_end_matches('/'));
    let payload = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "item.search",
        "params": [query.trim()],
        "id": 1
    });
    let body_bytes =
        serde_json::to_vec(&payload).map_err(|e| format!("Cannot encode JSON-RPC request: {e}"))?;

    let agent = http_agent(ZOTERO_TIMEOUT, url.starts_with("https://"));
    let mut response = agent
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .send(&body_bytes[..])
        .map_err(|_| ZOTERO_NOT_RUNNING_MSG.to_owned())?;

    let status = response.status().as_u16();
    if !(200..=299).contains(&status) {
        return Err(format!(
            "Better BibTeX JSON-RPC returned HTTP status {status}"
        ));
    }

    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_ZOTERO_JSON_BYTES)
        .read_to_string()
        .map_err(|e| format!("Cannot read Better BibTeX response: {e}"))?;

    parse_bbt_rpc_items(&body, zotero_dir)
}

/// Resolves a Zotero or BibTeX `file` attachment path to a local filesystem path.
///
/// Handles:
/// - `storage:ABCD1234/file.pdf` → `zotero_dir/storage/ABCD1234/file.pdf`
/// - JabRef / Better BibTeX semicolon-separated entries (`Description:path:mime`)
/// - `file://` URIs and leading `~/`
/// - Absolute paths directly, or relative paths against `bib_dir` then `zotero_dir`
///
/// Prefers PDF entries and paths that exist on disk; falls back to the primary resolved path when
/// no candidate exists on disk yet.
pub fn resolve_zotero_attachment(
    raw: &str,
    bib_dir: Option<&Path>,
    zotero_dir: &Path,
) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let entries = split_escaped(trimmed, ';');
    let mut pdf_candidates: Vec<PathBuf> = Vec::new();
    let mut other_candidates: Vec<PathBuf> = Vec::new();

    for entry in entries {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let (path_str, is_pdf_hint) = extract_attachment_path(entry);
        let path_str = path_str.trim();
        if path_str.is_empty() {
            continue;
        }
        let resolved = resolve_single_path(path_str, bib_dir, zotero_dir);
        let looks_pdf = is_pdf_hint
            || path_str.to_ascii_lowercase().ends_with(".pdf")
            || resolved.iter().any(|p| is_pdf_path(p));
        if looks_pdf {
            pdf_candidates.extend(resolved);
        } else {
            other_candidates.extend(resolved);
        }
    }

    pdf_candidates
        .iter()
        .find(|p| p.is_file())
        .or_else(|| other_candidates.iter().find(|p| p.is_file()))
        .or_else(|| pdf_candidates.first())
        .or_else(|| other_candidates.first())
        .cloned()
}

/// Bounded, deterministic scan of PDF files under `zotero_dir/storage/*/*.pdf`.
pub fn scan_zotero_storage_pdfs(zotero_dir: &Path, limit: usize) -> Vec<PathBuf> {
    if limit == 0 {
        return Vec::new();
    }
    let storage = zotero_dir.join("storage");
    let Ok(read_dir) = std::fs::read_dir(&storage) else {
        return Vec::new();
    };
    let mut subdirs: Vec<PathBuf> = read_dir
        .flatten()
        .filter_map(|e| {
            let ft = e.file_type().ok()?;
            ft.is_dir().then(|| e.path())
        })
        .collect();
    subdirs.sort();

    let mut out = Vec::new();
    for subdir in subdirs {
        if out.len() >= limit {
            break;
        }
        let Ok(files) = std::fs::read_dir(&subdir) else {
            continue;
        };
        let mut pdfs: Vec<PathBuf> = files
            .flatten()
            .filter_map(|e| {
                let ft = e.file_type().ok()?;
                let path = e.path();
                (ft.is_file() && is_pdf_path(&path)).then_some(path)
            })
            .collect();
        pdfs.sort();
        for pdf in pdfs {
            if out.len() >= limit {
                break;
            }
            out.push(pdf);
        }
    }
    out
}

/// Downloads the PDF for `arxiv_id` into `dest_dir/<safe_id>.pdf` using [`arxiv_pdf_url`].
///
/// Validates the `%PDF-` magic header so HTML error pages are rejected cleanly, and writes the
/// file atomically. **Blocking** (network): call from a worker thread.
pub fn download_arxiv_pdf(arxiv_id: &str, dest_dir: &Path) -> Result<PathBuf, String> {
    download_arxiv_pdf_from(&arxiv_pdf_url(), arxiv_id, dest_dir)
}

/// Same as [`download_arxiv_pdf`], fetching from an explicit `base_url` (used by tests and
/// mirrors).
pub fn download_arxiv_pdf_from(
    base_url: &str,
    arxiv_id: &str,
    dest_dir: &Path,
) -> Result<PathBuf, String> {
    let clean_id = clean_arxiv_id(arxiv_id)
        .ok_or_else(|| format!("“{}” is not a valid arXiv ID", arxiv_id.trim()))?;
    let url = format!("{}/{clean_id}.pdf", base_url.trim_end_matches('/'));
    let agent = http_agent(ARXIV_PDF_TIMEOUT, url.starts_with("https://"));

    let mut response = agent
        .get(&url)
        .header("Accept", "application/pdf")
        .call()
        .map_err(|e| format!("Cannot download arXiv PDF for {clean_id}: {e}"))?;

    let status = response.status().as_u16();
    if !(200..=299).contains(&status) {
        return Err(format!(
            "arXiv returned HTTP status {status} for {clean_id}.pdf"
        ));
    }

    let bytes = response
        .body_mut()
        .with_config()
        .limit(MAX_ARXIV_PDF_BYTES)
        .read_to_vec()
        .map_err(|e| format!("Cannot read arXiv PDF for {clean_id}: {e}"))?;

    if !bytes.starts_with(b"%PDF-") {
        return Err(format!(
            "arXiv did not return a valid PDF for {clean_id} (missing %PDF- header)"
        ));
    }

    let safe_name = format!("{}.pdf", safe_filename_stem(&clean_id));
    let dest = dest_dir.join(safe_name);
    write_atomic_private(&dest, &bytes)
        .map_err(|e| format!("Cannot save PDF to {}: {e}", dest.display()))?;
    Ok(dest)
}

/// Formats `item` as a clean BibTeX entry ready to append to a project `.bib` file.
pub fn item_to_bibtex(item: &ZoteroItem) -> String {
    let kind = bibtex_kind(&item.kind);
    let key = item
        .citekey
        .as_deref()
        .map(sanitize_citekey)
        .filter(|k| !k.is_empty())
        .or_else(|| generate_citekey(item))
        .unwrap_or_else(|| {
            let fallback = sanitize_citekey(&item.key);
            if fallback.is_empty() {
                "reference".to_owned()
            } else {
                fallback
            }
        });

    let braced = |s: &str| format!("{{{}}}", bib_escape(s.trim()));
    let mut fields: Vec<(&str, String)> = Vec::new();
    if !item.authors.trim().is_empty() {
        fields.push(("author", braced(&item.authors)));
    }
    if !item.title.trim().is_empty() {
        fields.push(("title", braced(&item.title)));
    }
    if let Some(venue) = item
        .venue
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let field_name = match kind {
            "article" => "journal",
            "inproceedings" | "incollection" => "booktitle",
            "book" => "publisher",
            "phdthesis" | "mastersthesis" => "school",
            "techreport" => "institution",
            _ => "howpublished",
        };
        fields.push((field_name, braced(venue)));
    }
    if let Some(year) = item
        .year
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        fields.push(("year", braced(year)));
    }
    if let Some(doi) = item.doi.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        fields.push(("doi", braced(doi)));
    }
    if let Some(arxiv) = item
        .arxiv
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        fields.push(("eprint", braced(arxiv)));
        fields.push(("archiveprefix", "{arXiv}".to_owned()));
    }
    if let Some(url) = item.url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        fields.push(("url", braced(url)));
    }
    if !item.tags.is_empty() {
        let joined = item
            .tags
            .iter()
            .map(|t| t.trim())
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join(", ");
        if !joined.is_empty() {
            fields.push(("keywords", braced(&joined)));
        }
    }

    let width = fields.iter().map(|(n, _)| n.len()).max().unwrap_or(0);
    let mut out = format!("@{kind}{{{key},\n");
    for (name, value) in fields {
        out.push_str(&format!("  {name:width$} = {value},\n"));
    }
    out.push_str("}\n");
    out
}

/// Normalizes a DOI string (`https://doi.org/...`, `doi:...`, or bare `10.xxxx/...`).
pub fn normalize_doi(raw: &str) -> Option<String> {
    let s = raw.trim();
    let lower = s.to_ascii_lowercase();
    let prefixes = [
        "https://doi.org/",
        "http://doi.org/",
        "https://dx.doi.org/",
        "http://dx.doi.org/",
        "doi:",
    ];
    let stripped = prefixes
        .iter()
        .find(|p| lower.starts_with(*p))
        .map_or(s, |p| s[p.len()..].trim());
    let rest = stripped.strip_prefix("10.")?;
    let (reg, suffix) = rest.split_once('/')?;
    let reg_head = reg.split('.').next().unwrap_or("");
    if (4..=9).contains(&reg_head.len())
        && reg_head.bytes().all(|b| b.is_ascii_digit())
        && !suffix.is_empty()
        && !stripped.chars().any(char::is_whitespace)
    {
        Some(stripped.to_owned())
    } else {
        None
    }
}

/// Normalizes an arXiv identifier, stripping URL/prefix/version (`vN`) for deduplication.
pub fn normalize_arxiv_id(raw: &str) -> Option<String> {
    let clean = clean_arxiv_id(raw)?;
    Some(strip_arxiv_version(&clean).to_owned())
}

// ----- HTTP & Parsing Internals -----

fn http_agent(timeout: Duration, https_only: bool) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .https_only(https_only)
        .http_status_as_error(false)
        .user_agent(concat!(
            "Lemma/",
            env!("CARGO_PKG_VERSION"),
            " (LaTeX editor; reference library)"
        ))
        .build()
        .into()
}

fn parse_zotero_api_items(body: &str, zotero_dir: &Path) -> Result<Vec<ZoteroItem>, String> {
    let root: Value =
        serde_json::from_str(body).map_err(|e| format!("Invalid Zotero JSON: {e}"))?;
    let arr = root
        .as_array()
        .ok_or_else(|| "Unexpected Zotero JSON shape (expected array)".to_owned())?;

    let mut items = Vec::with_capacity(arr.len());
    for obj in arr {
        let data = obj.get("data").unwrap_or(obj);
        let item_type = str_field(data, "itemType").unwrap_or_default();
        if matches!(item_type, "note" | "annotation" | "attachment") {
            continue;
        }
        let key = str_field(obj, "key")
            .or_else(|| str_field(data, "key"))
            .unwrap_or_default()
            .to_owned();
        if key.is_empty() {
            continue;
        }

        let title = str_field(data, "title")
            .unwrap_or_default()
            .trim()
            .to_owned();
        let authors = format_zotero_creators(data.get("creators"))
            .or_else(|| {
                obj.get("meta")
                    .and_then(|m| str_field(m, "creatorSummary"))
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_default();

        let year = obj
            .get("meta")
            .and_then(|m| str_field(m, "parsedDate"))
            .and_then(extract_year)
            .or_else(|| str_field(data, "date").and_then(extract_year));

        let venue = [
            "publicationTitle",
            "proceedingsTitle",
            "conferenceName",
            "bookTitle",
            "university",
            "institution",
            "publisher",
            "repository",
        ]
        .iter()
        .find_map(|f| str_field(data, f))
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

        let extra = str_field(data, "extra").unwrap_or("");
        let citekey = str_field(data, "citationKey")
            .or_else(|| str_field(data, "citekey"))
            .map(str::to_owned)
            .or_else(|| extract_extra_field(extra, &["citation key", "tex.citationkey", "bibtex"]));

        let doi = str_field(data, "DOI")
            .or_else(|| str_field(data, "doi"))
            .and_then(normalize_doi)
            .or_else(|| extract_extra_field(extra, &["doi"]).and_then(|d| normalize_doi(&d)));

        let url = str_field(data, "url")
            .or_else(|| str_field(data, "URL"))
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        let arxiv = extract_extra_field(extra, &["arxiv"])
            .and_then(|s| normalize_arxiv_id(&s))
            .or_else(|| {
                if str_field(data, "archive").is_some_and(|a| a.eq_ignore_ascii_case("arxiv")) {
                    str_field(data, "archiveLocation").and_then(normalize_arxiv_id)
                } else {
                    None
                }
            })
            .or_else(|| url.as_deref().and_then(extract_arxiv_from_url));

        let tags = parse_tags(data.get("tags"));

        let pdf_path = resolve_zotero_api_pdf(obj, data, &key, zotero_dir);

        items.push(ZoteroItem {
            key,
            citekey,
            kind: bibtex_kind(item_type).to_owned(),
            title,
            authors,
            year,
            venue,
            doi,
            arxiv,
            url,
            tags,
            pdf_path,
        });
    }
    Ok(items)
}

fn parse_bbt_rpc_items(body: &str, zotero_dir: &Path) -> Result<Vec<ZoteroItem>, String> {
    let root: Value =
        serde_json::from_str(body).map_err(|e| format!("Invalid Better BibTeX JSON: {e}"))?;
    if let Some(err) = root.get("error").filter(|e| !e.is_null()) {
        let msg = str_field(err, "message").unwrap_or("JSON-RPC error");
        return Err(format!("Better BibTeX: {msg}"));
    }
    let arr = root
        .get("result")
        .and_then(Value::as_array)
        .ok_or_else(|| "Unexpected Better BibTeX response (missing result array)".to_owned())?;

    let mut items = Vec::with_capacity(arr.len());
    for obj in arr {
        let citekey = str_field(obj, "citekey")
            .or_else(|| str_field(obj, "citation-key"))
            .or_else(|| str_field(obj, "id"))
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let key = str_field(obj, "itemKey")
            .or_else(|| str_field(obj, "key"))
            .map(str::to_owned)
            .or_else(|| citekey.clone())
            .unwrap_or_default();
        if key.is_empty() {
            continue;
        }
        let kind = bibtex_kind(str_field(obj, "type").unwrap_or("misc")).to_owned();
        let title = str_field(obj, "title")
            .unwrap_or_default()
            .trim()
            .to_owned();
        let authors = format_csl_authors(obj.get("author"))
            .or_else(|| format_csl_authors(obj.get("editor")))
            .unwrap_or_default();
        let year = obj
            .get("issued")
            .and_then(|v| v.get("date-parts"))
            .and_then(Value::as_array)
            .and_then(|outer| outer.first())
            .and_then(Value::as_array)
            .and_then(|inner| inner.first())
            .and_then(|y| {
                y.as_i64()
                    .map(|n| n.to_string())
                    .or_else(|| y.as_str().map(str::to_owned))
            })
            .and_then(|s| extract_year(&s))
            .or_else(|| str_field(obj, "year").and_then(extract_year));
        let venue = str_field(obj, "container-title")
            .or_else(|| str_field(obj, "publisher"))
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let doi = str_field(obj, "DOI")
            .or_else(|| str_field(obj, "doi"))
            .and_then(normalize_doi);
        let url = str_field(obj, "URL")
            .or_else(|| str_field(obj, "url"))
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let arxiv = str_field(obj, "eprint")
            .and_then(normalize_arxiv_id)
            .or_else(|| url.as_deref().and_then(extract_arxiv_from_url));
        let tags = parse_tags(obj.get("tags"));

        let pdf_path = obj
            .get("attachments")
            .and_then(Value::as_array)
            .and_then(|atts| {
                atts.iter().find_map(|a| {
                    let is_pdf = str_field(a, "contentType")
                        .is_none_or(|ct| ct.eq_ignore_ascii_case("application/pdf"));
                    let raw = str_field(a, "path")?;
                    (is_pdf || raw.to_ascii_lowercase().ends_with(".pdf"))
                        .then(|| resolve_zotero_attachment(raw, None, zotero_dir))
                        .flatten()
                })
            })
            .or_else(|| {
                str_field(obj, "file").and_then(|f| resolve_zotero_attachment(f, None, zotero_dir))
            });

        items.push(ZoteroItem {
            key,
            citekey,
            kind,
            title,
            authors,
            year,
            venue,
            doi,
            arxiv,
            url,
            tags,
            pdf_path,
        });
    }
    Ok(items)
}

fn resolve_zotero_api_pdf(
    obj: &Value,
    data: &Value,
    item_key: &str,
    zotero_dir: &Path,
) -> Option<PathBuf> {
    // 1. Zotero 7 `links.attachment` points to the primary child attachment item.
    if let Some(att) = obj.get("links").and_then(|l| l.get("attachment")) {
        let is_pdf = str_field(att, "attachmentType")
            .is_none_or(|t| t.eq_ignore_ascii_case("application/pdf"));
        if is_pdf
            && let Some(href) = str_field(att, "href")
            && let Some(att_key) = href.trim_end_matches('/').rsplit('/').next()
            && !att_key.is_empty()
        {
            let preferred = str_field(att, "title");
            if let Some(found) = find_pdf_in_storage_dir(zotero_dir, att_key, preferred) {
                return Some(found);
            }
        }
    }
    // 2. Explicit `file` field if present.
    if let Some(file) = str_field(data, "file")
        && let Some(found) = resolve_zotero_attachment(file, None, zotero_dir)
    {
        return Some(found);
    }
    // 3. Fallback: direct storage folder under item_key.
    find_pdf_in_storage_dir(zotero_dir, item_key, None)
}

fn find_pdf_in_storage_dir(
    zotero_dir: &Path,
    storage_key: &str,
    preferred_name: Option<&str>,
) -> Option<PathBuf> {
    if storage_key.contains('/') || storage_key.contains('\\') || storage_key.contains("..") {
        return None;
    }
    let dir = zotero_dir.join("storage").join(storage_key);
    if let Some(name) = preferred_name.map(str::trim).filter(|n| !n.is_empty()) {
        let exact = dir.join(name);
        if exact.is_file() && is_pdf_path(&exact) {
            return Some(exact);
        }
    }
    let entries = std::fs::read_dir(&dir).ok()?;
    let mut pdfs: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            (e.file_type().ok()?.is_file() && is_pdf_path(&path)).then_some(path)
        })
        .collect();
    pdfs.sort();
    pdfs.into_iter().next()
}

fn format_zotero_creators(val: Option<&Value>) -> Option<String> {
    let arr = val?.as_array()?;
    let format_one = |c: &Value| -> Option<String> {
        if let Some(name) = str_field(c, "name")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(name.to_owned());
        }
        let first = str_field(c, "firstName").map(str::trim).unwrap_or("");
        let last = str_field(c, "lastName").map(str::trim).unwrap_or("");
        match (first.is_empty(), last.is_empty()) {
            (false, false) => Some(format!("{first} {last}")),
            (true, false) => Some(last.to_owned()),
            (false, true) => Some(first.to_owned()),
            (true, true) => None,
        }
    };

    let authors: Vec<String> = arr
        .iter()
        .filter(|c| str_field(c, "creatorType").is_none_or(|t| t == "author"))
        .filter_map(format_one)
        .collect();
    if !authors.is_empty() {
        return Some(authors.join(" and "));
    }
    let all: Vec<String> = arr.iter().filter_map(format_one).collect();
    (!all.is_empty()).then(|| all.join(" and "))
}

fn format_csl_authors(val: Option<&Value>) -> Option<String> {
    let arr = val?.as_array()?;
    let names: Vec<String> = arr
        .iter()
        .filter_map(|c| {
            if let Some(lit) = str_field(c, "literal")
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(lit.to_owned());
            }
            let given = str_field(c, "given").map(str::trim).unwrap_or("");
            let family = str_field(c, "family").map(str::trim).unwrap_or("");
            match (given.is_empty(), family.is_empty()) {
                (false, false) => Some(format!("{given} {family}")),
                (true, false) => Some(family.to_owned()),
                (false, true) => Some(given.to_owned()),
                (true, true) => None,
            }
        })
        .collect();
    (!names.is_empty()).then(|| names.join(" and "))
}

fn parse_tags(val: Option<&Value>) -> Vec<String> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in arr {
        let raw = item.as_str().or_else(|| str_field(item, "tag"));
        if let Some(tag) = raw.map(str::trim).filter(|s| !s.is_empty())
            && seen.insert(tag.to_ascii_lowercase())
        {
            out.push(tag.to_owned());
        }
    }
    out
}

fn extract_extra_field(extra: &str, labels: &[&str]) -> Option<String> {
    for line in extra.lines() {
        let Some((lhs, rhs)) = line.split_once(':') else {
            continue;
        };
        let lhs = lhs.trim();
        if labels.iter().any(|l| lhs.eq_ignore_ascii_case(l)) {
            let val = rhs.trim();
            if !val.is_empty() {
                return Some(val.to_owned());
            }
        }
    }
    None
}

fn extract_arxiv_from_url(url: &str) -> Option<String> {
    let lower = url.to_ascii_lowercase();
    if lower.contains("arxiv.org/abs/") || lower.contains("arxiv.org/pdf/") {
        normalize_arxiv_id(url)
    } else {
        None
    }
}

fn extract_year(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    for w in bytes.windows(4) {
        if w.iter().all(u8::is_ascii_digit) {
            let y = std::str::from_utf8(w).ok()?;
            if (1000..=2999).contains(&y.parse::<u32>().ok()?) {
                return Some(y.to_owned());
            }
        }
    }
    None
}

fn str_field<'a>(obj: &'a Value, key: &str) -> Option<&'a str> {
    obj.get(key).and_then(Value::as_str)
}

fn bibtex_kind(zotero_or_bib: &str) -> &'static str {
    match zotero_or_bib.trim().to_ascii_lowercase().as_str() {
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

fn is_pdf_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
}

/// Splits `s` on unescaped `sep` characters, unescaping `\<sep>` and `\\`.
fn split_escaped(s: &str, sep: char) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                if next == sep || next == '\\' {
                    cur.push(next);
                } else {
                    cur.push('\\');
                    cur.push(next);
                }
            } else {
                cur.push('\\');
            }
        } else if c == sep {
            parts.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    parts.push(cur);
    parts
}

/// Parses either a plain path (`storage:KEY/file.pdf`, `/abs/file.pdf`) or a JabRef/BBT triple
/// (`Description:path:application/pdf`). Returns `(path_string, is_pdf_mime)`.
fn extract_attachment_path(entry: &str) -> (String, bool) {
    let unescape_colon = |s: &str| s.replace("\\:", ":");
    let trimmed = entry.trim();
    if trimmed.starts_with("storage:")
        || trimmed.starts_with("attachments:")
        || trimmed.starts_with("file://")
    {
        return (unescape_colon(trimmed), false);
    }

    let parts = split_escaped(trimmed, ':');
    if parts.len() >= 3 {
        let last = parts.last().map_or("", |s| s.trim());
        let is_mime_like = last.is_empty()
            || last.contains('/')
            || last.eq_ignore_ascii_case("pdf")
            || last.eq_ignore_ascii_case("html");
        if is_mime_like {
            let middle = parts[1..parts.len() - 1].join(":");
            let is_pdf =
                last.eq_ignore_ascii_case("application/pdf") || last.eq_ignore_ascii_case("pdf");
            if !middle.trim().is_empty() {
                return (middle, is_pdf);
            }
        }
    }
    (unescape_colon(trimmed), false)
}

fn resolve_single_path(path_str: &str, bib_dir: Option<&Path>, zotero_dir: &Path) -> Vec<PathBuf> {
    let mut s = path_str.trim().to_owned();
    if let Some(rest) = s.strip_prefix("file://") {
        s = percent_decode(rest);
    }
    if let Some(rest) = s.strip_prefix("storage:") {
        let rel = rest.trim_start_matches(['/', '\\']);
        if rel.is_empty() {
            return Vec::new();
        }
        let direct = zotero_dir.join("storage").join(rel);
        let mut out = vec![direct];
        // If only a bare filename was given (no key subdir), look one level deep in storage.
        if !rel.contains('/')
            && !rel.contains('\\')
            && let Ok(entries) = std::fs::read_dir(zotero_dir.join("storage"))
        {
            for e in entries.flatten() {
                let candidate = e.path().join(rel);
                if candidate.is_file() {
                    out.push(candidate);
                    break;
                }
            }
        }
        return out;
    }
    if let Some(rest) = s.strip_prefix("attachments:") {
        let rel = rest.trim_start_matches(['/', '\\']);
        let mut out = Vec::new();
        if let Some(dir) = bib_dir {
            out.push(dir.join(rel));
        }
        out.push(zotero_dir.join("storage").join(rel));
        return out;
    }
    if let Some(rest) = s.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
    {
        return vec![home.join(rest)];
    }

    let p = PathBuf::from(&s);
    if p.is_absolute() {
        return vec![p];
    }
    let mut out = Vec::new();
    if let Some(dir) = bib_dir {
        out.push(dir.join(&p));
    }
    out.push(zotero_dir.join(&p));
    out
}

fn clean_arxiv_id(raw: &str) -> Option<String> {
    let s = raw.trim();
    let lower = s.to_ascii_lowercase();
    let prefixes = [
        "https://arxiv.org/abs/",
        "http://arxiv.org/abs/",
        "https://arxiv.org/pdf/",
        "http://arxiv.org/pdf/",
        "https://export.arxiv.org/abs/",
        "http://export.arxiv.org/abs/",
        "arxiv.org/abs/",
        "arxiv.org/pdf/",
        "arxiv:",
    ];
    let stripped = prefixes
        .iter()
        .find(|p| lower.starts_with(*p))
        .map_or(s, |p| s[p.len()..].trim());
    let stripped = stripped.trim_end_matches('/');
    let stripped = stripped
        .strip_suffix(".pdf")
        .or_else(|| stripped.strip_suffix(".PDF"))
        .unwrap_or(stripped);
    if is_valid_arxiv_id(stripped) {
        Some(stripped.to_owned())
    } else {
        None
    }
}

fn is_valid_arxiv_id(s: &str) -> bool {
    let id = strip_arxiv_version(s);
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    if let Some((yymm, number)) = id.split_once('.')
        && yymm.len() == 4
        && digits(yymm)
        && (4..=5).contains(&number.len())
        && digits(number)
    {
        return true;
    }
    if let Some((archive, number)) = id.split_once('/') {
        let (name, class) = archive.split_once('.').unwrap_or((archive, ""));
        return !name.is_empty()
            && name.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
            && (class.is_empty()
                || (class.len() == 2 && class.bytes().all(|b| b.is_ascii_uppercase())))
            && number.len() == 7
            && digits(number);
    }
    false
}

fn strip_arxiv_version(id: &str) -> &str {
    match id.rfind('v') {
        Some(at)
            if at > 0
                && at + 1 < id.len()
                && id[at + 1..].bytes().all(|b| b.is_ascii_digit())
                && id.as_bytes()[at - 1].is_ascii_digit() =>
        {
            &id[..at]
        }
        _ => id,
    }
}

fn safe_filename_stem(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    for c in id.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('.');
    if trimmed.is_empty() {
        "paper".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn percent_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn sanitize_citekey(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, ',' | '{' | '}' | '(' | ')' | '@' | '\\'))
        .collect()
}

fn generate_citekey(item: &ZoteroItem) -> Option<String> {
    let first = item.authors.split(" and ").next()?.trim();
    if first.is_empty() {
        return None;
    }
    let last = match first.split_once(',') {
        Some((last, _)) => last.trim(),
        None => first
            .split_whitespace()
            .rev()
            .find(|w| !matches!(w.trim_end_matches('.'), "Jr" | "Sr" | "II" | "III"))?,
    };
    let last = ascii_word(last);
    let year: String = item
        .year
        .as_deref()?
        .chars()
        .filter(char::is_ascii_digit)
        .take(4)
        .collect();
    if last.is_empty() || year.len() != 4 {
        return None;
    }
    const SKIP: &[&str] = &[
        "a", "an", "the", "on", "of", "and", "in", "for", "to", "with", "at", "by", "from",
    ];
    let word = item
        .title
        .split_whitespace()
        .map(ascii_word)
        .find(|w| !w.is_empty() && !SKIP.contains(&w.as_str()))
        .unwrap_or_default();
    Some(format!("{last}{year}{word}"))
}

fn ascii_word(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' => {
                out.push('a');
            }
            'ç' | 'Ç' | 'č' | 'Č' | 'ć' | 'Ć' => out.push('c'),
            'è' | 'é' | 'ê' | 'ë' | 'È' | 'É' | 'Ê' | 'Ë' => out.push('e'),
            'ì' | 'í' | 'î' | 'ï' | 'Ì' | 'Í' | 'Î' | 'Ï' => out.push('i'),
            'ñ' | 'Ñ' | 'ń' => out.push('n'),
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' => {
                out.push('o');
            }
            'ù' | 'ú' | 'û' | 'ü' | 'Ù' | 'Ú' | 'Û' | 'Ü' => out.push('u'),
            'ß' => out.push_str("ss"),
            c if c.is_ascii_alphanumeric() => out.push(c.to_ascii_lowercase()),
            _ => {}
        }
    }
    out
}

fn bib_escape(s: &str) -> String {
    let mut escaped = String::with_capacity(s.len());
    let mut prev = '\0';
    for c in s.chars() {
        if matches!(c, '&' | '%' | '#') && prev != '\\' {
            escaped.push('\\');
        }
        escaped.push(c);
        prev = c;
    }
    let mut depth = 0i32;
    let mut out = String::with_capacity(escaped.len());
    for c in escaped.chars() {
        match c {
            '{' => {
                depth += 1;
                out.push(c);
            }
            '}' => {
                if depth > 0 {
                    depth -= 1;
                    out.push(c);
                }
            }
            _ => out.push(c),
        }
    }
    for _ in 0..depth {
        out.push('}');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};
    use std::net::TcpListener;

    /// Local single-use mock HTTP server serving `(status, content_type, body)` answers.
    fn mock_server(
        answers: Vec<(u16, &'static str, Vec<u8>)>,
    ) -> (String, std::sync::mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for (status, content_type, body) in answers {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                let _ = reader.read_line(&mut req_line);
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                if content_len > 0 {
                    let mut req_body = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut req_body);
                }
                let _ = tx.send(req_line.trim().to_owned());
                let header = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
        });
        (base, rx)
    }

    #[test]
    fn fetch_local_items_parses_zotero7_and_resolves_storage_pdf() {
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir
            .path()
            .join("storage")
            .join("ATTACH99")
            .join("paper.pdf");
        std::fs::create_dir_all(pdf.parent().unwrap()).unwrap();
        std::fs::write(&pdf, b"%PDF-1.7\n").unwrap();

        let json = serde_json::json!([
            {
                "key": "ITEM0001",
                "links": {
                    "attachment": {
                        "href": "http://localhost:23119/api/users/0/items/ATTACH99",
                        "attachmentType": "application/pdf",
                        "title": "paper.pdf"
                    }
                },
                "meta": {
                    "creatorSummary": "Einstein",
                    "parsedDate": "1905-06-30"
                },
                "data": {
                    "key": "ITEM0001",
                    "itemType": "journalArticle",
                    "title": "On the Electrodynamics of Moving Bodies",
                    "creators": [
                        { "creatorType": "author", "firstName": "Albert", "lastName": "Einstein" }
                    ],
                    "date": "1905",
                    "publicationTitle": "Annalen der Physik",
                    "DOI": "10.1002/andp.19053221004",
                    "extra": "Citation Key: einstein1905\narXiv: 2301.01234v2",
                    "tags": [{ "tag": "physics" }, { "tag": "Physics" }, { "tag": "relativity" }]
                }
            },
            {
                "key": "NOTE0002",
                "data": { "key": "NOTE0002", "itemType": "note", "note": "ignored" }
            }
        ])
        .to_string();

        let (base, seen) = mock_server(vec![(200, "application/json", json.into_bytes())]);
        let items = fetch_local_items(&base, dir.path(), Some("einstein")).unwrap();
        let req = seen.recv().unwrap();
        assert!(
            req.starts_with("GET /api/users/0/items/top?limit=100&format=json&q=einstein "),
            "{req}"
        );

        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(item.key, "ITEM0001");
        assert_eq!(item.citekey.as_deref(), Some("einstein1905"));
        assert_eq!(item.kind, "article");
        assert_eq!(item.authors, "Albert Einstein");
        assert_eq!(item.year.as_deref(), Some("1905"));
        assert_eq!(item.venue.as_deref(), Some("Annalen der Physik"));
        assert_eq!(item.doi.as_deref(), Some("10.1002/andp.19053221004"));
        assert_eq!(item.arxiv.as_deref(), Some("2301.01234"));
        assert_eq!(item.tags, vec!["physics", "relativity"]);
        assert_eq!(item.pdf_path.as_deref(), Some(pdf.as_path()));
    }

    #[test]
    fn fetch_local_items_falls_back_to_bbt_and_handles_closed_port() {
        let dir = tempfile::tempdir().unwrap();
        let bbt_json = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": [
                {
                    "citekey": "knuth1984tex",
                    "type": "book",
                    "title": "The TeXbook",
                    "author": [{ "given": "Donald E.", "family": "Knuth" }],
                    "issued": { "date-parts": [[1984]] },
                    "publisher": "Addison-Wesley"
                }
            ]
        })
        .to_string();

        let (base, _) = mock_server(vec![
            (404, "text/plain", b"not found".to_vec()),
            (200, "application/json", bbt_json.into_bytes()),
        ]);
        let items = fetch_local_items(&base, dir.path(), Some("knuth")).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].citekey.as_deref(), Some("knuth1984tex"));
        assert_eq!(items[0].kind, "book");
        assert_eq!(items[0].authors, "Donald E. Knuth");
        assert_eq!(items[0].year.as_deref(), Some("1984"));

        // Unreachable local port yields a clear, user-facing message.
        let closed_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = closed_listener.local_addr().unwrap();
        drop(closed_listener);
        let err =
            fetch_local_items(&format!("http://{closed_addr}"), dir.path(), None).unwrap_err();
        assert!(err.contains("Zotero is not running locally"), "{err}");
    }

    #[test]
    fn resolve_attachment_and_scan_storage() {
        let dir = tempfile::tempdir().unwrap();
        let zotero = dir.path().join("Zotero");
        let bib_dir = dir.path().join("project");
        std::fs::create_dir_all(&bib_dir).unwrap();

        let stored = zotero.join("storage").join("ABCD1234").join("paper.pdf");
        std::fs::create_dir_all(stored.parent().unwrap()).unwrap();
        std::fs::write(&stored, b"%PDF-1.4\n").unwrap();

        let stored2 = zotero.join("storage").join("EFGH5678").join("second.pdf");
        std::fs::create_dir_all(stored2.parent().unwrap()).unwrap();
        std::fs::write(&stored2, b"%PDF-1.4\n").unwrap();

        let rel_pdf = bib_dir.join("refs").join("local.pdf");
        std::fs::create_dir_all(rel_pdf.parent().unwrap()).unwrap();
        std::fs::write(&rel_pdf, b"%PDF-1.4\n").unwrap();

        assert_eq!(
            resolve_zotero_attachment("storage:ABCD1234/paper.pdf", None, &zotero),
            Some(stored.clone())
        );
        assert_eq!(
            resolve_zotero_attachment(
                &format!(
                    "Snapshot:page.html:text/html;Full Text:{}:application/pdf",
                    stored.display()
                ),
                None,
                &zotero
            ),
            Some(stored.clone())
        );
        assert_eq!(
            resolve_zotero_attachment("refs/local.pdf", Some(&bib_dir), &zotero),
            Some(rel_pdf)
        );
        assert_eq!(resolve_zotero_attachment("   ", None, &zotero), None);

        let scanned = scan_zotero_storage_pdfs(&zotero, 10);
        assert_eq!(scanned, vec![stored.clone(), stored2]);
        assert_eq!(scan_zotero_storage_pdfs(&zotero, 1), vec![stored]);
        assert!(scan_zotero_storage_pdfs(&zotero, 0).is_empty());
    }

    #[test]
    fn download_arxiv_pdf_validates_header_and_writes_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let dest_dir = dir.path().join("pdfs");
        let (base, seen) = mock_server(vec![
            (200, "application/pdf", b"%PDF-1.7\nbody".to_vec()),
            (200, "text/html", b"<html>Rate limited</html>".to_vec()),
            (404, "text/plain", b"Not found".to_vec()),
        ]);

        let saved = download_arxiv_pdf_from(&base, "arXiv:math/0211159v1", &dest_dir).unwrap();
        assert_eq!(seen.recv().unwrap(), "GET /math/0211159v1.pdf HTTP/1.1");
        assert_eq!(saved, dest_dir.join("math_0211159v1.pdf"));
        assert_eq!(std::fs::read(&saved).unwrap(), b"%PDF-1.7\nbody");

        // HTML returned with HTTP 200 must be rejected.
        let err = download_arxiv_pdf_from(&base, "2301.01234", &dest_dir).unwrap_err();
        assert!(err.contains("%PDF-"), "{err}");
        assert!(!dest_dir.join("2301.01234.pdf").exists());

        // HTTP 404 rejected.
        let err = download_arxiv_pdf_from(&base, "2301.99999", &dest_dir).unwrap_err();
        assert!(err.contains("404"), "{err}");

        // Invalid arXiv ID rejected before any request.
        let err = download_arxiv_pdf_from(&base, "../etc/passwd", &dest_dir).unwrap_err();
        assert!(err.contains("not a valid arXiv ID"), "{err}");
    }

    #[test]
    fn item_to_bibtex_formats_clean_entry() {
        let item = ZoteroItem {
            key: "ZKEY".into(),
            citekey: None,
            kind: "journalArticle".into(),
            title: "Schemes & Stacks: 100% Pure".into(),
            authors: "Jean-Pierre Müller and Ada Lovelace".into(),
            year: Some("2024".into()),
            venue: Some("J. Alg. Geom.".into()),
            doi: Some("10.1000/xyz".into()),
            arxiv: Some("2301.01234".into()),
            url: Some("https://arxiv.org/abs/2301.01234".into()),
            tags: vec!["algebra".into(), "geometry".into()],
            pdf_path: None,
        };
        let bib = item_to_bibtex(&item);
        assert!(bib.starts_with("@article{muller2024schemes,\n"), "{bib}");
        assert!(
            bib.contains("title         = {Schemes \\& Stacks: 100\\% Pure},\n"),
            "{bib}"
        );
        assert!(bib.contains("journal       = {J. Alg. Geom.},\n"), "{bib}");
        assert!(bib.contains("eprint        = {2301.01234},\n"), "{bib}");
        assert!(bib.contains("archiveprefix = {arXiv},\n"), "{bib}");
        assert!(
            bib.contains("keywords      = {algebra, geometry},\n"),
            "{bib}"
        );
        assert!(bib.ends_with("}\n"), "{bib}");
    }
}
