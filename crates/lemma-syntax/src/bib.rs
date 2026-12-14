//! Tolerant `.bib` scanner for completion and hover.
use crate::lex::FxBuild;
use crate::structure::args::{LineCounter, at, skip_blanks, strip_outer_braces};
use memchr::{memchr, memchr_iter, memchr3, memrchr};
use std::{borrow::Cow, collections::HashMap, path::Path};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BibEntry {
    pub key: String,
    pub kind: String,
    pub author: Option<String>,
    pub year: Option<String>,
    pub title: Option<String>,
    pub venue: Option<String>,
    pub volume: Option<String>,
    pub pages: Option<String>,
    pub eprint: Option<String>,
    pub archive_prefix: Option<String>,
    pub primary_class: Option<String>,
    pub doi: Option<String>,
    pub file: Option<String>,
    pub url: Option<String>,
    pub keywords: Option<String>,
    pub line: u32,
}

pub fn scan_bib(s: &str) -> Vec<BibEntry> {
    let b = s.as_bytes();
    let (mut p, mut lines, mut out, mut i) = (
        Parser(s, b, HashMap::default()),
        LineCounter::new(b),
        Vec::new(),
        0,
    );
    while let Some(off) = memchr(b'@', &b[i..]) {
        let at_p = i + off;
        let ls = memrchr(b'\n', &b[i..at_p]).map_or(i, |o| i + o + 1);
        if memchr(b'%', &b[ls..at_p]).is_some() {
            i = memchr(b'\n', &b[at_p..]).map_or(b.len(), |o| at_p + o + 1);
            continue;
        }
        match p.item(at_p, &mut lines) {
            Ok((e, end)) => {
                out.extend(e);
                i = end;
            }
            Err(failed) => i = failed.max(at_p + 1),
        }
    }
    out
}

fn lc_stack<'a>(s: &[u8], buf: &'a mut [u8; 16]) -> Option<&'a [u8]> {
    (s.len() <= 16).then(|| {
        for (d, &c) in buf.iter_mut().zip(s) {
            *d = c.to_ascii_lowercase();
        }
        &buf[..s.len()]
    })
}

