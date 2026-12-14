//! Fast math structure indexer (theorems, equations, bibliography) and hover reference detector.

use crate::text::{PageText, TextLine, median_line_height};
use std::{collections::HashMap, sync::OnceLock};

const MAX_STMT_H: f64 = 280.0;
const MAX_SHORT_H: f64 = 120.0;
const ITEM_NEAR_TOL: f64 = 24.0;
const MAX_SNIPPET: usize = 200;

macro_rules! math_kinds {
    ($($v:ident)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum MathItemKind { $($v),* }
        const KIND_ORDER: &[MathItemKind] = &[$(MathItemKind::$v),*];
    };
}
math_kinds! {
    Theorem Lemma Proposition Corollary Definition Example Remark Claim Conjecture Axiom Fact
    Observation Notation Exercise Problem Algorithm Assumption Question Equation BibEntry Section Figure Table
}

crate::pub_structs! {
    struct Spec { kind: MathItemKind, name: &'static str, short: &'static str, flags: u8, full: &'static str, abbr: &'static str }
    #[derive(Clone, Debug, PartialEq)]
    pub struct MathItem {
        pub kind: MathItemKind, pub number: String, pub name: Option<String>, pub title: String,
        pub page: u32, pub y_start_bp: f64, pub y_end_bp: f64, pub bbox_bp: (f64, f64, f64, f64), pub snippet: String,
    }
    #[derive(Clone, Debug, PartialEq)]
    pub struct DetectedRef {
        pub label: String, pub kind: Option<MathItemKind>, pub number: String, pub is_bib: bool,
        pub span_rects: Vec<(f64, f64, f64, f64)>, pub char_range: (usize, usize),
    }
    #[derive(Clone, Debug, Default)]
    pub struct MathIndex {
        pub items: Vec<MathItem>, by_num: HashMap<(Option<MathItemKind>, String), usize>,
        by_suf: HashMap<(Option<MathItemKind>, String), Option<usize>>,
        by_bib: HashMap<String, usize>, by_bib_lc: HashMap<String, usize>, by_page: HashMap<u32, Vec<usize>>,
    }
}
crate::pub_enums! {
    enum LineClass { Body, BibSec, Bib(String), Head(MathItemKind, String, Option<String>), Eq(String) }
}

fn specs() -> &'static [Spec] {
    static S: OnceLock<Vec<Spec>> = OnceLock::new();
    S.get_or_init(|| {
        const RAW: &str = "\
Theorem|Thm|3|theorem theorems|thm thms;Lemma|Lem|3|lemma lemmas lemmata|lem lems;\
Proposition|Prop|3|proposition propositions|prop props;Corollary|Cor|3|corollary corollaries|cor cors;\
Definition|Def|3|definition definitions|def defs defn defns;Example|Ex|3|example examples|ex exs;\
Remark|Rem|3|remark remarks|rem rems rmk rmks;Claim|Clm|3|claim claims|;\
Conjecture|Conj|3|conjecture conjectures|conj conjs;Axiom|Ax|3|axiom axioms|ax;\
Fact|Fact|3|fact facts|;Observation|Obs|3|observation observations|obs;\
Notation|Not|3|notation notations|;Exercise|Exer|2|exercise exercises|exer;\
Problem|Prob|2|problem problems|prob;Algorithm|Alg|2|algorithm algorithms|alg;\
Assumption|Assm|2|assumption assumptions|assm;Question|Q|2|question questions|;\
Equation|Eq|0|equation equations|eq eqs eqn eqns;Reference|Ref|0||;\
Section|Sec|2|section sections|sec secs;Figure|Fig|2|figure figures|fig figs;Table|Tab|2|table tables|tab tabs";
        RAW.split(';').zip(KIND_ORDER.iter().copied()).map(|(line, kind)| {
            let mut p = line.split('|');
            let mut n = || p.next().unwrap();
            Spec { kind, name: n(), short: n(), flags: n().parse().unwrap(), full: n(), abbr: n() }
        }).collect()
    })
}

impl MathItemKind {
    pub fn display_name(self) -> &'static str {
        specs()[self as usize].name
    }
    pub fn short_name(self) -> &'static str {
        specs()[self as usize].short
    }
    pub fn is_theorem_like(self) -> bool {
        specs()[self as usize].flags & 1 != 0
    }
}

