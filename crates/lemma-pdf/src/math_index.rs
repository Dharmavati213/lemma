//! Fast math structure indexer (theorems, definitions, lemmas, equations, bibliography entries)
//! and hover reference detector.

use std::collections::HashMap;

use crate::text::{PageText, TextLine, median_line_height};

/// Maximum vertical span (bp) captured in a theorem-like item's preview bounding box.
const MAX_STATEMENT_HEIGHT_BP: f64 = 280.0;
/// Maximum vertical span (bp) captured for equations and bibliography entries.
const MAX_SHORT_ITEM_HEIGHT_BP: f64 = 120.0;
/// Vertical proximity tolerance (bp) used by [`MathIndex::item_near`].
const ITEM_NEAR_TOLERANCE_BP: f64 = 24.0;
/// Maximum snippet length (in Unicode scalar values) stored on a [`MathItem`].
const MAX_SNIPPET_CHARS: usize = 200;

/// Kind of indexed mathematical item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MathItemKind {
    Theorem,
    Lemma,
    Proposition,
    Corollary,
    Definition,
    Example,
    Remark,
    Claim,
    Conjecture,
    Axiom,
    Fact,
    Observation,
    Notation,
    Exercise,
    Problem,
    Algorithm,
    Assumption,
    Question,
    Equation,
    BibEntry,
    Section,
    Figure,
    Table,
}

impl MathItemKind {
    /// Human-readable full name (e.g. `"Theorem"`, `"Definition"`).
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Theorem => "Theorem",
            Self::Lemma => "Lemma",
            Self::Proposition => "Proposition",
            Self::Corollary => "Corollary",
            Self::Definition => "Definition",
            Self::Example => "Example",
            Self::Remark => "Remark",
            Self::Claim => "Claim",
            Self::Conjecture => "Conjecture",
            Self::Axiom => "Axiom",
            Self::Fact => "Fact",
            Self::Observation => "Observation",
            Self::Notation => "Notation",
            Self::Exercise => "Exercise",
            Self::Problem => "Problem",
            Self::Algorithm => "Algorithm",
            Self::Assumption => "Assumption",
            Self::Question => "Question",
            Self::Equation => "Equation",
            Self::BibEntry => "Reference",
            Self::Section => "Section",
            Self::Figure => "Figure",
            Self::Table => "Table",
        }
    }

    /// Abbreviated label (e.g. `"Thm"`, `"Def"`, `"Eq"`).
    pub fn short_name(self) -> &'static str {
        match self {
            Self::Theorem => "Thm",
            Self::Lemma => "Lem",
            Self::Proposition => "Prop",
            Self::Corollary => "Cor",
            Self::Definition => "Def",
            Self::Example => "Ex",
            Self::Remark => "Rem",
            Self::Claim => "Clm",
            Self::Conjecture => "Conj",
            Self::Axiom => "Ax",
            Self::Fact => "Fact",
            Self::Observation => "Obs",
            Self::Notation => "Not",
            Self::Exercise => "Exer",
            Self::Problem => "Prob",
            Self::Algorithm => "Alg",
            Self::Assumption => "Assm",
            Self::Question => "Q",
            Self::Equation => "Eq",
            Self::BibEntry => "Ref",
            Self::Section => "Sec",
            Self::Figure => "Fig",
            Self::Table => "Tab",
        }
    }

    /// True for theorem-like environments that commonly share a single numbering counter in math
    /// books and papers.
    pub fn is_theorem_like(self) -> bool {
        matches!(
            self,
            Self::Theorem
                | Self::Lemma
                | Self::Proposition
                | Self::Corollary
                | Self::Definition
                | Self::Example
                | Self::Remark
                | Self::Claim
                | Self::Conjecture
                | Self::Axiom
                | Self::Fact
                | Self::Observation
                | Self::Notation
        )
    }
}

/// One indexed theorem, definition, equation, bibliography entry, or structural anchor.
#[derive(Clone, Debug, PartialEq)]
pub struct MathItem {
    pub kind: MathItemKind,
    /// Normalized display number or citation key (e.g. `"8.3"`, `"II.8.3"`, `"Har77"`).
    pub number: String,
    /// Optional title/attribution in parentheses or brackets (e.g. `"Yoneda Lemma"`).
    pub name: Option<String>,
    /// Display title (e.g. `"Theorem 8.3 (Yoneda Lemma)"`, `"(3.2)"`, `"[Har77]"`).
    pub title: String,
    /// 0-based page index.
    pub page: u32,
    /// Start y coordinate in bp (top-left origin) of the heading/anchor line.
    pub y_start_bp: f64,
    /// End y coordinate in bp (top-left origin) of the statement.
    pub y_end_bp: f64,
    /// `(x, y, width, height)` in bp (top-left origin) covering the statement cleanly for preview
    /// cropping.
    pub bbox_bp: (f64, f64, f64, f64),
    /// Short cleaned text excerpt of the item.
    pub snippet: String,
}

/// Document-wide index of mathematical items with O(1) resolution by `(kind, number)`, shared
/// theorem counters, unambiguous chapter-prefix suffixes, bibliography keys, and page y-position.
#[derive(Clone, Debug, Default)]
pub struct MathIndex {
    pub items: Vec<MathItem>,
    by_kind_num: HashMap<(MathItemKind, String), usize>,
    by_thm_num: HashMap<String, usize>,
    by_kind_suffix: HashMap<(MathItemKind, String), Option<usize>>,
    by_thm_suffix: HashMap<String, Option<usize>>,
    by_bib_exact: HashMap<String, usize>,
    by_bib_lower: HashMap<String, usize>,
    by_page: HashMap<u32, Vec<usize>>,
}

impl MathIndex {
    /// Builds a [`MathIndex`] from scanned items.
    pub fn build(items: Vec<MathItem>) -> Self {
        let mut by_kind_num = HashMap::with_capacity(items.len());
        let mut by_thm_num = HashMap::new();
        let mut by_kind_suffix: HashMap<(MathItemKind, String), Option<usize>> = HashMap::new();
        let mut by_thm_suffix: HashMap<String, Option<usize>> = HashMap::new();
        let mut by_bib_exact = HashMap::new();
        let mut by_bib_lower = HashMap::new();
        let mut by_page: HashMap<u32, Vec<usize>> = HashMap::new();

        for (idx, item) in items.iter().enumerate() {
            by_page.entry(item.page).or_default().push(idx);

            if item.kind == MathItemKind::BibEntry {
                let key = item.number.trim();
                if !key.is_empty() {
                    by_bib_exact.entry(key.to_string()).or_insert(idx);
                    by_bib_lower.entry(key.to_ascii_lowercase()).or_insert(idx);
                }
                continue;
            }

            let norm = normalize_number(&item.number);
            if norm.is_empty() {
                continue;
            }
            by_kind_num.entry((item.kind, norm.clone())).or_insert(idx);
            if item.kind.is_theorem_like() {
                by_thm_num.entry(norm.clone()).or_insert(idx);
            }

            if let Some(suffix) = number_suffix(&norm) {
                insert_unique(&mut by_kind_suffix, (item.kind, suffix.to_string()), idx);
                if item.kind.is_theorem_like() {
                    insert_unique(&mut by_thm_suffix, suffix.to_string(), idx);
                }
            }
        }

        Self {
            items,
            by_kind_num,
            by_thm_num,
            by_kind_suffix,
            by_thm_suffix,
            by_bib_exact,
            by_bib_lower,
            by_page,
        }
    }

    /// All indexed items in document order.
    pub fn items(&self) -> &[MathItem] {
        &self.items
    }

    /// Resolves a reference by optional kind and number.
    ///
    /// Resolution order:
    /// 1. Exact `(kind, normalized_number)` match.
    /// 2. Shared-counter fallback across theorem-like kinds when `kind` is theorem-like or `None`.
    /// 3. Unambiguous suffix match (e.g. `"8.3"` resolving `"II.8.3"`).
    pub fn resolve(&self, kind: Option<MathItemKind>, number: &str) -> Option<&MathItem> {
        let norm = normalize_number(number);
        if norm.is_empty() {
            return None;
        }
        match kind {
            Some(MathItemKind::BibEntry) => self.resolve_bib(number),
            Some(k) => {
                if let Some(&idx) = self.by_kind_num.get(&(k, norm.clone())) {
                    return Some(&self.items[idx]);
                }
                if k.is_theorem_like()
                    && let Some(&idx) = self.by_thm_num.get(&norm)
                {
                    return Some(&self.items[idx]);
                }
                if let Some(&Some(idx)) = self.by_kind_suffix.get(&(k, norm.clone())) {
                    return Some(&self.items[idx]);
                }
                if k.is_theorem_like()
                    && let Some(&Some(idx)) = self.by_thm_suffix.get(&norm)
                {
                    return Some(&self.items[idx]);
                }
                None
            }
            None => {
                if let Some(&idx) = self.by_thm_num.get(&norm) {
                    return Some(&self.items[idx]);
                }
                if let Some(&idx) = self
                    .by_kind_num
                    .get(&(MathItemKind::Equation, norm.clone()))
                {
                    return Some(&self.items[idx]);
                }
                if let Some(&idx) = self.by_kind_num.get(&(MathItemKind::Section, norm.clone())) {
                    return Some(&self.items[idx]);
                }
                if let Some(&Some(idx)) = self.by_thm_suffix.get(&norm) {
                    return Some(&self.items[idx]);
                }
                None
            }
        }
    }

