//! Agent messages as Pango markup: pulldown-cmark -> blocks for selectable `gtk::Label`s.

use pulldown_cmark::{
    CodeBlockKind, Event as E, HeadingLevel, Options, Parser, Tag as T, TagEnd as TE,
};
use std::{borrow::Cow, fmt::Write as _, mem::take};

macro_rules! def_types { ($($it:item)*) => { $($it)* }; }
macro_rules! one_liners {
    ($($it:item)*) => { $($it)* };
}

def_types! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Block {
        Markup(String), Code { lang: Option<String>, text: String }, DisplayMath(String),
        Item { depth: u8, marker: String, markup: String }, Quote(String),
        Table { header: Vec<String>, rows: Vec<Vec<String>> }, Rule,
    }
    #[derive(Debug, Default)]
    pub struct Incremental { pieces: Vec<(String, Vec<Block>)>, open_fence: Option<(u8, usize, usize)> }
    #[derive(Debug, PartialEq, Eq)]
    pub struct Update { pub unchanged: usize, pub tail: Vec<Block> }
    struct Item { depth: u8, marker: String, markup: String, emitted: bool }
    type TableBuf = (Vec<String>, Vec<Vec<String>>, Vec<String>);
    #[derive(Default)]
    struct Renderer {
        blocks: Vec<Block>, leaf: String, lists: Vec<Option<u64>>, items: Vec<Item>,
        qdepth: usize, quote: String, qitem: bool, qprev: bool,
        raw: Option<(bool, Option<String>, String)>,
        table: Option<TableBuf>,
    }
}

const OPEN_IN: char = '\u{E000}';
const CLOSE_IN: char = '\u{E001}';
const OPEN_DISP: char = '\u{E002}';
const CLOSE_DISP: char = '\u{E003}';
const TIE: char = '\u{E004}';

