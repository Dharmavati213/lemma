// Owner: WP1.9 structure
//! A tolerant `.bib` scanner for completion and hover.
//!
//! It reads `@type{key, field = value, …}` (or `(…)`) entries, where a value is `{…}`, `"…"`, a
//! number or a `@string` name, possibly concatenated with `#`. `@string` definitions are expanded,
//! `@preamble` and `@comment` are skipped, and text outside entries is ignored. A malformed entry is
//! dropped and scanning resumes at the next `@` after the point where it went wrong. An `@comment`
//! whose delimiter is never closed hides nothing: scanning resumes right after its opening
//! delimiter, as in BibTeX. A `%` comments out the rest of its line, between entries as between
//! fields, as for biber (and Lemma's highlighting and Toggle Comment): an entry whose lines start
//! with `%` is no entry. (BibTeX has no comments and would still read it.)

use crate::structure::args::{LineCounter, strip_outer_braces};
use std::collections::HashMap;

/// One `@kind{key, ...}` entry with the fields shown in completion and hover.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BibEntry {
    /// The citation key, as written.
    pub key: String,
    /// Entry type, e.g. "article" (lowercased).
    pub kind: String,
    /// `author`, or `editor` when there is no author.
    pub author: Option<String>,
    /// `year`, or the leading year of biblatex's `date` (`2020-05-01` → `2020`).
    pub year: Option<String>,
    pub title: Option<String>,
    /// Publication venue: `journal`, else `journaltitle`, else `booktitle`, else `publisher`.
    pub venue: Option<String>,
    /// Volume (`volume`).
    pub volume: Option<String>,
    /// Page range (`pages`).
    pub pages: Option<String>,
    /// Preprint identifier (`eprint`).
    pub eprint: Option<String>,
    /// Preprint archive prefix (`archiveprefix` / `eprinttype`).
    pub archive_prefix: Option<String>,
    /// Preprint primary class (`primaryclass` / `eprintclass`).
    pub primary_class: Option<String>,
    /// Digital Object Identifier (`doi`).
    pub doi: Option<String>,
    /// Attached file(s) (`file`, else `local-url`, else `pdf`).
    pub file: Option<String>,
    /// Entry URL (`url`).
    pub url: Option<String>,
    /// Keywords / tags (`keywords`, else `tags`).
    pub keywords: Option<String>,
    /// 0-based line of the `@`.
    pub line: u32,
}

/// Tolerant: a malformed entry is skipped, scanning resumes at the next '@'.
///
/// Field values have their outer delimiters removed and whitespace collapsed; inner braces and
/// TeX markup are kept (`Rev{\^e}tements`).
pub fn scan_bib(text: &str) -> Vec<BibEntry> {
    let mut parser = Parser {
        s: text,
        b: text.as_bytes(),
        strings: HashMap::new(),
    };
    let mut lines = LineCounter::new(text.as_bytes());
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(off) = memchr::memchr(b'@', &parser.b[i..]) {
        let at = i + off;
        // Outside an entry, a `%` before the `@` on its line comments it out.
        let line_start = memchr::memrchr(b'\n', &parser.b[i..at]).map_or(i, |o| i + o + 1);
        if memchr::memchr(b'%', &parser.b[line_start..at]).is_some() {
            i = memchr::memchr(b'\n', &parser.b[at..]).map_or(parser.b.len(), |o| at + o + 1);
            continue;
        }
        match parser.item(at) {
            Ok((Some(fields), end)) => {
                out.push(fields.into_entry(lines.line_at(at)));
                i = end;
            }
            Ok((None, end)) => i = end,
            Err(failed_at) => i = failed_at.max(at + 1),
        }
    }
    out
}