    /// Resolves a bibliography citation key (exact match, then case-insensitive fallback).
    pub fn resolve_bib(&self, key: &str) -> Option<&MathItem> {
        let trimmed = key
            .trim()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(&idx) = self.by_bib_exact.get(trimmed) {
            return Some(&self.items[idx]);
        }
        let lower = trimmed.to_ascii_lowercase();
        self.by_bib_lower.get(&lower).map(|&idx| &self.items[idx])
    }

    /// Finds the indexed item on `page` whose `y_start_bp` is closest to `y_bp` within ~24 bp.
    pub fn item_near(&self, page: u32, y_bp: f64) -> Option<&MathItem> {
        if !y_bp.is_finite() {
            return None;
        }
        let indices = self.by_page.get(&page)?;
        let mut best: Option<(usize, f64)> = None;
        for &idx in indices {
            let dist = (self.items[idx].y_start_bp - y_bp).abs();
            if dist <= ITEM_NEAR_TOLERANCE_BP && best.is_none_or(|(_, d)| dist < d) {
                best = Some((idx, dist));
            }
        }
        best.map(|(idx, _)| &self.items[idx])
    }
}

/// A mathematical cross-reference or citation detected at a character position in page text.
#[derive(Clone, Debug, PartialEq)]
pub struct DetectedRef {
    /// Human-readable label for the matched reference (e.g. `"Theorem 8.3"`, `"(3.2)"`, `"[Har77]"`).
    pub label: String,
    pub kind: Option<MathItemKind>,
    pub number: String,
    pub is_bib: bool,
    /// Highlight rectangles `(x, y, width, height)` in bp, top-left origin.
    pub span_rects: Vec<(f64, f64, f64, f64)>,
    /// Inclusive `(start, end)` character indices in [`PageText::chars`].
    pub char_range: (usize, usize),
}

// ---------------------------------------------------------------------------
// Page scanning (indexing)
// ---------------------------------------------------------------------------

/// Scans one page's [`PageText`] for theorem-like headings, reversed-number headings, equation
/// tags, and bibliography entries.
///
/// Returns `(items, in_bib_after)` where `in_bib` tracks whether we have entered a `References`
/// or `Bibliography` section across pages.
pub fn scan_page_items(
    page_idx: u32,
    page_size: (f64, f64),
    text: &PageText,
    mut in_bib: bool,
) -> (Vec<MathItem>, bool) {
    if text.lines.is_empty() {
        return (Vec::new(), in_bib);
    }

    let has_boxes = text.has_boxes();
    let median_lh = median_line_height(&text.lines);
    let (page_w, page_h) = page_size;

    // Pre-extract trimmed text for every line once so forward boundary scans are cheap.
    let line_texts: Vec<String> = text
        .lines
        .iter()
        .map(|l| text.chars[l.start..l.end].iter().collect::<String>())
        .collect();

    // Classify every line up front so statement scans know where the next heading begins.
    let mut in_toc = false;
    let mut line_headings: Vec<LineClass> = Vec::with_capacity(text.lines.len());
    for (li, raw) in line_texts.iter().enumerate() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            line_headings.push(LineClass::Body);
            continue;
        }
        if is_toc_heading(trimmed) {
            in_toc = true;
            line_headings.push(LineClass::Body);
            continue;
        }
        if is_bib_section_heading(trimmed) {
            // Avoid flipping `in_bib` on a "References" entry inside a Table of Contents.
            let next_is_page_num = line_texts[li + 1..]
                .iter()
                .map(|s| s.trim())
                .find(|s| !s.is_empty())
                .is_some_and(|s| s.len() <= 4 && s.bytes().all(|b| b.is_ascii_digit()));
            let has_bib_entry_after = line_texts[li + 1..]
                .iter()
                .any(|s| parse_bib_entry_start(s.trim()).is_some());
            if (in_toc || next_is_page_num) && !has_bib_entry_after {
                line_headings.push(LineClass::Body);
                continue;
            }
            in_bib = true;
            in_toc = false;
            line_headings.push(LineClass::BibSection);
            continue;
        }

        let prev_info = li.checked_sub(1).map(|p| {
            let prev_gap = if has_boxes {
                text.lines[li].bbox.1 - text.lines[p].bbox.3
            } else {
                0.0
            };
            (line_texts[p].trim(), prev_gap)
        });

        if in_bib {
            if let Some(key) = parse_bib_entry_start(trimmed) {
                line_headings.push(LineClass::BibEntry(key));
                continue;
            }
            // An appendix after References can resume normal theorem headings.
            if let Some(h) = parse_standard_heading(trimmed, prev_info, median_lh) {
                in_bib = false;
                line_headings.push(LineClass::Heading(h));
                continue;
            }
            line_headings.push(LineClass::Body);
            continue;
        }

        if let Some(h) = parse_standard_heading(trimmed, prev_info, median_lh) {
            in_toc = false;
            line_headings.push(LineClass::Heading(h));
            continue;
        }
        if let Some(h) = parse_reversed_heading(trimmed) {
            in_toc = false;
            line_headings.push(LineClass::Heading(h));
            continue;
        }
        if let Some(eq) = parse_equation_tag(&text.lines[li], text, raw, page_w, has_boxes) {
            line_headings.push(LineClass::Equation(eq));
            continue;
        }
        line_headings.push(LineClass::Body);
    }

    let mut items = Vec::new();
    for li in 0..text.lines.len() {
        match &line_headings[li] {
            LineClass::Body | LineClass::BibSection => {}
            LineClass::BibEntry(key) => {
                let end_li = find_statement_end(
                    li,
                    &text.lines,
                    &line_texts,
                    &line_headings,
                    has_boxes,
                    median_lh,
                    MAX_SHORT_ITEM_HEIGHT_BP,
                );
                let (y_start, y_end, bbox) =
                    compute_item_bbox(li, end_li, &text.lines, page_size, has_boxes, 8.0, 6.0);
                let snippet = build_snippet(&line_texts[li..=end_li]);
                items.push(MathItem {
                    kind: MathItemKind::BibEntry,
                    number: key.clone(),
                    name: None,
                    title: format!("[{key}]"),
                    page: page_idx,
                    y_start_bp: y_start,
                    y_end_bp: y_end,
                    bbox_bp: bbox,
                    snippet,
                });
            }
            LineClass::Heading(h) => {
                let end_li = find_statement_end(
                    li,
                    &text.lines,
                    &line_texts,
                    &line_headings,
                    has_boxes,
                    median_lh,
                    MAX_STATEMENT_HEIGHT_BP,
                );
                let (y_start, y_end, bbox) =
                    compute_item_bbox(li, end_li, &text.lines, page_size, has_boxes, 8.0, 6.0);
                let snippet = build_snippet(&line_texts[li..=end_li]);
                let title = match &h.name {
                    Some(name) => format!("{} {} ({name})", h.kind.display_name(), h.number),
                    None => format!("{} {}", h.kind.display_name(), h.number),
                };
                items.push(MathItem {
                    kind: h.kind,
                    number: h.number.clone(),
                    name: h.name.clone(),
                    title,
                    page: page_idx,
                    y_start_bp: y_start,
                    y_end_bp: y_end,
                    bbox_bp: bbox,
                    snippet,
                });
            }
            LineClass::Equation(eq) => {
                let (start_li, end_li) =
                    expand_equation_lines(li, &text.lines, &line_headings, has_boxes);
                let (y_start, y_end, bbox) = compute_item_bbox(
                    start_li,
                    end_li,
                    &text.lines,
                    page_size,
                    has_boxes,
                    8.0,
                    14.0,
                );
                // Keep y_start anchored on the equation block, capped to MAX_SHORT_ITEM_HEIGHT_BP.
                let capped_h = bbox.3.min(MAX_SHORT_ITEM_HEIGHT_BP);
                let bbox = (
                    bbox.0,
                    bbox.1,
                    bbox.2,
                    capped_h.min((page_h - bbox.1).max(0.0)),
                );
                let snippet = build_snippet(&line_texts[start_li..=end_li]);
                items.push(MathItem {
                    kind: MathItemKind::Equation,
                    number: eq.clone(),
                    name: None,
                    title: format!("({eq})"),
                    page: page_idx,
                    y_start_bp: y_start,
                    y_end_bp: y_end,
                    bbox_bp: bbox,
                    snippet,
                });
            }
        }
    }

    (items, in_bib)
}

#[derive(Debug)]
struct ParsedHeading {
    kind: MathItemKind,
    number: String,
    name: Option<String>,
}

#[derive(Debug)]
enum LineClass {
    Body,
    BibSection,
    BibEntry(String),
    Heading(ParsedHeading),
    Equation(String),
}

fn is_toc_heading(trimmed: &str) -> bool {
    let clean = trimmed.trim_end_matches(['.', ':']).trim();
    clean.eq_ignore_ascii_case("contents") || clean.eq_ignore_ascii_case("table of contents")
}