one_liners! {
    pub fn render(markdown: &str) -> Vec<Block> { let src = preprocess(markdown); let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_MATH; let mut r = Renderer::default(); Parser::new_ext(&src, opts).for_each(|ev| r.event(ev)); r.finish() }
    fn block_count(ps: &[(String, Vec<Block>)]) -> usize { ps.iter().map(|(_, b)| b.len()).sum() }
    fn upd(unchanged: usize, tail: Vec<Block>) -> Update { Update { unchanged, tail } }
    fn has_ref_def(s: &str) -> bool { s.lines().any(|l| { let l = l.trim_start(); l.starts_with('[') && l.contains("]:") }) }
    fn run_len(b: &[u8], at: usize, ch: u8) -> usize { b[at..].iter().take_while(|&&x| x == ch).count() }
    fn fence_line(line: &str) -> Option<(u8, usize, &str)> { let tr = line.trim_start_matches(' '); let c = *tr.as_bytes().first()?; (line.len() - tr.len() < 4 && matches!(c, b'`' | b'~')).then(|| { let n = run_len(tr.as_bytes(), 0, c); (c, n, &tr[n..]) }) }
    fn closes_fence(line: &str, ch: u8, len: usize) -> bool { fence_line(line).is_some_and(|(c, n, r)| c == ch && n >= len && r.trim().is_empty()) }
    fn step_fence(fence: &mut Option<(u8, usize)>, line: &str) -> bool { match *fence { Some((c, n)) => { if closes_fence(line, c, n) { *fence = None; } true } None => fence_line(line).filter(|&(_, n, _)| n >= 3).is_some_and(|(c, n, _)| { *fence = Some((c, n)); true }) } }
    fn detect_open_fence(p: &str) -> Option<(u8, usize, usize)> { let nl = (!p.contains('\r')).then(|| p.find('\n'))??; let (ch, len, _) = fence_line(&p[..nl]).filter(|&(c, n, r)| !p.starts_with(' ') && n >= 3 && (c != b'`' || !r.contains('`')))?; let bs = nl + 1; (!p[bs..].split_inclusive('\n').any(|l| closes_fence(l, ch, len))).then_some((ch, len, bs)) }
    fn rep_cow<'a>(s: &'a str, from: &str, to: &str) -> Cow<'a, str> { if s.contains(from) { Cow::Owned(s.replace(from, to)) } else { Cow::Borrowed(s) } }
    pub fn without_nul(text: &str) -> Cow<'_, str> { rep_cow(text, "\0", "\u{FFFD}") }
    fn halve_bs(t: &str) -> Cow<'_, str> { rep_cow(t, "\\\\", "\\") }
    pub fn escape(text: &str) -> String { glib::markup_escape_text(&without_nul(text)).to_string() }
    pub fn plain_text(markup: &str) -> String { pango::parse_markup(&without_links(markup), '\0').map_or_else(|_| markup.to_owned(), |(_, t, _)| t.to_string()) }
    pub fn is_valid_markup(markup: &str) -> bool { pango::parse_markup(&without_links(markup), '\0').is_ok() }
    fn clean_code(t: &str) -> String { restore_math(t.strip_suffix('\n').unwrap_or(t)).into_owned() }
    fn find_run(b: &[u8], mut j: usize, ch: u8, ok: impl Fn(usize, usize) -> bool) -> Option<(usize, usize)> { while j < b.len() { if b[j] == ch { let r = run_len(b, j, ch); if ok(j, r) { return Some((j, r)); } j += r; } else { j += 1; } } None }
    fn push_xform(out: &mut String, s: &str, can_tie: bool) { let (b, mut cp) = (s.as_bytes(), 0); for (i, &c) in b.iter().enumerate() { let r = match c { 0 => Some("\u{FFFD}"), b'\\' => Some("\\\\"), b'~' if can_tie && (i == 0 || b[i - 1] != b'~') && b.get(i + 1) != Some(&b'~') => Some("\u{E004}"), _ => None }; if let Some(r) = r { out.push_str(&s[cp..i]); out.push_str(r); cp = i + 1; } } out.push_str(&s[cp..]); }
    fn without_links(markup: &str) -> Cow<'_, str> { if !markup.contains("<a") && !markup.contains("</a>") { return Cow::Borrowed(markup); } let (mut out, mut rest) = (String::with_capacity(markup.len()), markup); while let Some(at) = rest.find('<') { out.push_str(&rest[..at]); let t = &rest[at..]; let link = t.starts_with("<a ") || t.starts_with("<a>") || t.starts_with("</a>"); match (link, t.find('>')) { (true, Some(e)) => rest = &t[e + 1..], _ => { out.push('<'); rest = &t[1..]; } } } out.push_str(rest); Cow::Owned(out) }
    fn open_html_block(line: &str) -> Option<&'static str> {
        if !line.starts_with('<') { return None; }
        let lo = line.to_ascii_lowercase();
        for &(o, c) in &[("<!--", "-->"), ("<![cdata[", "]]>"), ("<?", "?>")] {
            if let Some(r) = lo.strip_prefix(o) { return (!r.contains(c)).then_some(c); }
        }
        if let Some(r) = lo.strip_prefix("<!") && r.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) { return (!r.contains('>')).then_some(">"); }
        for &(t, c) in &[("<pre", "</pre>"), ("<script", "</script>"), ("<style", "</style>"), ("<textarea", "</textarea>")] {
            if let Some(r) = lo.strip_prefix(t) && matches!(r.as_bytes().first(), None | Some(b' ' | b'\t' | b'>' | b'\n' | b'\r')) { return (!r.contains(c)).then_some(c); }
        }
        None
    }
}

impl Incremental {
    one_liners! {
        pub fn render(&mut self, text: &str) -> Vec<Block> { let Update { unchanged, tail } = self.update(text); self.pieces.iter().flat_map(|(_, b)| b).take(unchanged).cloned().chain(tail).collect() }
    }

    pub fn update(&mut self, text: &str) -> Update {
        let complete = self.pieces.len().saturating_sub(1);
        let (mut kept, mut off) = (0, 0);
        for (p, _) in &self.pieces[..complete] {
            if !text[off..].starts_with(p.as_str()) {
                break;
            }
            (off, kept) = (off + p.len(), kept + 1);
        }
        let rest = &text[off..];
        if kept == complete
            && let Some(u) = self.append_open_fence(complete, rest)
        {
            return u;
        }
        if has_ref_def(rest) || (kept == 0 && has_ref_def(text)) {
            self.pieces.clear();
            self.open_fence = None;
            return upd(0, render(text));
        }
        let pieces = split_pieces(rest);
        let same_last = kept == complete
            && self
                .pieces
                .get(complete)
                .is_some_and(|(p, _)| pieces.first() == Some(&p.as_str()));
        let extra = usize::from(same_last);
        let same = kept + extra;
        let unchanged = block_count(&self.pieces[..same]);
        self.pieces.truncate(same);
        let mut tail = Vec::new();
        for p in &pieces[extra..] {
            let blocks = render(p);
            tail.extend(blocks.iter().cloned());
            self.pieces.push(((*p).to_owned(), blocks));
        }
        self.open_fence = self.pieces.last().and_then(|(p, b)| {
            (b.len() == 1 && matches!(b[0], Block::Code { .. })).then(|| detect_open_fence(p))?
        });
        upd(unchanged, tail)
    }