/// The fields of one entry, before it is turned into a [`BibEntry`].
#[derive(Default)]
struct Fields {
    key: String,
    kind: String,
    author: Option<String>,
    editor: Option<String>,
    year: Option<String>,
    date: Option<String>,
    title: Option<String>,
    journal: Option<String>,
    journaltitle: Option<String>,
    booktitle: Option<String>,
    publisher: Option<String>,
    volume: Option<String>,
    pages: Option<String>,
    eprint: Option<String>,
    archive_prefix: Option<String>,
    eprinttype: Option<String>,
    primary_class: Option<String>,
    eprintclass: Option<String>,
    doi: Option<String>,
    file: Option<String>,
    local_url: Option<String>,
    pdf: Option<String>,
    url: Option<String>,
    keywords: Option<String>,
    tags: Option<String>,
}

impl Fields {
    fn into_entry(self, line: u32) -> BibEntry {
        let year = self.year.or_else(|| {
            let date = self.date?;
            let y = date.get(..4)?;
            y.bytes().all(|c| c.is_ascii_digit()).then(|| y.to_owned())
        });
        BibEntry {
            key: self.key,
            kind: self.kind,
            author: self.author.or(self.editor),
            year,
            title: self.title,
            venue: self
                .journal
                .or(self.journaltitle)
                .or(self.booktitle)
                .or(self.publisher),
            volume: self.volume,
            pages: self.pages,
            eprint: self.eprint,
            archive_prefix: self.archive_prefix.or(self.eprinttype),
            primary_class: self.primary_class.or(self.eprintclass),
            doi: self.doi,
            file: self.file.or(self.local_url).or(self.pdf),
            url: self.url,
            keywords: self.keywords.or(self.tags),
            line,
        }
    }
}

/// A parse failure at this byte offset.
type Failed = usize;

struct Parser<'a> {
    s: &'a str,
    b: &'a [u8],
    /// `@string` macros, by lowercased name.
    strings: HashMap<String, String>,
}