impl MathIndex {
    pub fn build(items: Vec<MathItem>) -> Self {
        let mut d = Self {
            by_num: HashMap::with_capacity(items.len()),
            ..Self::default()
        };
        for (idx, it) in items.iter().enumerate() {
            d.by_page.entry(it.page).or_default().push(idx);
            if it.kind == MathItemKind::BibEntry {
                let k = it.number.trim();
                if !k.is_empty() {
                    d.by_bib.entry(k.into()).or_insert(idx);
                    d.by_bib_lc.entry(k.to_ascii_lowercase()).or_insert(idx);
                }
                continue;
            }
            let norm = norm_num(&it.number);
            if norm.is_empty() {
                continue;
            }
            let thm = it.kind.is_theorem_like();
            d.by_num.entry((Some(it.kind), norm.clone())).or_insert(idx);
            if thm {
                d.by_num.entry((None, norm.clone())).or_insert(idx);
            }
            if let Some(suf) = num_suffix(&norm) {
                for key in [Some(it.kind)].into_iter().chain(thm.then_some(None)) {
                    d.by_suf
                        .entry((key, suf.into()))
                        .and_modify(|s| *s = None)
                        .or_insert(Some(idx));
                }
            }
        }
        d.items = items;
        d
    }
    pub fn items(&self) -> &[MathItem] {
        &self.items
    }
    pub fn resolve(&self, kind: Option<MathItemKind>, number: &str) -> Option<&MathItem> {
        if kind == Some(MathItemKind::BibEntry) {
            return self.resolve_bib(number);
        }
        let n = norm_num(number);
        if n.is_empty() {
            return None;
        }
        let get = |k| self.by_num.get(&(k, n.clone())).copied();
        let suf = |k| self.by_suf.get(&(k, n.clone())).copied().flatten();
        let idx = match kind {
            Some(k) => {
                let t = k.is_theorem_like();
                get(Some(k))
                    .or_else(|| t.then(|| get(None))?)
                    .or_else(|| suf(Some(k)))
                    .or_else(|| t.then(|| suf(None))?)
            }
            None => get(None)
                .or_else(|| get(Some(MathItemKind::Equation)))
                .or_else(|| get(Some(MathItemKind::Section)))
                .or_else(|| suf(None)),
        }?;
        Some(&self.items[idx])
    }
    pub fn resolve_bib(&self, key: &str) -> Option<&MathItem> {
        let t = key
            .trim()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .trim();
        let i = (!t.is_empty()).then(|| {
            self.by_bib
                .get(t)
                .or_else(|| self.by_bib_lc.get(&t.to_ascii_lowercase()))
        })??;
        Some(&self.items[*i])
    }
    pub fn item_near(&self, page: u32, y_bp: f64) -> Option<&MathItem> {
        if !y_bp.is_finite() {
            return None;
        }
        self.by_page
            .get(&page)?
            .iter()
            .filter_map(|&i| {
                let d = (self.items[i].y_start_bp - y_bp).abs();
                (d <= ITEM_NEAR_TOL).then_some((i, d))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| &self.items[i])
    }
}

/// Skips `poppler_page_get_text_layout` when no candidate heading/equation/bib line exists.
pub(crate) fn scan_poppler_page(
    page: &poppler::Page,
    page_idx: u32,
    in_bib: bool,
) -> (Vec<MathItem>, bool) {
    let Some(raw) = page.text() else {
        return (Vec::new(), in_bib);
    };
    let cand = !raw.is_empty()
        && raw.lines().any(|line| {
            let t = line.trim();
            !t.is_empty()
                && (is_bib_heading(t)
                    || (in_bib && t.starts_with('['))
                    || split_word(t).is_some_and(|(w, _)| heading_kind(w).is_some())
                    || (!in_bib
                        && (t.starts_with('(') || t.ends_with(')') || parse_num(t).is_some())))
        });
    if !cand {
        return (Vec::new(), in_bib);
    }
    let pt = PageText::from_parts(raw.chars().collect(), crate::text::text_layout(page));
    scan_page_items(page_idx, page.size(), &pt, in_bib)
}

pub fn scan_page_items(
    page: u32,
    sz: (f64, f64),
    text: &PageText,
    mut in_bib: bool,
) -> (Vec<MathItem>, bool) {
    if text.lines.is_empty() {
        return (Vec::new(), in_bib);
    }
    let (hb, med, (pw, ph)) = (text.has_boxes(), median_line_height(&text.lines), sz);
    let lts: Vec<String> = text
        .lines
        .iter()
        .map(|l| text.chars[l.start..l.end].iter().collect())
        .collect();
    let (mut in_toc, mut cls) = (false, Vec::with_capacity(text.lines.len()));
    for (li, raw) in lts.iter().enumerate() {
        let (t, clean) = (raw.trim(), raw.trim().trim_end_matches(['.', ':']).trim());
        let c = if t.is_empty() {
            LineClass::Body
        } else if clean.eq_ignore_ascii_case("contents")
            || clean.eq_ignore_ascii_case("table of contents")
        {
            in_toc = true;
            LineClass::Body
        } else if is_bib_heading(t) {
            let rest = &lts[li + 1..];
            let np = rest
                .iter()
                .map(|s| s.trim())
                .find(|s| !s.is_empty())
                .is_some_and(|s| s.len() <= 4 && s.bytes().all(|b| b.is_ascii_digit()));
            if (in_toc || np) && !rest.iter().any(|s| parse_bib_start(s.trim()).is_some()) {
                LineClass::Body
            } else {
                (in_bib, in_toc) = (true, false);
                LineClass::BibSec
            }
        } else {
            let prev = li.checked_sub(1).map(|p| {
                (
                    lts[p].trim(),
                    if hb {
                        text.lines[li].bbox.1 - text.lines[p].bbox.3
                    } else {
                        0.0
                    },
                )
            });
            if in_bib {
                if let Some(k) = parse_bib_start(t) {
                    LineClass::Bib(k)
                } else if let Some((k, n, nm)) = parse_std_heading(t, prev, med) {
                    in_bib = false;
                    LineClass::Head(k, n, nm)
                } else {
                    LineClass::Body
                }
            } else if let Some((k, n, nm)) =
                parse_std_heading(t, prev, med).or_else(|| parse_rev_heading(t))
            {
                in_toc = false;
                LineClass::Head(k, n, nm)
            } else if let Some(eq) = parse_eq_tag(&text.lines[li], text, raw, pw, hb) {
                LineClass::Eq(eq)
            } else {
                LineClass::Body
            }
        };
        cls.push(c);
    }
    let mut items = Vec::new();
    let end = |s: usize, mh: f64| stmt_end(s, &text.lines, &lts, &cls, hb, med, mh);
    let mut push = |kind: MathItemKind,
                    number: String,
                    name: Option<String>,
                    (s, e): (usize, usize),
                    py,
                    cap| {
        let title = match kind {
            MathItemKind::BibEntry => format!("[{number}]"),
            MathItemKind::Equation => format!("({number})"),
            _ => match &name {
                Some(m) => format!("{} {number} ({m})", kind.display_name()),
                None => format!("{} {number}", kind.display_name()),
            },
        };
        let (y_start_bp, y_end_bp, mut bbox_bp) = item_bbox(s, e, &text.lines, sz, hb, py);
        if cap < MAX_STMT_H {
            bbox_bp.3 = bbox_bp.3.min(cap).min((ph - bbox_bp.1).max(0.0));
        }
        let snippet = build_snippet(&lts[s..=e]);
        items.push(MathItem {
            kind,
            number,
            name,
            title,
            page,
            y_start_bp,
            y_end_bp,
            bbox_bp,
            snippet,
        });
    };
    for li in 0..text.lines.len() {
        match &cls[li] {
            LineClass::Body | LineClass::BibSec => {}
            LineClass::Bib(k) => push(
                MathItemKind::BibEntry,
                k.clone(),
                None,
                (li, end(li, MAX_SHORT_H)),
                6.0,
                MAX_STMT_H,
            ),
            LineClass::Head(k, n, nm) => push(
                *k,
                n.clone(),
                nm.clone(),
                (li, end(li, MAX_STMT_H)),
                6.0,
                MAX_STMT_H,
            ),
            LineClass::Eq(eq) => push(
                MathItemKind::Equation,
                eq.clone(),
                None,
                expand_eq(li, &text.lines, &cls, hb),
                14.0,
                MAX_SHORT_H,
            ),
        }
    }
    (items, in_bib)
}

fn is_bib_heading(t: &str) -> bool {
    let r = parse_num(t)
        .map(|(_, r)| r.strip_prefix('.').unwrap_or(r))
        .filter(|r| r.starts_with(char::is_whitespace))
        .map_or(t, str::trim_start);
    let c = r.trim_end_matches(['.', ':']).trim();
    c.eq_ignore_ascii_case("references") || c.eq_ignore_ascii_case("bibliography")
}
fn parse_bib_start(t: &str) -> Option<String> {
    let rest = t.strip_prefix('[')?;
    let c = rest.find(']')?;
    let k = rest[..c].trim();
    (c > 0 && c <= 32 && !k.is_empty() && !k.contains('[') && k.chars().any(char::is_alphanumeric))
        .then(|| k.into())
}
fn parse_tail(after: &str) -> (bool, Option<String>, &str) {
    fn sp(s: &str) -> (bool, &str) {
        s.strip_prefix(['.', ':', '—', '–'])
            .map_or((false, s), |r| (true, r))
    }
    let (p1, r1) = sp(after);
    let (name, tail) = extract_opt_name(r1, p1);
    let (p2, tail) = if name.is_some() {
        sp(tail)
    } else {
        (false, tail)
    };
    (p1 || p2, name, tail)
}
fn parse_std_heading(
    t: &str,
    prev: Option<(&str, f64)>,
    med: f64,
) -> Option<(MathItemKind, String, Option<String>)> {
    let (kw, rest) = split_word(t)?;
    let (kind, aw) = (heading_kind(kw)?, rest.trim_start());
    let (num, an) = (aw.len() != rest.len()).then(|| parse_num(aw))??;
    let caps = kw.len() >= 3
        && kw
            .chars()
            .filter(|c| c.is_alphabetic())
            .all(char::is_uppercase);
    let (hp, name, tail) = parse_tail(an);
    let low = tail
        .trim_start()
        .chars()
        .next()
        .is_some_and(char::is_lowercase);
    let bad =
        !hp && name.is_none() && (an.starts_with([',', ';', ')', ']', '?', '!']) || (!caps && low));
    let intro = !caps
        && name.is_none()
        && prev.is_some_and(|(p, g)| g < (0.65 * med).max(6.0) && ends_with_ref_intro(p));
    (!bad && !intro).then(|| (kind, num.into(), name))
}
fn parse_rev_heading(t: &str) -> Option<(MathItemKind, String, Option<String>)> {
    let (par, rest) = t.strip_prefix('(').map_or((false, t), |r| (true, r));
    let (num, mut a) = parse_num(rest)?;
    if par {
        a = a.strip_prefix(')')?;
    }
    let a = a.strip_prefix('.').unwrap_or(a);
    let aw = a.trim_start();
    let (kw, ak) = (aw.len() != a.len()).then(|| split_word(aw))??;
    let kind = heading_kind(kw)?;
    if matches!(
        kind,
        MathItemKind::Section | MathItemKind::Figure | MathItemKind::Table
    ) {
        return None;
    }
    let (hp, name, tail) = parse_tail(ak);
    let bad = tail
        .trim_start()
        .chars()
        .next()
        .is_some_and(|c| !c.is_uppercase());
    (hp || name.is_some() || ((ak.is_empty() || ak.starts_with(char::is_whitespace)) && !bad))
        .then(|| (kind, num.into(), name))
}
fn extract_opt_name(rest: &str, after_p: bool) -> (Option<String>, &str) {
    let t = rest.trim_start();
    let (op, cl) = match t.as_bytes().first() {
        Some(b'(') => ('(', ')'),
        Some(b'[') => ('[', ']'),
        _ => return (None, rest),
    };
    let mut d = 0usize;
    let Some(end) = t.char_indices().find_map(|(i, c)| {
        if c == op {
            d += 1;
        } else if c == cl {
            d -= 1;
            if d == 0 {
                return Some(i);
            }
        }
        None
    }) else {
        return (None, rest);
    };
    let inner = t[1..end].trim();
    let lm = (inner.len() == 1 && inner.bytes().all(|b| b.is_ascii_alphanumeric()))
        || matches!(
            inner,
            "i" | "ii" | "iii" | "iv" | "v" | "vi" | "I" | "II" | "III" | "IV"
        );
    if inner.is_empty() || inner.len() > 120 || (after_p && lm) {
        (None, rest)
    } else {
        (Some(inner.into()), &t[end + 1..])
    }
}

fn parse_eq_tag(line: &TextLine, text: &PageText, raw: &str, pw: f64, hb: bool) -> Option<String> {
    let t = raw.trim();
    if t.len() < 3 {
        return None;
    }
    if let Some(s) = t.strip_prefix('(').and_then(|s| s.strip_suffix(')'))
        && is_eq_tag(s)
        && (!hb
            || pw <= 0.0
            || line.bbox.0 > pw * 0.68
            || line.bbox.2 < pw * 0.25
            || s.contains('.'))
    {
        return Some(s.into());
    }
    if t.ends_with(')')
        && let Some(o) = t.rfind('(')
    {
        let (s, bef) = (&t[o + 1..t.len() - 1], t[..o].trim_end());
        if !bef.is_empty() && is_eq_tag(s) {
            if hb && pw > 0.0 {
                let ei = line.end.saturating_sub(raw.len() - raw.trim_end().len());
                let ts = ei.saturating_sub(t[o..].chars().count());
                if ts > line.start && ts < text.boxes.len() {
                    let (tx1, tx2) = (text.boxes[ts].0, text.boxes[ei.saturating_sub(1)].2);
                    let px2 = (line.start..ts)
                        .rev()
                        .find(|&i| !text.chars[i].is_whitespace())
                        .map_or(0.0, |i| text.boxes[i].2);
                    if tx1 > pw * 0.68 || (tx1 - px2 > 25.0 && tx2 > pw * 0.55) {
                        return Some(s.into());
                    }
                }
            } else if o - bef.len() >= 2 {
                return Some(s.into());
            }
        }
    }
    if let Some(rest) = t.strip_prefix('(')
        && let Some(c) = rest.find(')')
    {
        let (s, aft) = (&rest[..c], &rest[c + 1..]);
        if !aft.trim().is_empty() && is_eq_tag(s) {
            if hb && pw > 0.0 {
                let te =
                    line.start + raw.chars().take_while(|ch| ch.is_whitespace()).count() + c + 1;
                if te < line.end && te < text.boxes.len() {
                    let tx2 = text.boxes[te].2;
                    let nx1 = (te + 1..line.end)
                        .find(|&i| !text.chars[i].is_whitespace())
                        .map_or(tx2, |i| text.boxes[i].0);
                    if tx2 < pw * 0.25 && (nx1 - tx2 > 25.0 || s.contains('.')) {
                        return Some(s.into());
                    }
                }
            } else if aft.starts_with("  ") {
                return Some(s.into());
            }
        }
    }
    None
}
fn is_eq_tag(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 14
        && (matches!(s, "*" | "**" | "†" | "‡")
            || (s
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '\'' | '*'))
                && s.bytes().any(|b| b.is_ascii_digit())
                && !(s.len() >= 4 && s.bytes().all(|b| b.is_ascii_digit()))))
}
fn stmt_end(
    s: usize,
    ls: &[TextLine],
    ts: &[String],
    cls: &[LineClass],
    hb: bool,
    med: f64,
    mh: f64,
) -> usize {
    let (y0, gl, mut end) = (ls[s].bbox.1, (2.2 * med).max(26.0), s);
    for j in (s + 1)..ls.len() {
        if !matches!(cls[j], LineClass::Body) || is_proof_start(ts[j].trim()) {
            break;
        }
        if hb {
            let (p, n) = (&ls[j - 1].bbox, &ls[j].bbox);
            if n.3 > n.1 && p.3 > p.1 && (n.1 < p.1 - 5.0 || n.1 - p.3 > gl || n.3 - y0 > mh) {
                break;
            }
        } else if j - s >= 12 {
            break;
        }
        end = j;
    }
    end
}
fn expand_eq(li: usize, ls: &[TextLine], cls: &[LineClass], hb: bool) -> (usize, usize) {
    if !hb || ls[li].bbox.3 <= ls[li].bbox.1 {
        return (li, li);
    }
    let (y1, y2) = (ls[li].bbox.1, ls[li].bbox.3);
    let ov = |j: usize| {
        let b = ls[j].bbox;
        matches!(cls[j], LineClass::Body) && b.3 > b.1 && b.3 >= y1 - 6.0 && b.1 <= y2 + 6.0
    };
    (
        li - usize::from(li > 0 && ov(li - 1)),
        li + usize::from(li + 1 < ls.len() && ov(li + 1)),
    )
}
fn is_proof_start(t: &str) -> bool {
    const PFX: &str = "proof.|proof:|proof of |sketch of proof|sketch of the proof|démonstration|demonstration.|beweis";
    t.eq_ignore_ascii_case("proof")
        || PFX.split('|').any(|p| {
            t.len() >= p.len()
                && t.is_char_boundary(p.len())
                && t[..p.len()].eq_ignore_ascii_case(p)
        })
}
fn item_bbox(
    s: usize,
    e: usize,
    ls: &[TextLine],
    (pw, ph): (f64, f64),
    hb: bool,
    py: f64,
) -> (f64, f64, (f64, f64, f64, f64)) {
    let bb = hb.then(|| {
        ls[s..=e]
            .iter()
            .map(|l| l.bbox)
            .filter(|b| b.2 > b.0 && b.3 > b.1)
            .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)))
    });
    let Some(Some((x1, y1, x2, y2))) = bb else {
        return (0., 0., (0., 0., 0., 0.));
    };
    let (bx1, by1) = (
        (x1 - 8.0).clamp(0.0, pw.max(0.0)),
        (y1 - py).clamp(0.0, ph.max(0.0)),
    );
    let (bw, bh) = (
        ((x2 + 8.0).clamp(bx1, pw.max(bx1)) - bx1).max(0.0),
        ((y2 + py).clamp(by1, ph.max(by1)) - by1).clamp(0.0, MAX_STMT_H),
    );
    (ls[s].bbox.1, y2, (bx1, by1, bw, bh))
}
fn build_snippet(lines: &[String]) -> String {
    let (mut out, mut n) = (String::new(), 0usize);
    for w in lines.iter().flat_map(|l| l.split_whitespace()) {
        for c in (!out.is_empty())
            .then_some(' ')
            .into_iter()
            .chain(w.chars())
        {
            if n >= MAX_SNIPPET {
                out.push('…');
                return out;
            }
            out.push(c);
            n += 1;
        }
    }
    out
}
fn ends_with_ref_intro(prev: &str) -> bool {
    let last = prev
        .split_whitespace()
        .last()
        .unwrap_or("")
        .trim_start_matches(['(', '[']);
    "by in from see of to with via cf. cf using applying and or that for"
        .split(' ')
        .any(|w| last.eq_ignore_ascii_case(w))
}