    /// O(delta) fast path for appending to an unclosed top-level fenced code block.
    fn append_open_fence(&mut self, complete: usize, rest: &str) -> Option<Update> {
        let (ch, len, bs) = self.open_fence?;
        let (old, blocks) = self.pieces.get_mut(complete)?;
        let delta = (blocks.len() == 1).then(|| rest.strip_prefix(old.as_str()))??;
        if delta.is_empty() {
            return Some(upd(block_count(&self.pieces), Vec::new()));
        }
        let ls = old[bs..].rfind('\n').map_or(bs, |p| bs + p + 1);
        let bad = delta.contains(['\r', OPEN_IN, CLOSE_IN, OPEN_DISP, CLOSE_DISP, TIE])
            || rest[ls..]
                .split_inclusive('\n')
                .any(|l| closes_fence(l, ch, len));
        let Block::Code { text: code, .. } = &mut blocks[0] else {
            return None;
        };
        if bad {
            return None;
        }
        if old.len() > bs && old.ends_with('\n') {
            code.push('\n');
        }
        code.push_str(&without_nul(delta.strip_suffix('\n').unwrap_or(delta)));
        old.push_str(delta);
        let tail = vec![blocks[0].clone()];
        Some(upd(block_count(&self.pieces[..complete]), tail))
    }
}

fn split_pieces(text: &str) -> Vec<&str> {
    let (mut out, mut start, mut off) = (Vec::new(), 0, 0);
    let (mut fence, mut html, mut after_blank) = (None, None::<&'static str>, false);
    for line in text.split_inclusive('\n') {
        let blank = line.trim().is_empty();
        let d = line.bytes().take_while(u8::is_ascii_digit).count();
        let r = &line.as_bytes()[d..];
        let ord = (1..=9).contains(&d)
            && ((r.is_empty() && !line.ends_with('\n'))
                || (matches!(r.first(), Some(b'.' | b')'))
                    && matches!(r.get(1), None | Some(b' ' | b'\t' | b'\n' | b'\r'))));
        let can_split = fence.is_none() && html.is_none() && after_blank && !blank;
        if can_split && !line.starts_with([' ', '\t']) && !ord && off > start {
            out.push(&text[start..off]);
            start = off;
        }
        if let Some(cl) = html {
            if line.to_ascii_lowercase().contains(cl) {
                html = None;
            }
        } else if !step_fence(&mut fence, line) {
            let tr = line.trim_start_matches(' ');
            if line.len() - tr.len() < 4 {
                html = open_html_block(tr);
            }
        }
        after_blank = blank && fence.is_none() && html.is_none();
        off += line.len();
    }
    if start < text.len() || out.is_empty() {
        out.push(&text[start..]);
    }
    out
}

// ----- fused single-pass preprocessor (NUL + ties + \(…\)/\[…\] math + backslash doubling) -----

fn preprocess(src: &str) -> Cow<'_, str> {
    if !src
        .as_bytes()
        .iter()
        .any(|&b| matches!(b, 0 | b'~' | b'\\'))
    {
        return Cow::Borrowed(src);
    }
    let can_tie = !src.contains(TIE);
    let can_math = src.contains('\\') && !src.contains([OPEN_IN, CLOSE_IN, OPEN_DISP, CLOSE_DISP]);
    let mut out = String::with_capacity(src.len() + 16);
    if !can_math {
        push_xform(&mut out, src, can_tie);
        return Cow::Owned(out);
    }
    let (mut fence, mut ps, mut off) = (None, 0, 0);
    for line in src.split_inclusive('\n') {
        let was_fenced = fence.is_some();
        if step_fence(&mut fence, line) || line.trim().is_empty() {
            if !was_fenced && off > ps {
                preprocess_para(&mut out, &src[ps..off], can_tie);
            }
            push_xform(&mut out, line, can_tie);
            (off, ps) = (off + line.len(), off + line.len());
        } else {
            off += line.len();
        }
    }
    if off > ps {
        preprocess_para(&mut out, &src[ps..off], can_tie);
    }
    Cow::Owned(out)
}