impl Parser<'_> {
    fn byte(&self, i: usize) -> u8 {
        self.b.get(i).copied().unwrap_or(0)
    }

    /// Skips whitespace and, between fields, `%` comment lines (biber accepts them; inside a
    /// value `%` is literal and never reaches here).
    fn skip_ws(&self, mut i: usize) -> usize {
        loop {
            match self.byte(i) {
                c if c.is_ascii_whitespace() => i += 1,
                b'%' => i = memchr::memchr(b'\n', &self.b[i..]).map_or(self.b.len(), |o| i + o),
                _ => return i,
            }
        }
    }

    /// An identifier: entry types, field names, `@string` names and bare values.
    fn ident(&self, i: usize) -> usize {
        let mut j = i;
        while j < self.b.len()
            && !self.b[j].is_ascii_whitespace()
            && !matches!(
                self.b[j],
                b'=' | b',' | b'#' | b'{' | b'}' | b'(' | b')' | b'"' | b'%' | b'@'
            )
        {
            j += 1;
        }
        j
    }

    /// Parses the item whose `@` is at `at`. Returns the entry (or `None` for `@string`,
    /// `@preamble`, `@comment`) and the index after it.
    fn item(&mut self, at: usize) -> Result<(Option<Fields>, usize), Failed> {
        let i = self.skip_ws(at + 1);
        let type_end = self.ident(i);
        if type_end == i {
            return Err(at + 1);
        }
        let kind_str = &self.s[i..type_end];
        let open = self.skip_ws(type_end);
        let close = match self.byte(open) {
            b'{' => b'}',
            b'(' => b')',
            _ => return Err(open),
        };
        let i = open + 1;
        if kind_str.eq_ignore_ascii_case("comment") {
            // Up to the matching delimiter, so a commented-out entry stays hidden. Without
            // one, BibTeX's rule applies: the rest is junk up to the next `@`.
            let end = if close == b'}' {
                self.balanced(open, false).ok()
            } else {
                memchr::memchr(b')', &self.b[i..]).map(|o| i + o + 1)
            };
            Ok((None, end.unwrap_or(i)))
        } else if kind_str.eq_ignore_ascii_case("preamble") {
            let j = self.skip_value(i)?;
            let j = self.skip_ws(j);
            if self.byte(j) != close {
                return Err(j);
            }
            Ok((None, j + 1))
        } else if kind_str.eq_ignore_ascii_case("string") {
            let mut j = self.skip_ws(i);
            let name_end = self.ident(j);
            if name_end == j {
                return Err(j);
            }
            let name = self.s[j..name_end].to_ascii_lowercase();
            j = self.skip_ws(name_end);
            if self.byte(j) != b'=' {
                return Err(j);
            }
            let (value, j) = self.value(j + 1, false)?;
            let j = self.skip_ws(j);
            if self.byte(j) != close {
                return Err(j);
            }
            self.strings.insert(name, value);
            Ok((None, j + 1))
        } else {
            let fields = Fields {
                kind: kind_str.to_ascii_lowercase(),
                ..Fields::default()
            };
            self.entry(i, close, fields).map(|(f, end)| (Some(f), end))
        }
    }

    /// The key and fields after the opening delimiter.
    fn entry(
        &mut self,
        i: usize,
        close: u8,
        mut fields: Fields,
    ) -> Result<(Fields, usize), Failed> {
        let key_start = self.skip_ws(i);
        let mut j = key_start;
        while j < self.b.len()
            && !matches!(self.b[j], b',' | b'}' | b')' | b'{' | b'"' | b'@' | b'=')
        {
            if self.b[j] == b'\n' {
                break;
            }
            j += 1;
        }
        fields.key = self.s[key_start..j].trim().to_owned();
        if fields.key.is_empty() || fields.key.contains(char::is_whitespace) {
            return Err(j);
        }
        j = self.skip_ws(j);
        loop {
            match self.byte(j) {
                c if c == close => return Ok((fields, j + 1)),
                b',' => {
                    j = self.skip_ws(j + 1);
                    continue;
                }
                _ => {}
            }
            let name_end = self.ident(j);
            if name_end == j {
                return Err(j);
            }
            let name = &self.s[j..name_end];
            j = self.skip_ws(name_end);
            if self.byte(j) != b'=' {
                return Err(j);
            }
            let is_name_list =
                name.eq_ignore_ascii_case("author") || name.eq_ignore_ascii_case("editor");
            let slot = if name.eq_ignore_ascii_case("author") {
                Some(&mut fields.author)
            } else if name.eq_ignore_ascii_case("editor") {
                Some(&mut fields.editor)
            } else if name.eq_ignore_ascii_case("year") {
                Some(&mut fields.year)
            } else if name.eq_ignore_ascii_case("date") {
                Some(&mut fields.date)
            } else if name.eq_ignore_ascii_case("title") {
                Some(&mut fields.title)
            } else if name.eq_ignore_ascii_case("journal") {
                Some(&mut fields.journal)
            } else if name.eq_ignore_ascii_case("journaltitle") {
                Some(&mut fields.journaltitle)
            } else if name.eq_ignore_ascii_case("booktitle") {
                Some(&mut fields.booktitle)
            } else if name.eq_ignore_ascii_case("publisher") {
                Some(&mut fields.publisher)
            } else if name.eq_ignore_ascii_case("volume") {
                Some(&mut fields.volume)
            } else if name.eq_ignore_ascii_case("pages") {
                Some(&mut fields.pages)
            } else if name.eq_ignore_ascii_case("eprint") {
                Some(&mut fields.eprint)
            } else if name.eq_ignore_ascii_case("archiveprefix") {
                Some(&mut fields.archive_prefix)
            } else if name.eq_ignore_ascii_case("eprinttype") {
                Some(&mut fields.eprinttype)
            } else if name.eq_ignore_ascii_case("primaryclass") {
                Some(&mut fields.primary_class)
            } else if name.eq_ignore_ascii_case("eprintclass") {
                Some(&mut fields.eprintclass)
            } else if name.eq_ignore_ascii_case("doi") {
                Some(&mut fields.doi)
            } else if name.eq_ignore_ascii_case("file") {
                Some(&mut fields.file)
            } else if name.eq_ignore_ascii_case("local-url") {
                Some(&mut fields.local_url)
            } else if name.eq_ignore_ascii_case("pdf") {
                Some(&mut fields.pdf)
            } else if name.eq_ignore_ascii_case("url") {
                Some(&mut fields.url)
            } else if name.eq_ignore_ascii_case("keywords") {
                Some(&mut fields.keywords)
            } else if name.eq_ignore_ascii_case("tags") {
                Some(&mut fields.tags)
            } else {
                None
            };
            match slot {
                Some(slot) if slot.is_none() => {
                    let (value, k) = self.value(j + 1, is_name_list)?;
                    j = self.skip_ws(k);
                    if !matches!(self.byte(j), b',') && self.byte(j) != close {
                        return Err(j);
                    }
                    if !value.is_empty() {
                        *slot = Some(value);
                    }
                }
                _ => {
                    let k = self.skip_value(j + 1)?;
                    j = self.skip_ws(k);
                    if !matches!(self.byte(j), b',') && self.byte(j) != close {
                        return Err(j);
                    }
                }
            }
        }
    }

    /// A field value: parts joined by `#`. Returns the cleaned text and the index after it.
    ///
    /// For `author`/`editor` name lists (`preserve_name_braces`), one layer of protecting `{…}` is
    /// kept when the outer braces wrap a corporate name containing `and`, `others`, or `,` so
    /// downstream brace-aware author splitters do not split it.
    fn value(&self, i: usize, preserve_name_braces: bool) -> Result<(String, usize), Failed> {
        let mut raw = String::new();
        let mut j = i;
        loop {
            j = self.skip_ws(j);
            match self.byte(j) {
                b'{' => {
                    let end = self.balanced(j, true)?;
                    raw.push_str(&self.s[j + 1..end - 1]);
                    j = end;
                }
                b'"' => {
                    let end = self.quoted(j)?;
                    raw.push_str(&self.s[j + 1..end - 1]);
                    j = end;
                }
                _ => {
                    let end = self.ident(j);
                    if end == j {
                        return Err(j);
                    }
                    let word = &self.s[j..end];
                    if word.bytes().all(|c| c.is_ascii_digit()) {
                        raw.push_str(word);
                    } else {
                        let expanded = self.strings.get(&word.to_ascii_lowercase());
                        raw.push_str(expanded.map_or(word, String::as_str));
                    }
                    j = end;
                }
            }
            let k = self.skip_ws(j);
            if self.byte(k) == b'#' {
                j = k + 1;
            } else {
                break;
            }
        }
        let mut collapsed = String::with_capacity(raw.len());
        for word in raw.split_whitespace() {
            if !collapsed.is_empty() {
                collapsed.push(' ');
            }
            collapsed.push_str(word);
        }
        let stripped = strip_outer_braces(&collapsed);
        let value = if stripped.len() == collapsed.len() {
            collapsed
        } else if preserve_name_braces {
            let mut inner = stripped;
            loop {
                let next = strip_outer_braces(inner);
                if next.len() == inner.len() {
                    break;
                }
                inner = next;
            }
            if !inner.is_empty() && needs_author_braces(inner) {
                format!("{{{inner}}}")
            } else {
                inner.to_owned()
            }
        } else {
            stripped.to_owned()
        };
        Ok((value, j))
    }

    /// Skips a field value (`{…}`, `"…"`, number or identifier, possibly concatenated with `#`)
    /// without allocating, returning the index after it. Fails at the same offset as [`Self::value`].
    fn skip_value(&self, i: usize) -> Result<usize, Failed> {
        let mut j = i;
        loop {
            j = self.skip_ws(j);
            match self.byte(j) {
                b'{' => j = self.balanced(j, true)?,
                b'"' => j = self.quoted(j)?,
                _ => {
                    let end = self.ident(j);
                    if end == j {
                        return Err(j);
                    }
                    j = end;
                }
            }
            let k = self.skip_ws(j);
            if self.byte(k) == b'#' {
                j = k + 1;
            } else {
                return Ok(j);
            }
        }
    }

    /// The index after the `}` matching the `{` at `i`. With `guard`, a line starting with `@`
    /// inside the group is taken as the next entry and fails the parse.
    fn balanced(&self, i: usize, guard: bool) -> Result<usize, Failed> {
        debug_assert_eq!(self.byte(i), b'{');
        let mut depth = 0u32;
        let mut j = i;
        while j < self.b.len() {
            match self.b[j] {
                b'{' => depth += 1,
                b'}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Ok(j + 1);
                    }
                }
                b'\n' if guard && self.entry_starts_after(j) => return Err(j + 1),
                _ => {}
            }
            j += 1;
        }
        Err(self.b.len())
    }

    /// The index after the `"` closing the one at `i` (braces inside protect quotes).
    fn quoted(&self, i: usize) -> Result<usize, Failed> {
        let mut depth = 0u32;
        let mut j = i + 1;
        while j < self.b.len() {
            match self.b[j] {
                b'{' => depth += 1,
                b'}' if depth > 0 => depth -= 1,
                b'}' => return Err(j),
                b'"' if depth == 0 => return Ok(j + 1),
                b'\n' if self.entry_starts_after(j) => return Err(j + 1),
                _ => {}
            }
            j += 1;
        }
        Err(self.b.len())
    }

    /// Whether the line after the `'\n'` at `i` starts (after indentation) with `@`: an
    /// unterminated value has probably run into the next entry.
    fn entry_starts_after(&self, i: usize) -> bool {
        let mut j = i + 1;
        while matches!(self.byte(j), b' ' | b'\t') {
            j += 1;
        }
        self.byte(j) == b'@'
    }
}