fn is_bib_section_heading(trimmed: &str) -> bool {
    // Allow optional leading section number like "7 References" or "7. Bibliography".
    let rest = if let Some((_, after_num)) = parse_item_number_str(trimmed) {
        let after_num = after_num.strip_prefix('.').unwrap_or(after_num);
        let after_ws = after_num.trim_start();
        if after_ws.len() < after_num.len() {
            after_ws
        } else {
            trimmed
        }
    } else {
        trimmed
    };
    let clean = rest.trim_end_matches(['.', ':']).trim();
    clean.eq_ignore_ascii_case("references") || clean.eq_ignore_ascii_case("bibliography")
}

fn parse_bib_entry_start(trimmed: &str) -> Option<String> {
    let rest = trimmed.strip_prefix('[')?;
    let close = rest.find(']')?;
    if close == 0 || close > 32 {
        return None;
    }
    let key = rest[..close].trim();
    if key.is_empty() || key.contains('[') || !key.chars().any(|c| c.is_alphanumeric()) {
        return None;
    }
    Some(key.to_string())
}

/// Parses a standard heading at line start: `Theorem 8.3 (Yoneda Lemma).`, `THEOREM 8.3.`,
/// `Definition 2.1.4:`, `Theorem II.8.3 [Riemann-Roch]`, etc.
fn parse_standard_heading(
    trimmed: &str,
    prev_info: Option<(&str, f64)>,
    median_lh: f64,
) -> Option<ParsedHeading> {
    let (kw_word, rest) = split_leading_word(trimmed)?;
    let kind = heading_keyword_kind(kw_word)?;
    // Require whitespace after keyword (or `:` only if followed by number — standard headings have space).
    let after_ws = rest.trim_start();
    if after_ws.len() == rest.len() {
        return None;
    }
    let (number, after_num) = parse_item_number_str(after_ws)?;

    // Inspect what follows the number to distinguish real headings from wrapped prose references
    // like "... by\nTheorem 8.3 we deduce..." or "... in\nLemma 2.1, the map...".
    let is_all_caps = kw_word.len() >= 3
        && kw_word
            .chars()
            .filter(|c| c.is_alphabetic())
            .all(|c| c.is_uppercase());

    let (has_punct_after_num, rest_after_punct) =
        if let Some(r) = after_num.strip_prefix(['.', ':', '—', '–']) {
            (true, r)
        } else {
            (false, after_num)
        };

    // Extract optional `(Name)` or `[Name]` before or after punctuation.
    let (name, tail) = extract_optional_name(rest_after_punct, has_punct_after_num);

    // Strip a period/colon that follows `(Name)` as in `Theorem 8.3 (Yoneda Lemma).`
    let (has_punct_after_name, tail_after_name) = if name.is_some() {
        if let Some(r) = tail.strip_prefix(['.', ':', '—', '–']) {
            (true, r)
        } else {
            (false, tail)
        }
    } else {
        (false, tail)
    };

    let has_heading_punct = has_punct_after_num || has_punct_after_name;
    let at_eol = tail_after_name.trim().is_empty();

    // Reject obvious mid-sentence prose continuations like "Theorem 8.3," or "Theorem 8.3)".
    if !has_heading_punct
        && name.is_none()
        && let Some(first) = after_num.chars().next()
        && matches!(first, ',' | ';' | ')' | ']' | '?' | '!')
    {
        return None;
    }

    // Check if the previous line ended with a reference preposition (`by`, `see`, `in`, `from`, ...)
    // and there is no vertical gap — strong indicator of a wrapped prose reference!
    let prev_continues_ref = prev_info
        .is_some_and(|(prev, gap)| gap < (0.65 * median_lh).max(6.0) && ends_with_ref_intro(prev));
    if prev_continues_ref && name.is_none() && !is_all_caps {
        return None;
    }

    // If there's no `.`/`:`, no `(Name)`, not ALL CAPS, and not at end-of-line: require the
    // statement body to begin with an uppercase letter or math symbol (not a lowercase verb like
    // "Theorem 8.3 implies that...").
    if !has_heading_punct && name.is_none() && !is_all_caps && !at_eol {
        let body = tail_after_name.trim_start();
        let starts_statement = body
            .chars()
            .next()
            .is_some_and(|c| c.is_uppercase() || !c.is_alphabetic());
        if !starts_statement {
            return None;
        }
        // Also reject prose phrases like "Theorem 8.3 A."? No, "Theorem 8.3 A group G is..." is valid!
    }

    Some(ParsedHeading {
        kind,
        number: number.to_string(),
        name,
    })
}

/// Parses reversed-number headings: `8.3 Theorem.`, `8.3. Lemma`, `(8.3) Proposition.`,
/// `2.1.4 Definition.`, `II.8.3 Theorem (Name).`
fn parse_reversed_heading(trimmed: &str) -> Option<ParsedHeading> {
    let (paren_wrapped, rest) = if let Some(r) = trimmed.strip_prefix('(') {
        (true, r)
    } else {
        (false, trimmed)
    };
    let (number, mut after_num) = parse_item_number_str(rest)?;
    if paren_wrapped {
        after_num = after_num.strip_prefix(')')?;
    }
    let after_num = after_num.strip_prefix('.').unwrap_or(after_num);
    let after_ws = after_num.trim_start();
    if after_ws.len() == after_num.len() {
        return None;
    }
    let (kw_word, after_kw) = split_leading_word(after_ws)?;
    let kind = heading_keyword_kind(kw_word)?;
    // Disallow `Section`/`Figure`/`Table` in reversed style unless punctuated, to avoid matching
    // numbered text like "2.1 Table of contents".
    if matches!(
        kind,
        MathItemKind::Section | MathItemKind::Figure | MathItemKind::Table
    ) {
        return None;
    }

    let (has_punct, rest_after_punct) = if let Some(r) = after_kw.strip_prefix(['.', ':', '—', '–'])
    {
        (true, r)
    } else {
        (false, after_kw)
    };
    let (name, tail) = extract_optional_name(rest_after_punct, has_punct);
    let tail = if name.is_some() {
        tail.strip_prefix(['.', ':', '—', '–']).unwrap_or(tail)
    } else {
        tail
    };
    // Require boundary after keyword (punctuation, `(Name)`, EOL, or whitespace).
    if !has_punct
        && name.is_none()
        && !after_kw.is_empty()
        && !after_kw.starts_with(char::is_whitespace)
    {
        return None;
    }
    // Reject prose like "(2.1) Theorem implies..." where no punctuation/name and lowercase body.
    if !has_punct && name.is_none() && !tail.trim().is_empty() {
        let starts_upper = tail
            .trim_start()
            .chars()
            .next()
            .is_some_and(|c| c.is_uppercase());
        if !starts_upper {
            return None;
        }
    }

    Some(ParsedHeading {
        kind,
        number: number.to_string(),
        name,
    })
}

/// Extracts an optional `(Name)` or `[Name]` heading attribution.
fn extract_optional_name(rest: &str, preceded_by_punct: bool) -> (Option<String>, &str) {
    let trimmed = rest.trim_start();
    let (open, close) = match trimmed.as_bytes().first() {
        Some(b'(') => ('(', ')'),
        Some(b'[') => ('[', ']'),
        _ => return (None, rest),
    };
    let mut depth = 0usize;
    let mut end_byte = None;
    for (i, c) in trimmed.char_indices() {
        if c == open {
            depth += 1;
        } else if c == close {
            depth -= 1;
            if depth == 0 {
                end_byte = Some(i);
                break;
            }
        }
    }
    let Some(end) = end_byte else {
        return (None, rest);
    };
    let inner = trimmed[1..end].trim();
    if inner.is_empty() || inner.len() > 120 {
        return (None, rest);
    }
    // After a period (`Theorem 8.3. (1) Every...` or `Theorem 8.3. (a) Let...`), short item
    // markers are the start of a list inside the theorem, not the theorem's name.
    if preceded_by_punct && is_list_item_marker(inner) {
        return (None, rest);
    }
    (Some(inner.to_string()), &trimmed[end + 1..])
}

fn is_list_item_marker(s: &str) -> bool {
    if s.len() == 1 && s.chars().all(|c| c.is_ascii_alphanumeric()) {
        return true;
    }
    matches!(
        s,
        "i" | "ii" | "iii" | "iv" | "v" | "vi" | "I" | "II" | "III" | "IV"
    )
}