pub fn find_reference_at(text: &PageText, ci: usize) -> Option<DetectedRef> {
    if ci >= text.chars.len() {
        return None;
    }
    let (ws, we) = if text.lines.is_empty() {
        (0, text.chars.len())
    } else {
        let li = text
            .line_index_at(ci)
            .or_else(|| ci.checked_sub(1).and_then(|p| text.line_index_at(p)))
            .unwrap_or(0);
        (
            text.lines[li.saturating_sub(1)].start,
            text.lines[(li + 1).min(text.lines.len() - 1)]
                .end
                .min(text.chars.len()),
        )
    };
    let (sl, rel) = (&text.chars[ws..we], ci - ws);
    detect_citation(text, sl, ws, rel)
        .or_else(|| detect_explicit(text, sl, ws, rel))
        .or_else(|| detect_paren_eq(text, sl, ws, rel))
}
fn find_enclosing(
    s: &[char],
    rel: usize,
    op: char,
    cl: char,
    max: usize,
) -> Option<(usize, usize)> {
    let (mut o, mut c) = (rel, rel);
    while s[o] != op {
        if (s[o] == cl && o != rel) || o == 0 || rel - o > max {
            return None;
        }
        o -= 1;
    }
    while s[c] != cl {
        if (s[c] == op && c != o) || c + 1 >= s.len() || c + 1 - o > max {
            return None;
        }
        c += 1;
    }
    (c > o + 1).then_some((o, c))
}
fn mk_ref(text: &PageText, kind: MathItemKind, number: String, a: usize, b: usize) -> DetectedRef {
    let label = match kind {
        MathItemKind::BibEntry => format!("[{number}]"),
        MathItemKind::Equation => format!("({number})"),
        _ => format!("{} {number}", kind.display_name()),
    };
    let (is_bib, span_rects) = (kind == MathItemKind::BibEntry, text.selection_rects(a, b));
    DetectedRef {
        label,
        kind: Some(kind),
        number,
        is_bib,
        span_rects,
        char_range: (a, b),
    }
}
fn detect_citation(text: &PageText, s: &[char], ws: usize, rel: usize) -> Option<DetectedRef> {
    let (op, cl) = find_enclosing(s, rel, '[', ']', 120)?;
    let (mut parts, mut seg) = (Vec::new(), op + 1);
    for i in (op + 1)..=cl {
        if i == cl || matches!(s[i], ',' | ';') {
            let (mut a, mut b) = (seg, i);
            while a < b && s[a].is_whitespace() {
                a += 1;
            }
            while b > a && s[b - 1].is_whitespace() {
                b -= 1;
            }
            if a < b {
                parts.push((
                    a,
                    b - 1,
                    s[a..b]
                        .iter()
                        .map(|&c| if c == '\n' { ' ' } else { c })
                        .collect::<String>(),
                ));
            }
            seg = i + 1;
        }
    }
    let single = parts.len() == 1;
    parts
        .into_iter()
        .enumerate()
        .find_map(|(idx, (ps, pe, key))| {
            let hit = (rel >= ps && rel <= pe)
                || (single && (rel == op || rel == cl))
                || (idx == 0 && rel == op);
            (hit && is_citation_key(&key)).then(|| {
                let (a, b) = if single {
                    (ws + op, ws + cl)
                } else {
                    (ws + ps, ws + pe)
                };
                mk_ref(text, MathItemKind::BibEntry, key, a, b)
            })
        })
}
fn is_citation_key(key: &str) -> bool {
    if key.is_empty()
        || key.len() > 32
        || !key.chars().any(char::is_alphanumeric)
        || key.starts_with('§')
    {
        return false;
    }
    let first = key
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_end_matches('.');
    let loc = "p pp page pages ch chap chapter vol part see cf"
        .split(' ')
        .any(|w| first.eq_ignore_ascii_case(w))
        || specs().iter().any(|s| {
            s.full
                .split_whitespace()
                .chain(s.abbr.split_whitespace())
                .any(|w| first.eq_ignore_ascii_case(w))
        });
    !loc && key.split_whitespace().count() <= 2
        && key
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ':' | '+' | '.' | ' ' | '\''))
}
fn detect_explicit(text: &PageText, s: &[char], ws: usize, rel: usize) -> Option<DetectedRef> {
    let mut i = 0;
    while i < s.len() {
        let Some((kind, ke, nws)) = match_ref_kw(s, i) else {
            i += 1;
            continue;
        };
        let pos = s[ke..]
            .iter()
            .position(|c| !c.is_whitespace())
            .map_or(s.len(), |d| ke + d);
        if (pos > ke || nws || s.get(pos) == Some(&'('))
            && let Some((_, fe, fnum)) = parse_ref_num(s, pos)
        {
            if rel >= i && rel <= fe {
                return Some(mk_ref(text, kind, fnum, ws + i, ws + fe));
            }
            let mut cur = fe + 1;
            while let Some(np) = consume_sep(s, cur) {
                let Some((ns, ne, num)) = parse_ref_num(s, np) else {
                    break;
                };
                if rel >= ns && rel <= ne {
                    return Some(mk_ref(text, kind, num, ws + ns, ws + ne));
                }
                cur = ne + 1;
            }
            i = cur;
            continue;
        }
        i = ke;
    }
    None
}
fn match_ref_kw(s: &[char], start: usize) -> Option<(MathItemKind, usize, bool)> {
    if s[start] == '§' {
        return Some((
            MathItemKind::Section,
            start + 1 + usize::from(s.get(start + 1) == Some(&'§')),
            true,
        ));
    }
    if !s[start].is_ascii_alphabetic() || (start > 0 && s[start - 1].is_alphanumeric()) {
        return None;
    }
    let end = s[start..]
        .iter()
        .position(|c| !c.is_ascii_alphabetic())
        .map_or(s.len(), |d| start + d);
    let w = &s[start..end];
    let (kind, dot) = specs().iter().find_map(|sp| {
        if sp.full.split_whitespace().any(|x| eq_ci_chars(w, x)) {
            Some((sp.kind, false))
        } else if sp.abbr.split_whitespace().any(|x| eq_ci_chars(w, x)) {
            Some((sp.kind, true))
        } else {
            None
        }
    })?;
    let ke = end + usize::from(dot && s.get(end) == Some(&'.'));
    (ke == s.len() || !s[ke].is_alphanumeric()).then_some((kind, ke, false))
}
fn parse_ref_num(s: &[char], start: usize) -> Option<(usize, usize, String)> {
    let wrapped = *s.get(start)? == '(';
    let inner = start + usize::from(wrapped);
    let (mut buf, mut n) = ([0u8; 24], 0);
    for &c in &s[inner..s.len().min(inner + 24)] {
        if !c.is_ascii() {
            break;
        }
        (buf[n], n) = (c as u8, n + 1);
    }
    let (num, _) = parse_num(std::str::from_utf8(&buf[..n]).ok()?)?;
    let ne = inner + num.len() - 1;
    if wrapped {
        (*s.get(ne + 1)? == ')').then(|| (start, ne + 1, num.into()))
    } else {
        Some((start, ne, num.into()))
    }
}
fn consume_sep(s: &[char], orig: usize) -> Option<usize> {
    let skip = |p: usize| {
        s[p..]
            .iter()
            .position(|c| !c.is_whitespace())
            .map_or(s.len(), |d| p + d)
    };
    let mut pos = skip(orig);
    if pos >= s.len() {
        return None;
    }
    if matches!(s[pos], '–' | '—' | '-') {
        pos = skip(pos + 1);
        return (pos < s.len()).then_some(pos);
    }
    let mut sep = s[pos] == ',';
    if sep {
        pos = skip(pos + 1);
    }
    let mkw = |p: usize, kw: &str| {
        p + kw.len() <= s.len()
            && eq_ci_chars(&s[p..p + kw.len()], kw)
            && !s.get(p + kw.len()).is_some_and(|c| c.is_alphanumeric())
    };
    if s.get(pos) == Some(&'&') {
        (sep, pos) = (true, pos + 1);
    } else if (sep || pos > orig) && mkw(pos, "and") {
        (sep, pos) = (true, pos + 3);
    } else if !sep && pos > orig && mkw(pos, "to") {
        (sep, pos) = (true, pos + 2);
    }
    pos = skip(pos);
    (sep && pos < s.len()).then_some(pos)
}
fn detect_paren_eq(text: &PageText, s: &[char], ws: usize, rel: usize) -> Option<DetectedRef> {
    let (op, cl) = find_enclosing(s, rel, '(', ')', 18)?;
    let raw: String = s[op + 1..cl].iter().collect();
    let inner = raw.trim();
    if inner.is_empty() || inner.len() > 14 {
        return None;
    }
    let (parsed, rest) = parse_num(inner)?;
    let trig = !parsed.contains('.')
        && (parsed.len() > 3
            || !parsed.bytes().all(|b| b.is_ascii_digit())
            || !preceded_by_eq_trigger(s, op));
    (rest.is_empty() && !trig).then(|| {
        mk_ref(
            text,
            MathItemKind::Equation,
            parsed.into(),
            ws + op,
            ws + cl,
        )
    })
}
fn preceded_by_eq_trigger(s: &[char], mut end: usize) -> bool {
    const TR: &str = "by in from see cf. cf via of with using equation equations eq. eq eqs. eqs eqn. eqn formula formulas equality inequality identity relation relations into compare combining substitute substituting";
    let back = |mut e: usize| {
        while e > 0 && (s[e - 1].is_whitespace() || s[e - 1] == ',') {
            e -= 1;
        }
        if e == 0 || s[e - 1] != ')' {
            return None;
        }
        let mut p = e - 1;
        while p > 0 && s[p] != '(' && e - p < 16 {
            p -= 1;
        }
        (s[p] == '(').then_some(p)
    };
    loop {
        while end > 0 && s[end - 1].is_whitespace() {
            end -= 1;
        }
        if end == 0 {
            return false;
        }
        let mut st = end - usize::from(s[end - 1] == '.');
        while st > 0 && s[st - 1].is_ascii_alphabetic() {
            st -= 1;
        }
        if st < end {
            if TR.split(' ').any(|w| eq_ci_chars(&s[st..end], w)) {
                return true;
            }
            if eq_ci_chars(&s[st..end], "and")
                && let Some(p) = back(st)
            {
                end = p;
                continue;
            }
            return false;
        }
        if matches!(s[end - 1], ',' | '&')
            && let Some(p) = back(end - 1)
        {
            end = p;
            continue;
        }
        return false;
    }
}
fn heading_kind(word: &str) -> Option<MathItemKind> {
    let w = word.trim_end_matches('.');
    specs().iter().find_map(|s| {
        let hit = s
            .full
            .split_whitespace()
            .next()
            .is_some_and(|k| w.eq_ignore_ascii_case(k))
            || (s.kind == MathItemKind::Figure && w.eq_ignore_ascii_case("fig"));
        (s.flags & 2 != 0 && hit).then_some(s.kind)
    })
}
fn split_word(s: &str) -> Option<(&str, &str)> {
    let b = s.as_bytes();
    let mut i = b
        .iter()
        .position(|c| !c.is_ascii_alphabetic())
        .unwrap_or(b.len());
    if i == 0 {
        return None;
    }
    i += usize::from(b.get(i) == Some(&b'.'));
    Some((&s[..i], &s[i..]))
}
fn parse_num(s: &str) -> Option<(&str, &str)> {
    let b = s.as_bytes();
    let mut pos = if b.first()?.is_ascii_digit() {
        b.iter()
            .position(|c| !c.is_ascii_digit())
            .unwrap_or(b.len())
    } else if b[0].is_ascii_uppercase() {
        let p = b[..b.len().min(6)]
            .iter()
            .position(|c| !c.is_ascii_uppercase())
            .unwrap_or(b.len().min(6));
        let rom = p == 1 || b[..p].iter().all(|c| matches!(c, b'I' | b'V' | b'X'));
        if !(rom && b.get(p) == Some(&b'.') && b.get(p + 1).is_some_and(u8::is_ascii_digit)) {
            return None;
        }
        p
    } else {
        return None;
    };
    while b.get(pos) == Some(&b'.') && b.get(pos + 1).is_some_and(u8::is_ascii_digit) {
        pos += 1;
        pos += b[pos..]
            .iter()
            .position(|c| !c.is_ascii_digit())
            .unwrap_or(b.len() - pos);
    }
    if b.get(pos)
        .is_some_and(|c| c.is_ascii_lowercase() || *c == b'\'')
        && !b.get(pos + 1).is_some_and(u8::is_ascii_alphanumeric)
    {
        pos += 1;
    }
    (!b.get(pos).is_some_and(u8::is_ascii_alphabetic)).then_some((&s[..pos], &s[pos..]))
}
fn norm_num(s: &str) -> String {
    s.trim()
        .trim_start_matches(['(', '['])
        .trim_end_matches([')', ']', '.', ':'])
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}
fn num_suffix(norm: &str) -> Option<&str> {
    let (p, s) = norm.split_once('.')?;
    (!s.is_empty() && (p.bytes().all(|b| b.is_ascii_alphabetic()) || s.contains('.'))).then_some(s)
}
fn eq_ci_chars(c: &[char], l: &str) -> bool {
    c.len() == l.len()
        && c.iter()
            .zip(l.bytes())
            .all(|(&ch, b)| ch.is_ascii() && (ch as u8).to_ascii_lowercase() == b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::tests::layout_lines as page_lines;
    use MathItemKind as K;

    const LETTER: (f64, f64) = (612.0, 792.0);
    #[test]
    fn scans_items_suffixes_prose_and_refs() {
        let pt = page_lines(&[
            ("Theorem 8.3 (Yoneda Lemma). For any functor F,", 72., 80.),
            ("Nat(h_A, F) is naturally isomorphic to F(A).", 72., 94.),
            ("Proof. Immediate by chasing the identity.", 72., 108.),
            ("2.1.4 Definition. A sheaf is a presheaf.", 72., 140.),
            (
                "II.8.3 Proposition [Riemann-Roch]. Let X be a curve.",
                72.,
                180.,
            ),
            ("f(x) = g(x)", 200., 230.),
            ("(3.2)", 500., 230.),
            ("References", 72., 300.),
            ("[Har77] R. Hartshorne, Algebraic Geometry,", 72., 320.),
            ("Springer GTM 52, 1977.", 96., 334.),
            (
                "[12] S. Mac Lane, Categories for the Working Mathematician.",
                72.,
                354.,
            ),
        ]);
        let (items, in_bib) = scan_page_items(0, LETTER, &pt, false);
        assert!(in_bib);
        let idx = MathIndex::build(items);
        let (y, eq, har) = (
            idx.resolve(Some(K::Theorem), "8.3").unwrap(),
            idx.resolve(Some(K::Equation), "3.2").unwrap(),
            idx.resolve_bib("Har77").unwrap(),
        );
        assert!(
            y.title == "Theorem 8.3 (Yoneda Lemma)"
                && y.name.as_deref() == Some("Yoneda Lemma")
                && !y.snippet.contains("Proof")
                && y.y_end_bp < 108.0
        );
        assert!(
            eq.title == "(3.2)"
                && eq.snippet.contains("f(x)")
                && har.title == "[Har77]"
                && har.snippet.contains("Springer GTM 52")
        );
        macro_rules! eq_ { ($($a:expr => $b:expr;)*) => { $(assert_eq!($a, $b);)* }; }
        eq_! {
            idx.resolve(Some(K::Lemma), "8.3").map(|i| &i.title) => Some(&y.title); idx.resolve(Some(K::Definition), "2.1.4").unwrap().title => "Definition 2.1.4";
            idx.resolve(Some(K::Proposition), "II.8.3").unwrap().title => "Proposition II.8.3 (Riemann-Roch)";
            idx.resolve(Some(K::Proposition), "8.3").map(|i| &*i.number) => Some("8.3"); idx.resolve_bib("har77") => Some(har);
            idx.resolve_bib("12").map(|i| &*i.title) => Some("[12]"); idx.item_near(0, 88.).map(|i| &i.title) => Some(&y.title); idx.item_near(0, 500.) => None;
        }
        let spt = page_lines(&[
            ("Theorem II.4.1. Unique.", 72., 80.),
            ("Lemma I.5.2. A.", 72., 120.),
            ("Lemma II.5.2. B.", 72., 160.),
        ]);
        let suf = MathIndex::build(scan_page_items(0, LETTER, &spt, false).0);
        assert_eq!(
            (
                suf.resolve(Some(K::Theorem), "4.1").map(|i| &*i.number),
                suf.resolve(Some(K::Lemma), "5.2")
            ),
            (Some("II.4.1"), None)
        );
        let prose = page_lines(&[
            ("We now conclude directly by", 72., 80.),
            ("Theorem 8.3 that the map is bijective.", 72., 94.),
            ("In particular, see", 72., 108.),
            ("Lemma 2.1, which gives the bound.", 72., 122.),
        ]);
        assert!(scan_page_items(0, LETTER, &prose, false).0.is_empty());
        let rp = page_lines(&[
            ("By Theorems 8.3, 8.4, and 8.5 we see", 72., 80.),
            ("that Lemmas 2.1–2.3 and Eq. (3.2) hold.", 72., 94.),
            (
                "Compare also (A.1) and by (4) and (5), plus Theorem",
                72.,
                108.,
            ),
            ("9.1. See [Har77, Thm. II.8.3] and [12, 15].", 72., 122.),
            ("Finally check §4.2 and § 5.1.", 72., 136.),
        ]);
        let full: String = rp.chars.iter().collect();
        let at = |s: &str| full[..full.find(s).unwrap()].chars().count();
        macro_rules! chk { ($($n:expr, $o:expr => $k:ident $num:expr, $b:expr;)*) => {$({
            let r = find_reference_at(&rp, at($n) + $o).expect($n);
            assert_eq!((r.kind, &*r.number, r.is_bib), (Some(K::$k), $num, $b), "{}", $n);
        })*}; }
        chk! {
            "8.3", 0 => Theorem "8.3", false; "8.4", 0 => Theorem "8.4", false; "8.5", 0 => Theorem "8.5", false;
            "2.3", 0 => Lemma "2.3", false; "3.2", 0 => Equation "3.2", false; "A.1", 0 => Equation "A.1", false;
            "(4)", 1 => Equation "4", false; "(5)", 1 => Equation "5", false; "9.1", 0 => Theorem "9.1", false;
            "Har77", 0 => BibEntry "Har77", true; "15", 0 => BibEntry "15", true; "4.2", 0 => Section "4.2", false; "5.1", 0 => Section "5.1", false;
        }
    }
}