/// True when a braced BibTeX `author`/`editor` value would be split on `and`, `others`, or `,`
/// if its protecting braces were stripped.
fn needs_author_braces(s: &str) -> bool {
    s.contains(',')
        || s.split_whitespace()
            .any(|w| w.eq_ignore_ascii_case("and") || w.eq_ignore_ascii_case("others"))
}

/// Parses a BibTeX `file` / `local-url` / `pdf` field value into individual file paths.
///
/// Handles the formats emitted by Zotero, Better BibTeX, JabRef, and Mendeley:
/// - semicolon-separated records (`;`, with `\:`, `\;`, `\\` unescaped),
/// - colon-delimited `Description:Path:MimeType` triplets (including empty description or type),
/// - Windows drive letters (`C:/...`, `C:\...`, `C\:/...`, `C\:\...`) without mis-splitting,
/// - Zotero `storage:KEY/file.pdf` paths (kept intact for resolution against `zotero_dir`),
/// - URI schemes (`file://...`) and plain paths (`papers/hartshorne.pdf`, `/home/user/book.pdf`).
pub fn parse_bib_file_field(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for record in split_unescaped_semicolons(raw) {
        let trimmed = record.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(path) = extract_path_from_record(trimmed) {
            out.push(path);
        }
    }
    out
}