/// Detects an equation tag `(8.3)`, `(2.14)`, `(A.1)` at the far right or far left of a line,
/// or on a standalone tag line.
fn parse_equation_tag(
    line: &TextLine,
    text: &PageText,
    raw: &str,
    page_w: f64,
    has_boxes: bool,
) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() < 3 {
        return None;
    }

    // 1. Standalone tag line: `(8.3)`
    if let Some(inner) = trimmed.strip_prefix('(').and_then(|s| s.strip_suffix(')'))
        && is_equation_tag(inner)
    {
        if has_boxes && page_w > 0.0 {
            let (x1, _, x2, _) = line.bbox;
            if x1 > page_w * 0.68 || x2 < page_w * 0.25 || inner.contains('.') {
                return Some(inner.to_string());
            }
        } else {
            return Some(inner.to_string());
        }
    }

    // 2. Right-aligned equation tag at the end of the line: `... formula ... (8.3)`
    if trimmed.ends_with(')')
        && let Some(open_rel) = trimmed.rfind('(')
    {
        let inner = &trimmed[open_rel + 1..trimmed.len() - 1];
        let before = trimmed[..open_rel].trim_end();
        if !before.is_empty() && is_equation_tag(inner) {
            if has_boxes && page_w > 0.0 {
                // Find the char index of `(` on this line.
                let chars_before = raw.len() - raw.trim_end().len();
                let line_chars_trimmed_end = line.end.saturating_sub(chars_before);
                let tag_char_len = trimmed[open_rel..].chars().count();
                let tag_start = line_chars_trimmed_end.saturating_sub(tag_char_len);
                if tag_start > line.start && tag_start < text.boxes.len() {
                    let tag_x1 = text.boxes[tag_start].0;
                    let tag_x2 = text.boxes[line_chars_trimmed_end.saturating_sub(1)].2;
                    let prev_non_ws_x2 = (line.start..tag_start)
                        .rev()
                        .find(|&i| !text.chars[i].is_whitespace())
                        .map(|i| text.boxes[i].2)
                        .unwrap_or(0.0);
                    let gap = tag_x1 - prev_non_ws_x2;
                    // Far right margin OR clearly separated from the displayed formula.
                    if tag_x1 > page_w * 0.68 || (gap > 25.0 && tag_x2 > page_w * 0.55) {
                        return Some(inner.to_string());
                    }
                }
            } else {
                // Without boxes: require at least 2 spaces before `(` to avoid matching prose.
                let gap_slice = &trimmed[before.len()..open_rel];
                if gap_slice.len() >= 2 {
                    return Some(inner.to_string());
                }
            }
        }
    }

    // 3. Left-aligned equation tag (`leqno`): `(8.3)   formula...`
    if let Some(rest) = trimmed.strip_prefix('(')
        && let Some(close_rel) = rest.find(')')
    {
        let inner = &rest[..close_rel];
        let after = &rest[close_rel + 1..];
        if !after.trim().is_empty() && is_equation_tag(inner) {
            if has_boxes && page_w > 0.0 {
                let leading_ws = raw.chars().take_while(|c| c.is_whitespace()).count();
                let tag_chars = close_rel + 2; // '(' + inner + ')'
                let tag_end_idx = line.start + leading_ws + tag_chars - 1;
                if tag_end_idx < line.end && tag_end_idx < text.boxes.len() {
                    let tag_x2 = text.boxes[tag_end_idx].2;
                    let next_non_ws_x1 = (tag_end_idx + 1..line.end)
                        .find(|&i| !text.chars[i].is_whitespace())
                        .map(|i| text.boxes[i].0)
                        .unwrap_or(tag_x2);
                    let gap = next_non_ws_x1 - tag_x2;
                    // Avoid matching numbered list items like `(1) We assume...` unless there is a
                    // wide formula gap or dotted equation tag like `(2.14)`.
                    if tag_x2 < page_w * 0.25 && (gap > 25.0 || inner.contains('.')) {
                        return Some(inner.to_string());
                    }
                }
            } else if after.starts_with("  ") {
                return Some(inner.to_string());
            }
        }
    }

    None
}

fn is_equation_tag(s: &str) -> bool {
    if s.is_empty() || s.len() > 14 {
        return false;
    }
    if s == "*" || s == "**" || s == "†" || s == "‡" {
        return true;
    }
    // Must contain at least one digit and only allowed tag characters.
    let mut has_digit = false;
    for c in s.chars() {
        if c.is_ascii_digit() {
            has_digit = true;
        } else if !matches!(c, 'A'..='Z' | 'a'..='z' | '.' | '-' | '\'' | '*') {
            return false;
        }
    }
    if !has_digit {
        return false;
    }
    // Reject things like "1999" (a bare 4-digit year in prose) unless dotted.
    if s.len() >= 4 && s.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    true
}

/// Scans forward from heading line `start_li` to find the inclusive end line of the statement.
fn find_statement_end(
    start_li: usize,
    lines: &[TextLine],
    line_texts: &[String],
    classes: &[LineClass],
    has_boxes: bool,
    median_lh: f64,
    max_height: f64,
) -> usize {
    let y_start = lines[start_li].bbox.1;
    let gap_limit = (2.2 * median_lh).max(26.0);
    let mut end_li = start_li;

    for lj in (start_li + 1)..lines.len() {
        if !matches!(classes[lj], LineClass::Body) {
            break;
        }
        let trimmed = line_texts[lj].trim();
        if is_proof_start(trimmed) {
            break;
        }
        if has_boxes {
            let prev = &lines[lj - 1];
            let next = &lines[lj];
            if next.bbox.3 > next.bbox.1 && prev.bbox.3 > prev.bbox.1 {
                // Column jump (next line is higher on the page than previous line).
                if next.bbox.1 < prev.bbox.1 - 5.0 {
                    break;
                }
                let gap = next.bbox.1 - prev.bbox.3;
                if gap > gap_limit {
                    break;
                }
                if next.bbox.3 - y_start > max_height {
                    break;
                }
            }
        } else if lj - start_li >= 12 {
            break;
        }
        end_li = lj;
    }

    end_li
}

/// For an equation tag line (which Poppler sometimes emits as a separate line next to the formula),
/// expands `(start_li, end_li)` to include vertically overlapping or immediately adjacent formula
/// lines within ~16 bp.
fn expand_equation_lines(
    li: usize,
    lines: &[TextLine],
    classes: &[LineClass],
    has_boxes: bool,
) -> (usize, usize) {
    if !has_boxes {
        return (li, li);
    }
    let tag_y1 = lines[li].bbox.1;
    let tag_y2 = lines[li].bbox.3;
    if tag_y2 <= tag_y1 {
        return (li, li);
    }
    let mut start = li;
    let mut end = li;
    // Check one line before for overlapping displayed math.
    if li > 0
        && matches!(classes[li - 1], LineClass::Body)
        && lines[li - 1].bbox.3 > lines[li - 1].bbox.1
        && lines[li - 1].bbox.3 >= tag_y1 - 6.0
        && lines[li - 1].bbox.1 <= tag_y2 + 6.0
    {
        start = li - 1;
    }
    // Check one line after for overlapping displayed math.
    if li + 1 < lines.len()
        && matches!(classes[li + 1], LineClass::Body)
        && lines[li + 1].bbox.3 > lines[li + 1].bbox.1
        && lines[li + 1].bbox.1 <= tag_y2 + 6.0
        && lines[li + 1].bbox.3 >= tag_y1 - 6.0
    {
        end = li + 1;
    }
    (start, end)
}

fn is_proof_start(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    for prefix in [
        "proof.",
        "proof:",
        "proof of ",
        "sketch of proof",
        "sketch of the proof",
        "démonstration",
        "demonstration.",
        "beweis",
    ] {
        if lower.starts_with(prefix) {
            return true;
        }
    }
    lower == "proof"
}

fn compute_item_bbox(
    start_li: usize,
    end_li: usize,
    lines: &[TextLine],
    (page_w, page_h): (f64, f64),
    has_boxes: bool,
    pad_x: f64,
    pad_y: f64,
) -> (f64, f64, (f64, f64, f64, f64)) {
    if !has_boxes {
        return (0.0, 0.0, (0.0, 0.0, 0.0, 0.0));
    }
    let mut x1 = f64::INFINITY;
    let mut y1 = f64::INFINITY;
    let mut x2 = f64::NEG_INFINITY;
    let mut y2 = f64::NEG_INFINITY;
    for line in &lines[start_li..=end_li] {
        if line.bbox.2 > line.bbox.0 && line.bbox.3 > line.bbox.1 {
            x1 = x1.min(line.bbox.0);
            y1 = y1.min(line.bbox.1);
            x2 = x2.max(line.bbox.2);
            y2 = y2.max(line.bbox.3);
        }
    }
    if !x1.is_finite() {
        return (0.0, 0.0, (0.0, 0.0, 0.0, 0.0));
    }
    let y_start = lines[start_li].bbox.1;
    let y_end = y2;
    let bx1 = (x1 - pad_x).clamp(0.0, page_w.max(0.0));
    let by1 = (y1 - pad_y).clamp(0.0, page_h.max(0.0));
    let bx2 = (x2 + pad_x).clamp(bx1, page_w.max(bx1));
    let by2 = (y2 + pad_y).clamp(by1, page_h.max(by1));
    let h = (by2 - by1).min(MAX_STATEMENT_HEIGHT_BP);
    (y_start, y_end, (bx1, by1, (bx2 - bx1).max(0.0), h.max(0.0)))
}

fn build_snippet(lines: &[String]) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    for line in lines {
        for word in line.split_whitespace() {
            if !out.is_empty() {
                if count + 1 >= MAX_SNIPPET_CHARS {
                    out.push('…');
                    return out;
                }
                out.push(' ');
                count += 1;
            }
            for c in word.chars() {
                if count >= MAX_SNIPPET_CHARS {
                    out.push('…');
                    return out;
                }
                out.push(c);
                count += 1;
            }
        }
    }
    out
}