fn preprocess_para(out: &mut String, text: &str, can_tie: bool) {
    let (b, mut i, mut cp) = (text.as_bytes(), 0, 0);
    while i < b.len() {
        match b[i] {
            b'`' => {
                let n = run_len(b, i, b'`');
                i = find_run(b, i + n, b'`', |_, r| r == n).map_or(i + n, |(j, _)| j + n);
            }
            b'\\' => {
                let run = run_len(b, i, b'\\');
                let at = i + run - 1;
                let next = b.get(at + 1).copied();
                if run % 2 == 1 && matches!(next, Some(b'(' | b'[')) {
                    let disp = next == Some(b'[');
                    let cl_b = if disp { b']' } else { b')' };
                    let hit = find_run(b, at + 2, b'\\', |j, r| {
                        r % 2 == 1 && b.get(j + r) == Some(&cl_b)
                    });
                    if let Some((j, r)) = hit {
                        let end = j + r - 1;
                        push_xform(out, &text[cp..at], can_tie);
                        let (op, cl) = if disp {
                            ("$$\u{E002}", "\u{E003}$$")
                        } else {
                            ("$\u{E000}", "\u{E001}$")
                        };
                        out.push_str(op);
                        push_xform(out, &text[at + 2..end], can_tie);
                        out.push_str(cl);
                        (i, cp) = (end + 2, end + 2);
                        continue;
                    }
                }
                i += run;
            }
            _ => i += 1,
        }
    }
    push_xform(out, &text[cp..], can_tie);
}

fn restore_math(text: &str) -> Cow<'_, str> {
    let b = text.as_bytes();
    if !b.contains(&0xEE) {
        return Cow::Borrowed(text);
    }
    let (mut out, mut cp, mut i) = (String::new(), 0, 0);
    while i + 2 < b.len() {
        if b[i] == 0xEE && b[i + 1] == 0x80 && (0x80..=0x84).contains(&b[i + 2]) {
            let (n3, t) = (i + 3, &text[i + 3..]);
            let e1 = b.get(n3) == Some(&b'$')
                && !t.starts_with("$$\u{E002}")
                && !t.starts_with("$\u{E000}");
            let e2 = t.starts_with("$$")
                && !t.starts_with("$$\u{E002}")
                && !t.starts_with("$$$\u{E002}");
            let (s, rep, n) = match b[i + 2] {
                0x80 => (i - usize::from(i > cp && b[i - 1] == b'$'), "\\(", n3),
                0x81 => (i, "\\)", n3 + usize::from(e1)),
                0x82 => (
                    i - 2 * usize::from(i >= cp + 2 && &b[i - 2..i] == b"$$"),
                    "\\[",
                    n3,
                ),
                0x83 => (i, "\\]", n3 + 2 * usize::from(e2)),
                _ => (i, "~", n3),
            };
            if out.is_empty() {
                out.reserve(text.len());
            }
            out.push_str(&text[cp..s]);
            out.push_str(rep);
            (i, cp) = (n, n);
            continue;
        }
        i += 1;
    }
    if cp == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[cp..]);
    Cow::Owned(out)
}