/// Like [`parse_bib_file_field`], keeping only paths with a `.pdf` extension (case-insensitive).
pub fn pdf_paths_from_file_field(raw: &str) -> Vec<String> {
    parse_bib_file_field(raw)
        .into_iter()
        .filter(|p| {
            std::path::Path::new(p)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
        })
        .collect()
}

fn split_unescaped_semicolons(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if matches!(bytes.get(i + 1), Some(b'\\' | b':' | b';')) => {
                i += 2;
            }
            b';' => {
                parts.push(&s[start..i]);
                i += 1;
                start = i;
            }
            _ => i += 1,
        }
    }
    parts.push(&s[start..]);
    parts
}

fn split_record_colons(record: &str) -> Vec<&str> {
    let bytes = record.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if matches!(bytes.get(i + 1), Some(b'\\' | b':' | b';')) => {
                i += 2;
            }
            b':' => {
                let seg = record[start..i].trim_start();
                let after = &record[i + 1..];
                if is_windows_drive_colon(seg, after)
                    || is_zotero_storage_colon(seg, after)
                    || is_uri_scheme_colon(seg, after)
                {
                    i += 1;
                } else {
                    parts.push(&record[start..i]);
                    i += 1;
                    start = i;
                }
            }
            _ => i += 1,
        }
    }
    parts.push(&record[start..]);
    parts
}