fn ends_with_ref_intro(prev_trimmed: &str) -> bool {
    let last = prev_trimmed
        .split_whitespace()
        .last()
        .unwrap_or("")
        .trim_start_matches(['(', '[']);
    let lower = last.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "by" | "in"
            | "from"
            | "see"
            | "of"
            | "to"
            | "with"
            | "via"
            | "cf."
            | "cf"
            | "using"
            | "applying"
            | "and"
            | "or"
            | "that"
            | "for"
    )
}

// ---------------------------------------------------------------------------
// Reference detection at cursor / hover position
// ---------------------------------------------------------------------------

/// Detects a mathematical cross-reference or bibliography citation at `char_idx` in `text`.
///
/// Handles:
/// - Explicit kind + number (`Theorem 8.3`, `Thm. 8.3`, `Def. 2.1`, `§ 4.2`, `Eq. (3.2)`, …)
/// - Line-wrapped references (`Theorem\n8.3`)
/// - Plural/compound lists (`Theorems 8.3 and 8.4`, `Thms. 8.3, 8.4, and 8.5`, `Lemmas 2.1–2.3`,
///   `Definitions 1.2 & 1.3`, `Equations (2.1) and (2.4)`), resolving the specific number under
///   `char_idx`
/// - Standalone parenthesized equation references (`(8.3)`, `(A.1)`, or `by (1)`)
/// - Bibliography citations (`[Har77]`, `[12]`, `[12, 15]`, `[Har77, Thm. II.8.3]`)
pub fn find_reference_at(text: &PageText, char_idx: usize) -> Option<DetectedRef> {
    if char_idx >= text.chars.len() {
        return None;
    }

    // Build a window spanning the previous, current, and next visual line so wrapped references
    // like "Theorem\n8.3" or "Theorems 8.3 and\n8.4" are detected seamlessly.
    let (win_start, win_end) = reference_window(text, char_idx);
    let slice = &text.chars[win_start..win_end];
    let rel = char_idx - win_start;

    // 1. Citation brackets `[Har77]`, `[12, 15]`, `[Har77, Thm. II.8.3]`.
    if let Some(bib) = detect_citation_at(text, slice, win_start, rel) {
        return Some(bib);
    }

    // 2. Explicit kind + number(s), including plural/compound lists.
    if let Some(r) = detect_explicit_ref_at(text, slice, win_start, rel) {
        return Some(r);
    }

    // 3. Standalone parenthesized equation reference `(8.3)`, `(A.1)`, `by (1)`.
    detect_paren_equation_at(text, slice, win_start, rel)
}

fn reference_window(text: &PageText, char_idx: usize) -> (usize, usize) {
    if text.lines.is_empty() {
        return (0, text.chars.len());
    }
    let li = text.line_index_at(char_idx).unwrap_or_else(|| {
        // char_idx is on a `\n`: attach to the line immediately before it.
        char_idx
            .checked_sub(1)
            .and_then(|p| text.line_index_at(p))
            .unwrap_or(0)
    });
    let start = if li > 0 {
        text.lines[li - 1].start
    } else {
        text.lines[li].start
    };
    let end = if li + 1 < text.lines.len() {
        text.lines[li + 1].end
    } else {
        text.lines[li].end
    };
    (start, end.min(text.chars.len()))
}

fn detect_citation_at(
    text: &PageText,
    slice: &[char],
    win_start: usize,
    rel: usize,
) -> Option<DetectedRef> {
    // Search backward for `[` without crossing `]`.
    let mut open = rel;
    loop {
        if slice[open] == '[' {
            break;
        }
        if slice[open] == ']' && open != rel {
            return None;
        }
        if open == 0 || rel - open > 120 {
            return None;
        }
        open -= 1;
    }
    // Search forward for matching `]` without crossing another `[`.
    let mut close = rel;
    loop {
        if slice[close] == ']' {
            break;
        }
        if slice[close] == '[' && close != open {
            return None;
        }
        close += 1;
        if close >= slice.len() || close - open > 120 {
            return None;
        }
    }
    if close <= open + 1 {
        return None;
    }

    // Split inside `[...]` on `,` or `;`.
    let mut parts: Vec<(usize, usize, String)> = Vec::new();
    let mut seg_start = open + 1;
    for i in (open + 1)..=close {
        if i == close || slice[i] == ',' || slice[i] == ';' {
            let mut s = seg_start;
            let mut e = i;
            while s < e && slice[s].is_whitespace() {
                s += 1;
            }
            while e > s && slice[e - 1].is_whitespace() {
                e -= 1;
            }
            if s < e {
                let raw: String = slice[s..e]
                    .iter()
                    .map(|&c| if c == '\n' { ' ' } else { c })
                    .collect();
                parts.push((s, e - 1, raw));
            }
            seg_start = i + 1;
        }
    }
    if parts.is_empty() {
        return None;
    }

    let single = parts.len() == 1;
    for (idx, (ps, pe, key)) in parts.iter().enumerate() {
        if !is_citation_key(key) {
            continue;
        }
        let hit = (rel >= *ps && rel <= *pe)
            || (single && (rel == open || rel == close))
            || (idx == 0 && rel == open);
        if hit {
            let (abs_s, abs_e) = if single {
                (win_start + open, win_start + close)
            } else {
                (win_start + *ps, win_start + *pe)
            };
            let span_rects = text.selection_rects(abs_s, abs_e);
            return Some(DetectedRef {
                label: format!("[{key}]"),
                kind: Some(MathItemKind::BibEntry),
                number: key.clone(),
                is_bib: true,
                span_rects,
                char_range: (abs_s, abs_e),
            });
        }
    }

    None
}

fn is_citation_key(key: &str) -> bool {
    if key.is_empty() || key.len() > 32 {
        return false;
    }
    if !key.chars().any(|c| c.is_alphanumeric()) {
        return false;
    }
    // Reject sub-locators like `Thm. II.8.3`, `p. 42`, `pp. 10-12`, `Ch. 2`, `Sec. 3`, `§2`.
    let first_word = key.split_whitespace().next().unwrap_or("");
    let lower = first_word.trim_end_matches('.').to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "p" | "pp"
            | "page"
            | "pages"
            | "ch"
            | "chap"
            | "chapter"
            | "vol"
            | "part"
            | "thm"
            | "theorem"
            | "lem"
            | "lemma"
            | "prop"
            | "proposition"
            | "cor"
            | "corollary"
            | "def"
            | "defn"
            | "definition"
            | "rem"
            | "rmk"
            | "remark"
            | "ex"
            | "example"
            | "sec"
            | "section"
            | "eq"
            | "eqn"
            | "equation"
            | "fig"
            | "figure"
            | "table"
            | "see"
            | "cf"
    ) || key.starts_with('§')
    {
        return false;
    }
    // Allow typical BibTeX / alpha / numeric citation keys (e.g. `Har77`, `12`, `AGV72`, `SGA 4`,
    // `B-G99`, `EGA IV`). Reject long multi-word prose.
    key.split_whitespace().count() <= 2
        && key
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ':' | '+' | '.' | ' ' | '\''))
}

fn detect_explicit_ref_at(
    text: &PageText,
    slice: &[char],
    win_start: usize,
    rel: usize,
) -> Option<DetectedRef> {
    let mut i = 0;
    while i < slice.len() {
        // Try matching a reference keyword starting at `i`.
        if let Some((kind, kw_end, allow_no_ws)) = match_ref_keyword(slice, i) {
            let mut pos = kw_end;
            let ws_start = pos;
            while pos < slice.len() && slice[pos].is_whitespace() {
                pos += 1;
            }
            let had_ws = pos > ws_start;
            let starts_paren = pos < slice.len() && slice[pos] == '(';
            if had_ws || allow_no_ws || starts_paren {
                // Parse one or more numbers (supports plural/compound lists).
                if let Some((first_s, first_e, first_num)) = parse_ref_number_chars(slice, pos) {
                    let first_range = (i, first_e);
                    if rel >= first_range.0 && rel <= first_range.1 {
                        let abs_s = win_start + first_range.0;
                        let abs_e = win_start + first_range.1;
                        return Some(make_ref(text, kind, first_num, abs_s, abs_e));
                    }
                    // Scan subsequent numbers in a compound list: `,`, `and`, `&`, `–`, `—`, `-`, `to`.
                    let mut cursor = first_e + 1;
                    let _ = first_s;
                    while let Some(next_pos) = consume_list_separator(slice, cursor) {
                        if let Some((ns, ne, num)) = parse_ref_number_chars(slice, next_pos) {
                            if rel >= ns && rel <= ne {
                                let abs_s = win_start + ns;
                                let abs_e = win_start + ne;
                                return Some(make_ref(text, kind, num, abs_s, abs_e));
                            }
                            cursor = ne + 1;
                        } else {
                            break;
                        }
                    }
                    i = cursor;
                    continue;
                }
            }
            i = kw_end;
            continue;
        }
        i += 1;
    }
    None
}

fn make_ref(
    text: &PageText,
    kind: MathItemKind,
    number: String,
    abs_s: usize,
    abs_e: usize,
) -> DetectedRef {
    let label = if kind == MathItemKind::Equation {
        format!("({number})")
    } else {
        format!("{} {number}", kind.display_name())
    };
    let span_rects = text.selection_rects(abs_s, abs_e);
    DetectedRef {
        label,
        kind: Some(kind),
        number,
        is_bib: false,
        span_rects,
        char_range: (abs_s, abs_e),
    }
}