impl Renderer {
    one_liners! {
        fn mono(&mut self, alpha: u8, d: &str, t: &str) { let _ = write!(self.leaf, "<span font_family=\"monospace\" background=\"#888888\" bgalpha=\"{alpha}%\">{d}{}{d}</span>", escape(&halve_bs(t))); }
        fn push_quote(&mut self, m: &str, sep: &str) { if !self.quote.is_empty() { self.quote.push_str(sep); } self.quote.push_str(m); }
        fn end_code(&mut self) { let Some((true, lang, text)) = self.raw.take() else { return }; let text = clean_code(&text); if self.qdepth > 0 { self.push_quote(&format!("<tt>{}</tt>", escape(&text)), "\n\n"); } else { self.emit_open_item(); self.blocks.push(Block::Code { lang, text }); } }
        fn push_item(&mut self, it: &mut Item) { if !it.emitted || !it.markup.is_empty() { let marker = if it.emitted { String::new() } else { it.marker.clone() }; self.blocks.push(Block::Item { depth: it.depth, marker, markup: restore_math(&take(&mut it.markup)).into_owned() }); it.emitted = true; } }
        fn emit_open_item(&mut self) { if self.qdepth == 0 && let Some(mut it) = self.items.pop() { self.push_item(&mut it); self.items.push(it); } }
        fn flush_leaf(&mut self) {
            if self.table.is_some() { return; }
            let leaf = take(&mut self.leaf);
            let tr = leaf.trim_end_matches('\n');
            if tr.is_empty() { return; }
            if self.qdepth > 0 { let sep = if self.qitem && self.qprev { "\n" } else { "\n\n" }; self.qprev = self.qitem; self.push_quote(tr, sep); }
            else if let Some(it) = self.items.last_mut() { if !it.markup.is_empty() { it.markup.push_str("\n\n"); } it.markup.push_str(tr); }
            else { self.blocks.push(Block::Markup(restore_math(tr).into_owned())); }
        }
        fn finish(mut self) -> Vec<Block> { if let Some((true, lang, text)) = self.raw.take() { self.blocks.push(Block::Code { lang, text: clean_code(&text) }); } self.flush_leaf(); while self.qdepth > 0 { self.end(TE::BlockQuote(None)); } self.blocks }
        fn start_item(&mut self) { self.flush_leaf(); let d = self.lists.len().saturating_sub(1); let marker = match self.lists.last_mut().and_then(Option::as_mut) { Some(n) => { let m = format!("{n}."); *n += 1; m } None => ["•", "◦", "▪"][d.min(2)].to_owned() }; if self.qdepth > 0 { let _ = write!(self.leaf, "{}{marker} ", "  ".repeat(d)); self.qitem = true; } else { self.items.push(Item { depth: u8::try_from(d).unwrap_or(u8::MAX), marker, markup: String::new(), emitted: false }); } }
        fn end_table(&mut self) { let Some((header, rows, _)) = self.table.take() else { return }; if self.qdepth > 0 { let mut ls = Vec::with_capacity(rows.len() + 1); if !header.is_empty() { ls.push(header.iter().map(|h| format!("<b>{h}</b>")).collect::<Vec<_>>().join(" │ ")); } ls.extend(rows.iter().map(|r| r.join(" │ "))); self.qprev = false; self.push_quote(&ls.join("\n"), "\n\n"); } else { self.blocks.push(Block::Table { header, rows }); } }
        fn end_quote(&mut self) { self.flush_leaf(); self.qdepth = self.qdepth.saturating_sub(1); if self.qdepth == 0 { self.qprev = false; let q = take(&mut self.quote); if !q.is_empty() { self.blocks.push(Block::Quote(restore_math(&q).into_owned())); } } }
        fn start_code(&mut self, k: CodeBlockKind<'_>) { self.flush_leaf(); let lang = match k { CodeBlockKind::Fenced(i) => i.split_whitespace().next().filter(|l| !l.is_empty()).map(|l| restore_math(&halve_bs(l)).into_owned()), CodeBlockKind::Indented => None }; self.raw = Some((true, lang, String::new())); }
        fn start_heading(&mut self, level: HeadingLevel) { self.flush_leaf(); let sz = match level { HeadingLevel::H1 => " size=\"x-large\"", HeadingLevel::H2 => " size=\"large\"", _ => "" }; let _ = write!(self.leaf, "<span weight=\"bold\"{sz}>"); }
    }

    fn event(&mut self, ev: E<'_>) {
        if let Some((is_code, _, buf)) = &mut self.raw {
            match (*is_code, ev) {
                (true, E::Text(t)) | (false, E::Html(t) | E::Text(t)) => {
                    buf.push_str(&halve_bs(&t))
                }
                (true, E::End(TE::CodeBlock)) => self.end_code(),
                (false, E::End(TE::HtmlBlock)) => {
                    let (_, _, t) = self.raw.take().unwrap_or_default();
                    self.leaf.push_str(&escape(t.trim_end_matches('\n')));
                    self.flush_leaf();
                }
                _ => {}
            }
            return;
        }
        match ev {
            E::Start(t) => self.start(t),
            E::End(t) => self.end(t),
            E::Text(t) => self.leaf.push_str(&escape(&t)),
            E::Code(t) => self.mono(22, "", &t),
            E::InlineMath(t) => self.mono(12, "$", &t),
            E::DisplayMath(t) if self.table.is_some() || self.qdepth > 0 => self.mono(12, "$$", &t),
            E::DisplayMath(t) => {
                self.flush_leaf();
                self.emit_open_item();
                let raw = format!("$${}$$", halve_bs(&t));
                self.blocks
                    .push(Block::DisplayMath(restore_math(&raw).into_owned()));
            }
            E::Html(t) | E::InlineHtml(t) => self.leaf.push_str(&escape(&halve_bs(&t))),
            E::FootnoteReference(t) => _ = write!(self.leaf, "[^{}]", escape(&t)),
            E::SoftBreak if !self.leaf.is_empty() => self.leaf.push('\n'),
            E::SoftBreak => {}
            E::HardBreak => self.leaf.push('\n'),
            E::Rule => {
                self.flush_leaf();
                if self.qdepth > 0 {
                    self.push_quote("―――", "\n\n");
                } else {
                    self.emit_open_item();
                    self.blocks.push(Block::Rule);
                }
            }
            E::TaskListMarker(done) => self.leaf.push_str(if done { "☑ " } else { "☐ " }),
        }
    }

    fn start(&mut self, tag: T<'_>) {
        match tag {
            T::Paragraph | T::TableHead | T::TableRow | T::TableCell => {}
            T::Heading { level, .. } => self.start_heading(level),
            T::BlockQuote(_) => {
                self.flush_leaf();
                if self.qdepth == 0 {
                    self.emit_open_item();
                }
                self.qdepth += 1;
            }
            T::CodeBlock(k) => self.start_code(k),
            T::HtmlBlock => {
                self.flush_leaf();
                self.raw = Some((false, None, String::new()));
            }
            T::List(s) => {
                self.flush_leaf();
                self.emit_open_item();
                self.lists.push(s);
            }
            T::Item => self.start_item(),
            T::Table(_) => {
                self.flush_leaf();
                self.emit_open_item();
                self.table = Some(Default::default());
            }
            T::Link { dest_url, .. } => {
                _ = write!(
                    self.leaf,
                    "<a href=\"{}\">",
                    escape(&restore_math(&dest_url))
                )
            }
            T::Emphasis | T::Image { .. } => self.leaf.push_str("<i>"),
            T::Strong => self.leaf.push_str("<b>"),
            T::Strikethrough => self.leaf.push_str("<s>"),
            T::Superscript => self.leaf.push_str("<sup>"),
            T::Subscript => self.leaf.push_str("<sub>"),
            _ => self.flush_leaf(),
        }
    }

    fn end(&mut self, tag: TE) {
        match tag {
            TE::Heading(_) => {
                self.leaf.push_str("</span>");
                self.flush_leaf();
            }
            TE::BlockQuote(_) => self.end_quote(),
            TE::CodeBlock => self.end_code(),
            TE::HtmlBlock => {}
            TE::List(_) => {
                self.flush_leaf();
                self.lists.pop();
            }
            TE::Item => {
                self.flush_leaf();
                self.qitem = false;
                if self.qdepth == 0
                    && let Some(mut it) = self.items.pop()
                {
                    self.push_item(&mut it);
                }
            }
            TE::Table => self.end_table(),
            TE::TableHead => {
                if let Some((h, _, r)) = &mut self.table {
                    *h = take(r);
                }
            }
            TE::TableRow => {
                if let Some((_, rs, r)) = &mut self.table {
                    rs.push(take(r));
                }
            }
            TE::TableCell => {
                let c = restore_math(&take(&mut self.leaf)).into_owned();
                if let Some((_, _, r)) = &mut self.table {
                    r.push(c);
                }
            }
            TE::Emphasis | TE::Image => self.leaf.push_str("</i>"),
            TE::Strong => self.leaf.push_str("</b>"),
            TE::Strikethrough => self.leaf.push_str("</s>"),
            TE::Superscript => self.leaf.push_str("</sup>"),
            TE::Subscript => self.leaf.push_str("</sub>"),
            TE::Link => self.leaf.push_str("</a>"),
            _ => self.flush_leaf(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rustfmt::skip]
    fn md(text: &str) -> Vec<Block> {
        let bs = render(text);
        for b in &bs {
            let ms: Vec<&String> = match b {
                Block::Markup(m) | Block::Quote(m) | Block::Item { markup: m, .. } => vec![m],
                Block::Table { header, rows } => header.iter().chain(rows.iter().flatten()).collect(),
                _ => vec![],
            };
            for m in ms { assert!(is_valid_markup(m), "invalid markup {m:?} from {text:?}"); }
        }
        bs
    }
    fn m(s: &str) -> Block {
        Block::Markup(s.into())
    }
    fn first(s: &str) -> String {
        let Block::Markup(x) = &md(s)[0] else {
            panic!()
        };
        x.clone()
    }

    #[test]
    #[rustfmt::skip]
    fn rendering_and_latex() {
        assert_eq!(md("# Title\n\nSome *emphasis*, **strong**, ~~gone~~ and `code`.\n\n### Small"), [
            m("<span weight=\"bold\" size=\"x-large\">Title</span>"),
            m("Some <i>emphasis</i>, <b>strong</b>, <s>gone</s> and <span font_family=\"monospace\" background=\"#888888\" bgalpha=\"22%\">code</span>."),
            m("<span weight=\"bold\">Small</span>"),
        ]);
        for (src, exp) in [
            ("## Two", vec![m("<span weight=\"bold\" size=\"large\">Two</span>")]),
            ("a < b & c > d", vec![m("a &lt; b &amp; c &gt; d")]), ("It costs $5 & more", vec![m("It costs $5 &amp; more")]),
            ("x <b>bold</b> y", vec![m("x &lt;b&gt;bold&lt;/b&gt; y")]), ("<div>\nhi\n</div>", vec![m("&lt;div&gt;\nhi\n&lt;/div&gt;")]),
            ("line one\nline two", vec![m("line one\nline two")]), ("hard  \nbreak", vec![m("hard\nbreak")]),
            ("a\0b", vec![m("a\u{FFFD}b")]), ("![alt text](x.png)", vec![m("<i>alt text</i>")]),
            ("<https://x.org>", vec![m("<a href=\"https://x.org\">https://x.org</a>")]),
            ("See [the docs](https://example.org/a?b=1&c=\"2\") now.", vec![m("See <a href=\"https://example.org/a?b=1&amp;c=&quot;2&quot;\">the docs</a> now.")]),
            ("above\n\n---\n\nbelow", vec![m("above"), Block::Rule, m("below")]), ("", vec![]), ("\n\n", vec![]),
        ] { assert_eq!(md(src), exp, "{src:?}"); }
        assert_eq!(md("$a<b$ and $$x & y$$"), [m("<span font_family=\"monospace\" background=\"#888888\" bgalpha=\"12%\">$a&lt;b$</span> and "), Block::DisplayMath("$$x & y$$".into())]);
        assert_eq!((plain_text(&first("`<tt> & $x$`")), escape("x\0<")), ("<tt> & $x$".into(), "x\u{FFFD}&lt;".into()));
        for c in [r"Use \{ and \} for braces, \\ for a line break and \_ for an underscore.", r"Inline $x^*$ and $y^*$, also \(a*b*c\) and \(\alpha_1, \beta_2\).", r"The sum $\sum_{i=1}^n a_i$ is \emph{finite}.", r"An escaped \$ stays, as does \% and \#.", r"So $f$~and~$g$, by Lemmas~\ref{a}~and~\ref{b}."] {
            assert_eq!(plain_text(&first(c)), c);
        }
        assert_eq!(md(r"Write \textbf{bold} or \[ x * y * z \] inline."), [m(r"Write \textbf{bold} or "), Block::DisplayMath(r"\[ x * y * z \]".into()), m(" inline.")]);
        assert_eq!(md("Consider\n\\[\n  \\int_0^1 f(x)\\,dx = 1 * 2 * 3\n\\]\nwhich holds."), [m("Consider"), Block::DisplayMath("\\[\n  \\int_0^1 f(x)\\,dx = 1 * 2 * 3\n\\]".into()), m("which holds.")]);
        assert_eq!((plain_text(&first(r"a \\(b*c*) d")), plain_text(&first(r"see `\(x\)` here"))), (r"a \\(bc) d".into(), r"see \(x\) here".into()));
        let tm = first("`a~b` and )~or~( and ~~gone~~");
        assert!(tm.contains("<s>gone</s>") && plain_text(&tm) == "a~b and )~or~( and gone");
        assert!(plain_text(&first("odd \u{E000} char and \\(x\\)")).contains("\\(x\\)"));
        assert_eq!(md("Here:\n\n```latex\n\\begin{align}\n  a &= b \\\\\n  \\(c\\) & < d\n\\end{align}\n```\n\nDone."), [m("Here:"), Block::Code { lang: Some("latex".into()), text: "\\begin{align}\n  a &= b \\\\\n  \\(c\\) & < d\n\\end{align}".into() }, m("Done.")]);
        assert_eq!(md("    indented \\code\n"), [Block::Code { lang: None, text: "indented \\code".into() }]);
        assert_eq!(md("```\npartial \\x"), [Block::Code { lang: None, text: "partial \\x".into() }]);
        assert_eq!(md("~~~\na ~ b\n~~~"), [Block::Code { lang: None, text: "a ~ b".into() }]);
        let it = |d: u8, mk: &str, s: &str| Block::Item { depth: d, marker: mk.into(), markup: s.into() };
        assert_eq!(md("- one\n- two\n  - inner *a*\n  - inner b\n- three\n\n3. third\n4. fourth\n\n- [ ] todo\n- [x] done"), [it(0,"•","one"), it(0,"•","two"), it(1,"◦","inner <i>a</i>"), it(1,"◦","inner b"), it(0,"•","three"), it(0,"3.","third"), it(0,"4.","fourth"), it(0,"•","☐ todo"), it(0,"•","☑ done")]);
        assert_eq!(md("1. first para\n\n   second para\n\n   ```\n   code\n   ```\n\n   after\n2. next"), [it(0,"1.","first para\n\nsecond para"), Block::Code { lang: None, text: "code".into() }, it(0,"","after"), it(0,"2.","next")]);
        assert_eq!(md("> quoted *text*\n>\n> - a\n> - b"), [Block::Quote("quoted <i>text</i>\n\n• a\n• b".into())]);
        assert_eq!(md("> intro\n>\n> | a | b |\n> |---|---|\n> | 1 | 2 |\n>\n> outro"), [Block::Quote("intro\n\n<b>a</b> │ <b>b</b>\n1 │ 2\n\noutro".into())]);
        assert_eq!(md("| a | b |\n|---|---|\n| 1 | $x<y$ |\n| 2 | **3** |"), [Block::Table { header: vec!["a".into(), "b".into()], rows: vec![vec!["1".into(), "<span font_family=\"monospace\" background=\"#888888\" bgalpha=\"12%\">$x&lt;y$</span>".into()], vec!["2".into(), "<b>3</b>".into()]] }]);
    }

    #[test]
    #[rustfmt::skip]
    fn incremental_and_streaming() {
        let sample = "# Plan\n\nI will **fix** the `\\frac` in $\\alpha_1 < \\beta$:\n\n1. edit [main.tex](main.tex)\n2. compile\n\n```latex\n\\begin{equation}\nx & y\n\\end{equation}\n```\n> note\n\n| a | b |\n|--|--|\n| c | d |\n";
        for e in (0..=sample.len()).filter(|&e| sample.is_char_boundary(e)) { md(&sample[..e]); }
        let texts = [
            "# Plan\n\nFirst *para*.\n\nSecond with $x$.\n", "1. one\n\n2. two\n\n   indented continuation\n\n3. three\n",
            "- a\n- b\n\n- c\n\n  - nested\n\nafter\n", "Text\n\n```latex\n\\begin{align}\n\na &= b\n\n\\end{align}\n```\n\nDone.\n",
            "> q1\n\n> q2\n>\n> q3\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n---\n\nend", "    code\n\n    more\n\nplain\n\n~~~\nfenced\n\n~~~\n",
            "See [x][r].\n\n[r]: https://example.org\n", "Display\n\\[\n a\n\\]\n\nand \\(b\\) and $$c$$.\n\n<div>\n\nhtml\n\n</div>\n",
            "1. one\n\n1. two\n\n1. three\n\nafter\n\n7) x\n\n7) y\n", "<pre>\nx\n\ny\n</pre>\n\nnext\n\n<!-- a comment\n\nspanning -->\n\nend <?x\n\n?>\n",
            "<script type=\"x\">\na\n\nb\n</script>\n\n<!DOCTYPE\n\nhtml>\n\nlast\n",
        ];
        for text in texts {
            let (mut inc, mut prev) = (Incremental::default(), Vec::new());
            for e in (0..=text.len()).filter(|&e| text.is_char_boundary(e)) {
                let p = &text[..e];
                let Update { unchanged, tail } = inc.update(p);
                let mut rebuilt = prev[..unchanged].to_vec(); rebuilt.extend(tail);
                prev = render(p);
                assert_eq!(rebuilt, prev, "{p:?}");
            }
        }
        let (mut inc, mut prev) = (Incremental::default(), Vec::new());
        for t in [texts[0], texts[1], &texts[1][..10], "# Plan\n\nFirst *para*.\n\nChanged middle.\n\nThird.\n", texts[0], "", texts[6], texts[3]] {
            let Update { unchanged, tail } = inc.update(t);
            let mut rebuilt = prev[..unchanged].to_vec(); rebuilt.extend(tail);
            prev = render(t);
            assert_eq!((&rebuilt, &inc.render(t)), (&prev, &prev));
        }
        assert_eq!((split_pieces("a\n\nb\n\n c\n\nd"), split_pieces("")), (vec!["a\n\n", "b\n\n c\n\n", "d"], vec![""]));
    }

    #[test]
    #[ignore]
    #[rustfmt::skip]
    fn perf_render_long_message() {
        let p = "Let $f\\colon X \\to Y$ be **proper** and `\\pi_*` exact; then \\(R^i f_* F = 0\\) for $i > 0$ by [the lemma](main.tex:12).\n\n- one\n- two\n\n```latex\n\\begin{align}\n a &= b\n\\end{align}\n```\n\n";
        let (mut text, mut inc, mut frames) = (p.repeat(100_000 / p.len() + 1), Incremental::default(), Vec::new());
        let whole = render(&text);
        inc.render(&text);
        for i in 0..200 {
            text.push_str(if i % 20 == 19 { "\n\n" } else { "more words, $x_i$ and `y`. " });
            let t = std::time::Instant::now();
            let u = inc.update(&text);
            frames.push(t.elapsed());
            assert!(u.unchanged + u.tail.len() >= whole.len() && u.tail.len() <= 2);
        }
        frames.sort();
        assert!(frames[frames.len() * 99 / 100] < std::time::Duration::from_millis(2));
    }
}