fn is_windows_drive_colon(seg: &str, after: &str) -> bool {
    seg.len() == 1
        && seg.as_bytes()[0].is_ascii_alphabetic()
        && (after.starts_with('/') || after.starts_with('\\'))
}

fn is_zotero_storage_colon(seg: &str, after: &str) -> bool {
    seg.eq_ignore_ascii_case("storage")
        && !after.is_empty()
        && !after.starts_with('/')
        && !after.starts_with('\\')
}

fn is_uri_scheme_colon(seg: &str, after: &str) -> bool {
    after.starts_with("//")
        && !seg.is_empty()
        && seg.as_bytes()[0].is_ascii_alphabetic()
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

fn looks_like_mime_or_type(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return true;
    }
    if t.eq_ignore_ascii_case("pdf")
        || t.eq_ignore_ascii_case("djvu")
        || t.eq_ignore_ascii_case("ps")
        || t.eq_ignore_ascii_case("html")
        || t.eq_ignore_ascii_case("txt")
    {
        return true;
    }
    if let Some((top, sub)) = t.split_once('/') {
        let known_top = matches!(
            top.to_ascii_lowercase().as_str(),
            "application" | "text" | "image" | "audio" | "video" | "font" | "model" | "multipart"
        );
        return known_top && !sub.is_empty() && !sub.contains('/') && !sub.contains('\\');
    }
    false
}

fn looks_like_path_start(s: &str) -> bool {
    let t = s.trim_start();
    t.starts_with('/')
        || t.starts_with('\\')
        || t.starts_with('~')
        || t.starts_with("./")
        || t.starts_with("../")
        || (t.len() >= 3
            && t.as_bytes()[0].is_ascii_alphabetic()
            && t.as_bytes()[1] == b':'
            && matches!(t.as_bytes()[2], b'/' | b'\\'))
        || t.get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("storage:"))
        || t.contains("://")
}

fn unescape_bib_file(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && let Some(&next @ (b'\\' | b':' | b';')) = bytes.get(i + 1)
        {
            out.push_str(&s[last..i]);
            out.push(next as char);
            i += 2;
            last = i;
        } else {
            i += 1;
        }
    }
    out.push_str(&s[last..]);
    out
}

fn extract_path_from_record(record: &str) -> Option<String> {
    let parts = split_record_colons(record);
    let raw_path = match parts.as_slice() {
        [] => return None,
        [only] => (*only).to_owned(),
        [first, second] => {
            if first.trim().is_empty() {
                (*second).to_owned()
            } else if looks_like_mime_or_type(second) {
                (*first).to_owned()
            } else {
                (*second).to_owned()
            }
        }
        [_, path, _] => (*path).to_owned(),
        _ => {
            // More than 3 colon-separated fields: either the description or the path
            // contained an unescaped `:`. The last segment is the MIME/type.
            let last_idx = parts.len() - 1;
            let candidate = unescape_bib_file(parts[last_idx - 1]);
            let first_mid = unescape_bib_file(parts[1]);
            if !looks_like_path_start(&candidate) && looks_like_path_start(&first_mid) {
                parts[1..last_idx].join(":")
            } else {
                parts[last_idx - 1].to_owned()
            }
        }
    };
    let unescaped = unescape_bib_file(&raw_path);
    let trimmed = unescaped.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}