struct Parser<'a>(&'a str, &'a [u8], HashMap<String, String, FxBuild>);
impl Parser<'_> {
    fn expect(&self, i: usize, ch: u8) -> Result<usize, usize> {
        (at(self.1, i) == ch).then_some(i + 1).ok_or(i)
    }
    fn skip_ws(&self, mut i: usize) -> usize {
        loop {
            match at(self.1, i) {
                c if c.is_ascii_whitespace() => i += 1,
                b'%' => i = memchr(b'\n', &self.1[i..]).map_or(self.1.len(), |o| i + o),
                _ => return i,
            }
        }
    }
    fn ident(&self, mut j: usize) -> usize {
        while let Some(&c) = self.1.get(j)
            && !c.is_ascii_whitespace()
            && !b"=,#{}()\"%@".contains(&c)
        {
            j += 1;
        }
        j
    }
    fn key_eq(&self, i: usize) -> Result<(&[u8], usize), usize> {
        let ne = self.ident(i);
        (ne > i)
            .then(|| {
                self.expect(self.skip_ws(ne), b'=')
                    .map(|eq| (&self.1[i..ne], eq))
            })
            .ok_or(i)?
    }
    fn item(
        &mut self,
        pos: usize,
        ln: &mut LineCounter<'_>,
    ) -> Result<(Option<BibEntry>, usize), usize> {
        let i = self.skip_ws(pos + 1);
        let te = self.ident(i);
        let (kind, open) = (
            (te > i).then(|| &self.0[i..te]).ok_or(pos + 1)?,
            self.skip_ws(te),
        );
        let close = match at(self.1, open) {
            b'{' => b'}',
            b'(' => b')',
            _ => return Err(open),
        };
        let (i, mut kb) = (open + 1, [0u8; 16]);
        match lc_stack(kind.as_bytes(), &mut kb) {
            Some(b"comment") => {
                let end = if close == b'}' {
                    self.balanced(open, false).ok()
                } else {
                    memchr(b')', &self.1[i..]).map(|o| i + o + 1)
                };
                Ok((None, end.unwrap_or(i)))
            }
            Some(b"preamble") => Ok((
                None,
                self.expect(self.skip_ws(self.read_val(i, None)?.1), close)?,
            )),
            Some(b"string") => {
                let (name, eq) = self.key_eq(self.skip_ws(i))?;
                let (val, k) = self.read_val(eq, Some(false))?;
                let end = self.expect(self.skip_ws(k), close)?;
                self.2
                    .insert(String::from_utf8_lossy(name).to_ascii_lowercase(), val);
                Ok((None, end))
            }
            _ => {
                let mut e = BibEntry::default();
                (e.kind, e.line) = (kind.to_ascii_lowercase(), ln.line_at(pos));
                self.entry(i, close, &mut e).map(|end| (Some(e), end))
            }
        }
    }
    fn entry(&self, i: usize, close: u8, e: &mut BibEntry) -> Result<usize, usize> {
        let (ks, mut j) = (self.skip_ws(i), self.skip_ws(i));
        while j < self.1.len() && !b",}){\"@=\n".contains(&self.1[j]) {
            j += 1;
        }
        e.key = self.0[ks..j].trim().to_owned();
        if e.key.is_empty() || e.key.contains(char::is_whitespace) {
            return Err(j);
        }
        let mut prio = [u8::MAX; 13];
        j = self.skip_ws(j);
        loop {
            while at(self.1, j) == b',' {
                j = self.skip_ws(j + 1);
            }
            if at(self.1, j) == close {
                return Ok(j + 1);
            }
            let (name, eq) = self.key_eq(j)?;
            let mut buf = [0u8; 16];
            let lc = lc_stack(name, &mut buf).unwrap_or(&[]);
            let (b0, u) = (at(lc, 0), u8::from);
            let f = match lc {
                b"author" | b"editor" => Some((&mut e.author, 0, u(b0 == b'e'))),
                b"year" | b"date" => Some((&mut e.year, 1, u(b0 == b'd'))),
                b"journal" | b"journaltitle" => Some((&mut e.venue, 2, u(lc.len() > 7))),
                b"booktitle" | b"publisher" => Some((&mut e.venue, 2, 2 + u(b0 == b'p'))),
                b"archiveprefix" | b"eprinttype" => Some((&mut e.archive_prefix, 3, u(b0 == b'e'))),
                b"primaryclass" | b"eprintclass" => Some((&mut e.primary_class, 4, u(b0 == b'e'))),
                b"file" | b"local-url" | b"pdf" => {
                    Some((&mut e.file, 5, u(b0 == b'l') + 2 * u(b0 == b'p')))
                }
                b"keywords" | b"tags" => Some((&mut e.keywords, 6, u(b0 == b't'))),
                b"title" => Some((&mut e.title, 7, 0)),
                b"volume" => Some((&mut e.volume, 8, 0)),
                b"pages" => Some((&mut e.pages, 9, 0)),
                b"eprint" => Some((&mut e.eprint, 10, 0)),
                b"doi" => Some((&mut e.doi, 11, 0)),
                b"url" => Some((&mut e.url, 12, 0)),
                _ => None,
            };
            let keep = f
                .as_ref()
                .and_then(|(_, g, p)| (*p < prio[*g]).then_some(*g == 0));
            let (val, k) = self.read_val(eq, keep)?;
            if let Some((slot, g, p)) = f
                && keep.is_some()
                && !val.is_empty()
            {
                prio[g] = p;
                let yr = |y: &&str| y.bytes().all(|c| c.is_ascii_digit());
                *slot = if (g, p) == (1, 1) {
                    val.get(..4).filter(yr).map(str::to_owned)
                } else {
                    Some(val)
                };
            }
            j = self.skip_ws(k);
            if at(self.1, j) != b',' && at(self.1, j) != close {
                return Err(j);
            }
        }
    }
    fn atom(&self, i: usize, expand: bool) -> Result<(&str, usize), usize> {
        let j = self.skip_ws(i);
        match at(self.1, j) {
            b'{' => self.balanced(j, true).map(|e| (&self.0[j + 1..e - 1], e)),
            b'"' => self.quoted(j).map(|e| (&self.0[j + 1..e - 1], e)),
            _ => {
                let end = self.ident(j);
                let w = (end > j).then(|| &self.0[j..end]).ok_or(j)?;
                if !expand || w.bytes().all(|c| c.is_ascii_digit()) {
                    return Ok((w, end));
                }
                let mut buf = [0u8; 16];
                let exp = match lc_stack(w.as_bytes(), &mut buf) {
                    Some(lc) => self.2.get(std::str::from_utf8(lc).unwrap()),
                    None => self.2.get(&w.to_ascii_lowercase()),
                };
                Ok((exp.map_or(w, String::as_str), end))
            }
        }
    }
    fn read_val(&self, i: usize, keep: Option<bool>) -> Result<(String, usize), usize> {
        let (first, mut j) = self.atom(i, keep.is_some())?;
        let mut raw = Cow::Borrowed(first);
        while at(self.1, self.skip_ws(j)) == b'#' {
            let (part, end) = self.atom(self.skip_ws(j) + 1, keep.is_some())?;
            if keep.is_some() {
                raw.to_mut().push_str(part);
            }
            j = end;
        }
        let v = keep.map_or_else(String::new, |kn| clean_bib_value(&raw, kn));
        Ok((v, j))
    }
    fn balanced(&self, i: usize, guard: bool) -> Result<usize, usize> {
        let (mut depth, mut j, nl) = (1u32, i + 1, b"{\n"[usize::from(guard)]);
        loop {
            let p = j + memchr3(b'{', b'}', nl, &self.1[j..]).ok_or(self.1.len())?;
            match self.1[p] {
                b'{' => depth += 1,
                b'}' if depth == 1 => return Ok(p + 1),
                b'}' => depth -= 1,
                b'\n' if at(self.1, skip_blanks(self.1, p + 1)) == b'@' => return Err(p + 1),
                _ => {}
            }
            j = p + 1;
        }
    }
    fn quoted(&self, i: usize) -> Result<usize, usize> {
        let mut j = i + 1;
        loop {
            let next = memchr3(b'{', b'}', b'"', &self.1[j..]);
            let stop = next.map_or(self.1.len(), |o| j + o);
            let mut nls = memchr_iter(b'\n', &self.1[j..stop]);
            if let Some(o) = nls.find(|&o| at(self.1, skip_blanks(self.1, j + o + 1)) == b'@') {
                return Err(j + o + 1);
            }
            next.ok_or(self.1.len())?;
            match self.1[stop] {
                b'{' => j = self.balanced(stop, true)?,
                b'}' => return Err(stop),
                _ => return Ok(stop + 1),
            }
        }
    }
}