/// Matches a reference keyword at `slice[start..]` and returns `(kind, end_exclusive, allow_no_ws)`.
fn match_ref_keyword(slice: &[char], start: usize) -> Option<(MathItemKind, usize, bool)> {
    let c = slice[start];
    // Section sign `§` or `§§` (no preceding word boundary required if after space/paren/etc.).
    if c == '§' {
        let mut end = start + 1;
        if end < slice.len() && slice[end] == '§' {
            end += 1;
        }
        return Some((MathItemKind::Section, end, true));
    }
    if !c.is_ascii_alphabetic() {
        return None;
    }
    // Require word boundary before keyword.
    if start > 0 && slice[start - 1].is_alphanumeric() {
        return None;
    }
    let mut end = start;
    while end < slice.len() && slice[end].is_ascii_alphabetic() {
        end += 1;
    }
    let word: String = slice[start..end]
        .iter()
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    let has_dot = end < slice.len() && slice[end] == '.';
    let (kind, allow_dot) = ref_keyword_kind(&word)?;
    let kw_end = if has_dot && allow_dot { end + 1 } else { end };
    // Ensure we're not inside a longer word.
    if kw_end < slice.len() && slice[kw_end].is_alphanumeric() {
        return None;
    }
    Some((kind, kw_end, false))
}

/// Maps a lowercase keyword (without trailing `.`) to `(MathItemKind, allow_trailing_dot)`.
fn ref_keyword_kind(word: &str) -> Option<(MathItemKind, bool)> {
    Some(match word {
        "theorem" | "theorems" => (MathItemKind::Theorem, false),
        "thm" | "thms" => (MathItemKind::Theorem, true),
        "lemma" | "lemmas" | "lemmata" => (MathItemKind::Lemma, false),
        "lem" | "lems" => (MathItemKind::Lemma, true),
        "proposition" | "propositions" => (MathItemKind::Proposition, false),
        "prop" | "props" => (MathItemKind::Proposition, true),
        "corollary" | "corollaries" => (MathItemKind::Corollary, false),
        "cor" | "cors" => (MathItemKind::Corollary, true),
        "definition" | "definitions" => (MathItemKind::Definition, false),
        "def" | "defs" | "defn" | "defns" => (MathItemKind::Definition, true),
        "example" | "examples" => (MathItemKind::Example, false),
        "ex" | "exs" => (MathItemKind::Example, true),
        "remark" | "remarks" => (MathItemKind::Remark, false),
        "rem" | "rems" | "rmk" | "rmks" => (MathItemKind::Remark, true),
        "claim" | "claims" => (MathItemKind::Claim, false),
        "conjecture" | "conjectures" => (MathItemKind::Conjecture, false),
        "conj" | "conjs" => (MathItemKind::Conjecture, true),
        "axiom" | "axioms" => (MathItemKind::Axiom, false),
        "ax" => (MathItemKind::Axiom, true),
        "fact" | "facts" => (MathItemKind::Fact, false),
        "observation" | "observations" => (MathItemKind::Observation, false),
        "obs" => (MathItemKind::Observation, true),
        "notation" | "notations" => (MathItemKind::Notation, false),
        "exercise" | "exercises" => (MathItemKind::Exercise, false),
        "exer" => (MathItemKind::Exercise, true),
        "problem" | "problems" => (MathItemKind::Problem, false),
        "prob" => (MathItemKind::Problem, true),
        "algorithm" | "algorithms" => (MathItemKind::Algorithm, false),
        "alg" => (MathItemKind::Algorithm, true),
        "assumption" | "assumptions" => (MathItemKind::Assumption, false),
        "assm" => (MathItemKind::Assumption, true),
        "question" | "questions" => (MathItemKind::Question, false),
        "section" | "sections" => (MathItemKind::Section, false),
        "sec" | "secs" => (MathItemKind::Section, true),
        "figure" | "figures" => (MathItemKind::Figure, false),
        "fig" | "figs" => (MathItemKind::Figure, true),
        "table" | "tables" => (MathItemKind::Table, false),
        "tab" | "tabs" => (MathItemKind::Table, true),
        "equation" | "equations" => (MathItemKind::Equation, false),
        "eq" | "eqs" | "eqn" | "eqns" => (MathItemKind::Equation, true),
        _ => return None,
    })
}

/// Parses an item number at `slice[start..]` (optionally wrapped in `(...)`), returning
/// `(start_inclusive, end_inclusive, clean_number)`.
fn parse_ref_number_chars(slice: &[char], start: usize) -> Option<(usize, usize, String)> {
    if start >= slice.len() {
        return None;
    }
    let wrapped = slice[start] == '(';
    let inner_start = if wrapped { start + 1 } else { start };
    if inner_start >= slice.len() {
        return None;
    }
    let rest: String = slice[inner_start..slice.len().min(inner_start + 24)]
        .iter()
        .collect();
    let (num, _) = parse_item_number_str(&rest)?;
    let num_len = num.chars().count();
    let num_end = inner_start + num_len - 1;
    if wrapped {
        let close = num_end + 1;
        if close < slice.len() && slice[close] == ')' {
            return Some((start, close, num.to_string()));
        }
        return None;
    }
    Some((start, num_end, num.to_string()))
}

/// Consumes a list separator (`,`, `and`, `&`, `, and`, `–`, `—`, `-`, `to`) after a reference
/// number and returns the start index of the next potential number.
fn consume_list_separator(slice: &[char], mut pos: usize) -> Option<usize> {
    let orig = pos;
    while pos < slice.len() && slice[pos].is_whitespace() {
        pos += 1;
    }
    if pos >= slice.len() {
        return None;
    }
    // Range dashes: `–`, `—`, `-` (no spaces required around dashes, e.g. `2.1–2.3`).
    if matches!(slice[pos], '–' | '—' | '-') {
        pos += 1;
        while pos < slice.len() && slice[pos].is_whitespace() {
            pos += 1;
        }
        return (pos < slice.len()).then_some(pos);
    }
    let mut consumed_sep = false;
    if slice[pos] == ',' {
        consumed_sep = true;
        pos += 1;
        while pos < slice.len() && slice[pos].is_whitespace() {
            pos += 1;
        }
    }
    // Optional `and` / `&` / `to` (allowed alone or after `,`).
    if pos < slice.len() && slice[pos] == '&' {
        consumed_sep = true;
        pos += 1;
        while pos < slice.len() && slice[pos].is_whitespace() {
            pos += 1;
        }
    } else if pos + 3 <= slice.len()
        && slice[pos].eq_ignore_ascii_case(&'a')
        && slice[pos + 1].eq_ignore_ascii_case(&'n')
        && slice[pos + 2].eq_ignore_ascii_case(&'d')
        && (pos + 3 == slice.len() || !slice[pos + 3].is_alphanumeric())
        && (consumed_sep || pos > orig)
    {
        consumed_sep = true;
        pos += 3;
        while pos < slice.len() && slice[pos].is_whitespace() {
            pos += 1;
        }
    } else if !consumed_sep
        && pos + 2 <= slice.len()
        && slice[pos].eq_ignore_ascii_case(&'t')
        && slice[pos + 1].eq_ignore_ascii_case(&'o')
        && (pos + 2 == slice.len() || !slice[pos + 2].is_alphanumeric())
        && pos > orig
    {
        consumed_sep = true;
        pos += 2;
        while pos < slice.len() && slice[pos].is_whitespace() {
            pos += 1;
        }
    }

    (consumed_sep && pos < slice.len()).then_some(pos)
}

/// Detects standalone parenthesized equation references `(8.3)`, `(2.14)`, `(A.1)`, or `by (1)`.
fn detect_paren_equation_at(
    text: &PageText,
    slice: &[char],
    win_start: usize,
    rel: usize,
) -> Option<DetectedRef> {
    let mut open = rel;
    loop {
        if slice[open] == '(' {
            break;
        }
        if slice[open] == ')' && open != rel {
            return None;
        }
        if open == 0 || rel - open > 18 {
            return None;
        }
        open -= 1;
    }
    let mut close = rel;
    loop {
        if slice[close] == ')' {
            break;
        }
        if slice[close] == '(' && close != open {
            return None;
        }
        close += 1;
        if close >= slice.len() || close - open > 18 {
            return None;
        }
    }
    if close <= open + 1 {
        return None;
    }
    let raw: String = slice[open + 1..close].iter().collect();
    let inner = raw.trim();
    if inner.is_empty() || inner.len() > 14 {
        return None;
    }

    // Must be a valid item/equation number (dotted like `8.3` / `A.1` or 1–3 digits).
    let (parsed, rest) = parse_item_number_str(inner)?;
    if !rest.is_empty() {
        return None;
    }

    let is_dotted_or_alpha = parsed.contains('.');
    let is_short_digits =
        !parsed.is_empty() && parsed.len() <= 3 && parsed.bytes().all(|b| b.is_ascii_digit());

    if !is_dotted_or_alpha {
        if !is_short_digits {
            return None;
        }
        if !preceded_by_eq_trigger(slice, open) {
            return None;
        }
    }

    let abs_s = win_start + open;
    let abs_e = win_start + close;
    let span_rects = text.selection_rects(abs_s, abs_e);
    Some(DetectedRef {
        label: format!("({parsed})"),
        kind: Some(MathItemKind::Equation),
        number: parsed.to_string(),
        is_bib: false,
        span_rects,
        char_range: (abs_s, abs_e),
    })
}

fn preceded_by_eq_trigger(slice: &[char], open_paren: usize) -> bool {
    let mut end = open_paren;
    // Skip whitespace and allow lists like `by (1) and (2)` by skipping back across `,`/`and`/`&` + `(...)`.
    loop {
        while end > 0 && slice[end - 1].is_whitespace() {
            end -= 1;
        }
        if end == 0 {
            return false;
        }
        // Extract preceding token.
        let mut start = end;
        if slice[start - 1] == '.' {
            start -= 1;
        }
        while start > 0 && slice[start - 1].is_ascii_alphabetic() {
            start -= 1;
        }
        if start < end {
            let token: String = slice[start..end]
                .iter()
                .map(|c| c.to_ascii_lowercase())
                .collect();
            if matches!(
                token.as_str(),
                "by" | "in"
                    | "from"
                    | "see"
                    | "cf."
                    | "cf"
                    | "via"
                    | "of"
                    | "with"
                    | "using"
                    | "equation"
                    | "equations"
                    | "eq."
                    | "eq"
                    | "eqs."
                    | "eqs"
                    | "eqn."
                    | "eqn"
                    | "formula"
                    | "formulas"
                    | "equality"
                    | "inequality"
                    | "identity"
                    | "relation"
                    | "relations"
                    | "into"
                    | "compare"
                    | "combining"
                    | "substitute"
                    | "substituting"
            ) {
                return true;
            }
            if token == "and" {
                end = start;
                // Skip back over a preceding `(...)` or `,`.
                while end > 0 && (slice[end - 1].is_whitespace() || slice[end - 1] == ',') {
                    end -= 1;
                }
                if end > 0 && slice[end - 1] == ')' {
                    let mut p = end - 1;
                    while p > 0 && slice[p] != '(' && end - p < 16 {
                        p -= 1;
                    }
                    if slice[p] == '(' {
                        end = p;
                        continue;
                    }
                }
            }
            return false;
        }
        // Handle `,` or `&` in `(1), (2)` or `(1) & (2)`.
        if matches!(slice[end - 1], ',' | '&') {
            end -= 1;
            while end > 0 && slice[end - 1].is_whitespace() {
                end -= 1;
            }
            if end > 0 && slice[end - 1] == ')' {
                let mut p = end - 1;
                while p > 0 && slice[p] != '(' && end - p < 16 {
                    p -= 1;
                }
                if slice[p] == '(' {
                    end = p;
                    continue;
                }
            }
        }
        return false;
    }
}

// ---------------------------------------------------------------------------
// Shared parsing & normalization helpers
// ---------------------------------------------------------------------------

fn heading_keyword_kind(word: &str) -> Option<MathItemKind> {
    let lower = word.trim_end_matches('.').to_ascii_lowercase();
    Some(match lower.as_str() {
        "theorem" => MathItemKind::Theorem,
        "lemma" => MathItemKind::Lemma,
        "proposition" => MathItemKind::Proposition,
        "corollary" => MathItemKind::Corollary,
        "definition" => MathItemKind::Definition,
        "example" => MathItemKind::Example,
        "remark" => MathItemKind::Remark,
        "claim" => MathItemKind::Claim,
        "conjecture" => MathItemKind::Conjecture,
        "axiom" => MathItemKind::Axiom,
        "fact" => MathItemKind::Fact,
        "observation" => MathItemKind::Observation,
        "notation" => MathItemKind::Notation,
        "exercise" => MathItemKind::Exercise,
        "problem" => MathItemKind::Problem,
        "algorithm" => MathItemKind::Algorithm,
        "assumption" => MathItemKind::Assumption,
        "question" => MathItemKind::Question,
        "section" => MathItemKind::Section,
        "figure" | "fig" => MathItemKind::Figure,
        "table" => MathItemKind::Table,
        _ => return None,
    })
}

/// Splits a leading alphabetic word (with optional trailing `.` for abbreviations like `Fig.`).
fn split_leading_word(s: &str) -> Option<(&str, &str)> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
        i += 1;
    }
    if i == 0 {
        return None;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
    }
    Some((&s[..i], &s[i..]))
}

/// Parses an item number at the start of `s`: e.g. `8.3`, `2.1.4`, `II.8.3`, `A.2`, `1`, `3.2a`,
/// `4.1'`. Returns `(number, remainder)`.
fn parse_item_number_str(s: &str) -> Option<(&str, &str)> {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return None;
    }

    let mut pos = 0;
    // First segment: either digits, OR uppercase prefix (Appendix letter `A` or Roman numeral
    // `I`/`II`/`III`/`IV`/`V`/`VI`/`X`...) followed by `.` and a digit.
    if bytes[0].is_ascii_digit() {
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            pos += 1;
        }
    } else if bytes[0].is_ascii_uppercase() {
        let mut p = 0;
        while p < bytes.len() && p < 6 && bytes[p].is_ascii_uppercase() {
            p += 1;
        }
        // Must be a single appendix letter (`A.2`) or Roman numeral (`II.8.3`) followed by `.digit`.
        let valid_prefix = p == 1 || bytes[..p].iter().all(|b| matches!(b, b'I' | b'V' | b'X'));
        if !valid_prefix
            || p + 1 >= bytes.len()
            || bytes[p] != b'.'
            || !bytes[p + 1].is_ascii_digit()
        {
            return None;
        }
        pos = p;
    } else {
        return None;
    }

    // Consume `.digit+` segments.
    while pos + 1 < bytes.len() && bytes[pos] == b'.' && bytes[pos + 1].is_ascii_digit() {
        pos += 1;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            pos += 1;
        }
    }

    // Optional single trailing lowercase letter (`2.3a`) or prime (`2.3'`), only when followed by
    // a non-alphanumeric boundary (so `1st` or `2x` is not eaten).
    if pos < bytes.len()
        && (bytes[pos].is_ascii_lowercase() || bytes[pos] == b'\'')
        && (pos + 1 == bytes.len() || !bytes[pos + 1].is_ascii_alphanumeric())
    {
        pos += 1;
    }

    // Ensure the number does not run straight into letters (e.g. `1st` or `3x`).
    if pos < bytes.len() && bytes[pos].is_ascii_alphabetic() {
        return None;
    }

    Some((&s[..pos], &s[pos..]))
}

fn normalize_number(s: &str) -> String {
    let trimmed = s
        .trim()
        .trim_start_matches(['(', '['])
        .trim_end_matches([')', ']', '.', ':'])
        .trim();
    let mut out = String::with_capacity(trimmed.len());
    for c in trimmed.chars() {
        if !c.is_whitespace() {
            out.push(c.to_ascii_lowercase());
        }
    }
    out
}

/// Returns the suffix after a leading chapter/part prefix (e.g. `"8.3"` from `"ii.8.3"` or
/// `"a.2.3"` -> `"2.3"`), if present.
fn number_suffix(norm: &str) -> Option<&str> {
    let dot = norm.find('.')?;
    let prefix = &norm[..dot];
    let suffix = &norm[dot + 1..];
    if suffix.is_empty() {
        return None;
    }
    // Only strip a non-numeric chapter/part prefix (`ii.8.3` -> `8.3`, `a.8.3` -> `8.3`) OR a
    // 3+-component number (`1.8.3` -> `8.3`) so `8.3` does not spuriously match bare `3`.
    let alpha_prefix = prefix.bytes().all(|b| b.is_ascii_alphabetic());
    if alpha_prefix || suffix.contains('.') {
        Some(suffix)
    } else {
        None
    }
}