fn clean_bib_value(raw: &str, keep_name_braces: bool) -> String {
    let ok = !raw.starts_with(' ') && !raw.ends_with(' ') && !raw.contains("  ");
    let col: Cow<'_, str> = if ok && raw.bytes().all(|c| (b' '..0x80).contains(&c)) {
        Cow::Borrowed(raw)
    } else {
        raw.split_whitespace().collect::<Vec<_>>().join(" ").into()
    };
    let mut s = strip_outer_braces(&col);
    if s.len() == col.len() {
        return col.into_owned();
    }
    if !keep_name_braces {
        return s.to_owned();
    }
    while let n = strip_outer_braces(s)
        && n.len() < s.len()
    {
        s = n;
    }
    let kw = |w: &str| w.eq_ignore_ascii_case("and") || w.eq_ignore_ascii_case("others");
    let keep = !s.is_empty() && (s.contains(',') || s.split_whitespace().any(kw));
    if keep { format!("{{{s}}}") } else { s.into() }
}

pub fn parse_bib_file_field(raw: &str) -> Vec<String> {
    let it = split_esc(raw, b';', |_, _| true).into_iter();
    it.filter_map(|r| extract_path(r.trim())).collect()
}
pub fn pdf_paths_from_file_field(raw: &str) -> Vec<String> {
    let mut v = parse_bib_file_field(raw);
    v.retain(|p| {
        Path::new(p)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
    });
    v
}
fn split_esc(s: &str, sep: u8, mut allow: impl FnMut(&str, &str) -> bool) -> Vec<&str> {
    let (b, mut out, mut st, mut i) = (s.as_bytes(), Vec::new(), 0, 0);
    while i < b.len() {
        if b[i] == b'\\' && b"\\:;".contains(&at(b, i + 1)) {
            i += 2;
        } else if b[i] == sep && allow(s[st..i].trim_start(), &s[i + 1..]) {
            out.push(&s[st..i]);
            (i, st) = (i + 1, i + 1);
        } else {
            i += 1;
        }
    }
    out.push(&s[st..]);
    out
}
fn unescape(s: &str) -> String {
    let (mut out, mut cs) = (String::with_capacity(s.len()), s.chars());
    while let Some(c) = cs.next() {
        let esc = c == '\\' && b"\\:;".contains(&at(cs.as_str().as_bytes(), 0));
        out.push(if esc { cs.next().unwrap() } else { c });
    }
    out
}
fn is_mime(s: &str) -> bool {
    let t = s.trim();
    let has = |w: &str, k: &str| w.split(' ').any(|x| k.eq_ignore_ascii_case(x));
    t.is_empty()
        || has("pdf djvu ps html txt", t)
        || t.split_once('/').is_some_and(|(a, b)| {
            has("application text image audio video font model multipart", a)
                && !b.is_empty()
                && !b.contains(['/', '\\'])
        })
}
fn is_path_start(s: &str) -> bool {
    let t = s.trim_start();
    let b = t.as_bytes();
    let drv = b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b"/\\".contains(&b[2]);
    let sto = t
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("storage:"));
    t.starts_with(['/', '\\', '~'])
        || t.starts_with("./")
        || t.starts_with("../")
        || drv
        || sto
        || t.contains("://")
}
fn prot_colon(seg: &str, aft: &str) -> bool {
    let (b, ok) = (seg.as_bytes(), |c: &u8| {
        c.is_ascii_alphanumeric() || b"+-.".contains(c)
    });
    (b.len() == 1 && b[0].is_ascii_alphabetic() && aft.starts_with(['/', '\\']))
        || (seg.eq_ignore_ascii_case("storage") && !aft.is_empty() && !aft.starts_with(['/', '\\']))
        || (aft.starts_with("//")
            && b.first().is_some_and(u8::is_ascii_alphabetic)
            && b.iter().all(ok))
}
fn extract_path(rec: &str) -> Option<String> {
    let p = split_esc(rec, b':', |seg, aft| !prot_colon(seg, aft));
    let raw: Cow<'_, str> = match p.as_slice() {
        [only] => Cow::Borrowed(only),
        [a, b] => Cow::Borrowed([b, a][usize::from(!a.trim().is_empty() && is_mime(b))]),
        [_, mid, _] => Cow::Borrowed(mid),
        _ => {
            let n = p.len() - 1;
            let join = !is_path_start(&unescape(p[n - 1])) && is_path_start(&unescape(p[1]));
            if join {
                Cow::Owned(p[1..n].join(":"))
            } else {
                Cow::Borrowed(p[n - 1])
            }
        }
    };
    let s = unescape(&raw);
    (!s.trim().is_empty()).then(|| s.trim().to_owned())
}