fn insert_unique<K: Eq + std::hash::Hash>(map: &mut HashMap<K, Option<usize>>, key: K, idx: usize) {
    map.entry(key)
        .and_modify(|slot| *slot = None)
        .or_insert(Some(idx));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lays out monospace lines (width 6 bp, height 10 bp) at given `(x, y)` coordinates.
    fn page_with_lines(lines: &[(&str, f64, f64)]) -> PageText {
        let mut chars = Vec::new();
        let mut boxes = Vec::new();
        for (li, &(text, x0, y0)) in lines.iter().enumerate() {
            if li > 0 {
                chars.push('\n');
                boxes.push((0.0, 0.0, 0.0, 0.0));
            }
            for (ci, c) in text.chars().enumerate() {
                let x = x0 + ci as f64 * 6.0;
                chars.push(c);
                boxes.push((x, y0, x + 6.0, y0 + 10.0));
            }
        }
        PageText::from_parts(chars, boxes)
    }

    const LETTER: (f64, f64) = (612.0, 792.0);

    #[test]
    fn scans_standard_reversed_equations_and_bibliography() {
        let pt = page_with_lines(&[
            ("Theorem 8.3 (Yoneda Lemma). For any functor F,", 72.0, 80.0),
            ("Nat(h_A, F) is naturally isomorphic to F(A).", 72.0, 94.0),
            ("Proof. Immediate by chasing the identity.", 72.0, 108.0),
            ("2.1.4 Definition. A sheaf is a presheaf.", 72.0, 140.0),
            (
                "II.8.3 Proposition [Riemann-Roch]. Let X be a curve.",
                72.0,
                180.0,
            ),
            ("f(x) = g(x)", 200.0, 230.0),
            ("(3.2)", 500.0, 230.0),
            ("References", 72.0, 300.0),
            ("[Har77] R. Hartshorne, Algebraic Geometry,", 72.0, 320.0),
            ("Springer GTM 52, 1977.", 96.0, 334.0),
            (
                "[12] S. Mac Lane, Categories for the Working Mathematician.",
                72.0,
                354.0,
            ),
        ]);

        let (items, in_bib) = scan_page_items(0, LETTER, &pt, false);
        assert!(in_bib);

        let index = MathIndex::build(items);

        // Exact lookup for Theorem 8.3 with name and stopped before "Proof."
        let yoneda = index.resolve(Some(MathItemKind::Theorem), "8.3").unwrap();
        assert_eq!(yoneda.title, "Theorem 8.3 (Yoneda Lemma)");
        assert_eq!(yoneda.name.as_deref(), Some("Yoneda Lemma"));
        assert!(!yoneda.snippet.contains("Proof"));
        assert!(yoneda.y_end_bp < 108.0);

        // Shared counter fallback: asking for Lemma 8.3 resolves Theorem 8.3.
        assert_eq!(
            index
                .resolve(Some(MathItemKind::Lemma), "8.3")
                .map(|i| &i.title),
            Some(&yoneda.title)
        );

        // Reversed-number style heading.
        let def = index
            .resolve(Some(MathItemKind::Definition), "2.1.4")
            .unwrap();
        assert_eq!(def.title, "Definition 2.1.4");

        // Reversed-number with Roman prefix + bracketed name, plus unambiguous suffix lookup.
        let rr = index
            .resolve(Some(MathItemKind::Proposition), "II.8.3")
            .unwrap();
        assert_eq!(rr.title, "Proposition II.8.3 (Riemann-Roch)");
        assert_eq!(
            index
                .resolve(Some(MathItemKind::Proposition), "8.3")
                .map(|i| &i.number),
            Some(&"8.3".to_string()),
            "exact shared-counter 8.3 takes priority over suffix"
        );

        // Equation (3.2) merges vertically overlapping formula line.
        let eq = index.resolve(Some(MathItemKind::Equation), "3.2").unwrap();
        assert_eq!(eq.title, "(3.2)");
        assert!(eq.snippet.contains("f(x)"));

        // Bibliography lookup (exact & case-insensitive).
        let har = index.resolve_bib("Har77").unwrap();
        assert_eq!(har.title, "[Har77]");
        assert!(har.snippet.contains("Springer GTM 52"));
        assert_eq!(index.resolve_bib("har77"), Some(har));
        assert_eq!(
            index.resolve_bib("12").map(|i| i.title.as_str()),
            Some("[12]")
        );

        // item_near snaps within 24 bp.
        assert_eq!(
            index.item_near(0, 88.0).map(|i| &i.title),
            Some(&yoneda.title)
        );
        assert_eq!(index.item_near(0, 500.0), None);
    }

    #[test]
    fn unambiguous_suffix_resolves_when_unique_and_returns_none_when_ambiguous() {
        let pt = page_with_lines(&[
            ("Theorem II.4.1. Unique suffix.", 72.0, 80.0),
            ("Lemma I.5.2. First.", 72.0, 120.0),
            ("Lemma II.5.2. Second.", 72.0, 160.0),
        ]);
        let (items, _) = scan_page_items(0, LETTER, &pt, false);
        let index = MathIndex::build(items);

        assert_eq!(
            index
                .resolve(Some(MathItemKind::Theorem), "4.1")
                .map(|i| i.number.as_str()),
            Some("II.4.1")
        );
        assert_eq!(index.resolve(Some(MathItemKind::Lemma), "5.2"), None);
    }

    #[test]
    fn wrapped_prose_reference_is_not_indexed_as_heading() {
        let pt = page_with_lines(&[
            ("We now conclude directly by", 72.0, 80.0),
            ("Theorem 8.3 that the map is bijective.", 72.0, 94.0),
            ("In particular, see", 72.0, 108.0),
            ("Lemma 2.1, which gives the bound.", 72.0, 122.0),
        ]);
        let (items, _) = scan_page_items(0, LETTER, &pt, false);
        assert!(
            items.is_empty(),
            "expected no false headings, got {items:?}"
        );
    }

    #[test]
    fn finds_explicit_plural_wrapped_equation_and_citation_references() {
        let pt = page_with_lines(&[
            ("By Theorems 8.3, 8.4, and 8.5 we see", 72.0, 80.0),
            ("that Lemmas 2.1–2.3 and Eq. (3.2) hold.", 72.0, 94.0),
            (
                "Compare also (A.1) and by (4) and (5), plus Theorem",
                72.0,
                108.0,
            ),
            ("9.1. See [Har77, Thm. II.8.3] and [12, 15].", 72.0, 122.0),
            ("Finally check §4.2 and § 5.1.", 72.0, 136.0),
        ]);
        let full: String = pt.chars.iter().collect();
        let idx_of = |needle: &str| {
            let byte_pos = full
                .find(needle)
                .unwrap_or_else(|| panic!("missing {needle}"));
            full[..byte_pos].chars().count()
        };

        // Plural list: hovering "8.3" -> Theorem 8.3 covering "Theorems 8.3".
        let r83 = find_reference_at(&pt, idx_of("8.3")).unwrap();
        assert_eq!(r83.kind, Some(MathItemKind::Theorem));
        assert_eq!(r83.number, "8.3");
        assert!(!r83.span_rects.is_empty());

        // Hovering "8.4" -> Theorem 8.4 covering "8.4".
        let r84 = find_reference_at(&pt, idx_of("8.4")).unwrap();
        assert_eq!(r84.kind, Some(MathItemKind::Theorem));
        assert_eq!(r84.number, "8.4");
        assert_eq!(r84.char_range, (idx_of("8.4"), idx_of("8.4") + 2));

        // Hovering "8.5" -> Theorem 8.5.
        let r85 = find_reference_at(&pt, idx_of("8.5")).unwrap();
        assert_eq!(r85.kind, Some(MathItemKind::Theorem));
        assert_eq!(r85.number, "8.5");

        // En-dash range: hovering "2.3" in "Lemmas 2.1–2.3".
        let r23 = find_reference_at(&pt, idx_of("2.3")).unwrap();
        assert_eq!(r23.kind, Some(MathItemKind::Lemma));
        assert_eq!(r23.number, "2.3");

        // Explicit Eq. (3.2).
        let eq32 = find_reference_at(&pt, idx_of("3.2")).unwrap();
        assert_eq!(eq32.kind, Some(MathItemKind::Equation));
        assert_eq!(eq32.number, "3.2");

        // Standalone dotted equation (A.1).
        let eqa1 = find_reference_at(&pt, idx_of("A.1")).unwrap();
        assert_eq!(eqa1.kind, Some(MathItemKind::Equation));
        assert_eq!(eqa1.number, "A.1");

        // Trigger-word single-digit equations `by (4) and (5)`.
        let eq4 = find_reference_at(&pt, idx_of("(4)") + 1).unwrap();
        assert_eq!(eq4.kind, Some(MathItemKind::Equation));
        assert_eq!(eq4.number, "4");
        let eq5 = find_reference_at(&pt, idx_of("(5)") + 1).unwrap();
        assert_eq!(eq5.kind, Some(MathItemKind::Equation));
        assert_eq!(eq5.number, "5");

        // Wrapped across line break: "Theorem\n9.1".
        let wrapped = find_reference_at(&pt, idx_of("9.1")).unwrap();
        assert_eq!(wrapped.kind, Some(MathItemKind::Theorem));
        assert_eq!(wrapped.number, "9.1");
        assert_eq!(wrapped.span_rects.len(), 2);

        // Citation `[Har77, Thm. II.8.3]`: hovering `Har77`.
        let har = find_reference_at(&pt, idx_of("Har77") + 1).unwrap();
        assert!(har.is_bib);
        assert_eq!(har.number, "Har77");

        // Multi-citation `[12, 15]`: hovering `12` and `15`.
        let c12 = find_reference_at(&pt, idx_of("12")).unwrap();
        assert!(c12.is_bib);
        assert_eq!(c12.number, "12");
        let c15 = find_reference_at(&pt, idx_of("15")).unwrap();
        assert!(c15.is_bib);
        assert_eq!(c15.number, "15");

        // Section signs `§4.2` and `§ 5.1`.
        let s42 = find_reference_at(&pt, idx_of("4.2")).unwrap();
        assert_eq!(s42.kind, Some(MathItemKind::Section));
        assert_eq!(s42.number, "4.2");
        let s51 = find_reference_at(&pt, idx_of("5.1")).unwrap();
        assert_eq!(s51.kind, Some(MathItemKind::Section));
        assert_eq!(s51.number, "5.1");
    }
}
