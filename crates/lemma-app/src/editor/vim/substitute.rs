//! Single-pass Vim `:[range]s/pattern/replacement/[flags]` matching GtkSourceView semantics.
use crate::document::{self, Document};
use crate::editor::{Editor, envtools};
use gtk::prelude::*;
use lemma_core::{Origin, TextEdit};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Address {
    Line(u32),
    Current,
    End,
    Below(u32),
    SelectionStart,
    SelectionEnd,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Range {
    Cursor,
    Whole,
    Between(Address, Address),
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Substitute<'a> {
    pub range: Range,
    pub pattern: String,
    pub replacement: String,
    pub global: bool,
    pub caseless: bool,
    pub command: &'a str,
}
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    pub edits: Vec<TextEdit>,
    pub last_line: i32,
}

pub fn parse(command: &str) -> Option<Substitute<'_>> {
    let (range, rest) = parse_range(command.strip_prefix(':').unwrap_or(command))?;
    if matches!(rest.split(' ').next(), Some("set" | "sort")) {
        return None;
    }
    let opts = rest.strip_prefix('s')?;
    let sep = opts
        .chars()
        .next()
        .filter(|&c| c.is_ascii_punctuation() && c != '\\')?;
    let (pattern, replacement, flags) = split_options(&opts[1..], sep)?;
    let (global, caseless) = (flags.contains('g'), flags.contains('i'));
    (!pattern.is_empty()).then_some(Substitute {
        range,
        pattern,
        replacement,
        global,
        caseless,
        command: rest,
    })
}
fn parse_range(line: &str) -> Option<(Range, &str)> {
    if let Some(r) = line.strip_prefix('%') {
        return Some((Range::Whole, r));
    }
    if !line.starts_with(|c: char| matches!(c, '\'' | '.' | '$' | '+' | '0'..='9')) {
        return Some((Range::Cursor, line));
    }
    let (a, r) = parse_address(line)?;
    let (b, r) = parse_address(r.strip_prefix(',')?)?;
    Some((Range::Between(a, b), r))
}
fn parse_address(s: &str) -> Option<(Address, &str)> {
    let dig = |t: &str| t.bytes().take_while(u8::is_ascii_digit).count();
    let num = |t: &str| (t.len() <= 9).then(|| t.parse::<u32>().ok()).flatten();
    match s.as_bytes().first()? {
        b'\'' => match s.as_bytes().get(1)? {
            b'<' => Some((Address::SelectionStart, &s[2..])),
            b'>' => Some((Address::SelectionEnd, &s[2..])),
            _ => None,
        },
        b'.' => Some((Address::Current, &s[1..])),
        b'$' => Some((Address::End, &s[1..])),
        b'+' => {
            let n = dig(&s[1..]);
            (n > 0).then(|| Some((Address::Below(num(&s[1..=n])?), &s[1 + n..])))?
        }
        b'0'..=b'9' => {
            let n = dig(s);
            Some((Address::Line(num(&s[..n])?), &s[n..]))
        }
        _ => None,
    }
}
fn split_options(s: &str, sep: char) -> Option<(String, String, &str)> {
    fn part(s: &str, sep: char) -> Option<(String, Option<&str>)> {
        let (mut out, mut esc) = (String::new(), false);
        for (i, c) in s.char_indices() {
            if esc {
                esc = false;
                if c == sep {
                    out.pop();
                }
            } else if c == '\\' {
                esc = true;
            } else if c == sep {
                return Some((out, Some(&s[i + c.len_utf8()..])));
            }
            out.push(c);
        }
        (!esc).then_some((out, None))
    }
    let (pat, r) = part(s, sep)?;
    let Some(r) = r else {
        return Some((pat, String::new(), ""));
    };
    let (rep, fl) = part(r, sep)?;
    Some((pat, rep, fl.unwrap_or("")))
}
pub fn compile(pattern: &str, caseless: bool) -> Option<glib::Regex> {
    let mut f = glib::RegexCompileFlags::MULTILINE | glib::RegexCompileFlags::OPTIMIZE;
    if caseless {
        f |= glib::RegexCompileFlags::CASELESS;
    }
    glib::Regex::new(pattern, f, glib::RegexMatchFlags::NOTEMPTY)
        .ok()
        .flatten()
}
pub fn plan(
    text: &glib::GStr,
    regex: &glib::Regex,
    replacement: &str,
    start: usize,
    end: Option<usize>,
    global: bool,
) -> Option<Plan> {
    let (bytes, mut at, mut cur_line) = (text.as_bytes(), 0usize, 0u32);
    let mut line_at = |off: usize| {
        let o = off.min(bytes.len());
        if o > at {
            cur_line += breaks_in(bytes, at, o);
            at = o;
        }
        cur_line
    };
    let first_line = i64::from(line_at(start));
    let (mut edits, mut last_line, mut moved, mut from) = (Vec::new(), -1i64, 0i64, start);
    let found = regex
        .match_full(text, 0, glib::RegexMatchFlags::empty())
        .ok()?;
    while found.matches() {
        let (s, e) = found.fetch_pos(0)?;
        let (s, e) = (usize::try_from(s).ok()?, usize::try_from(e).ok()?);
        if s >= from {
            let line = i64::from(line_at(s)) + moved;
            if end.map_or(line != first_line, |end| s >= end) {
                break;
            }
            if global || line != last_line {
                last_line = line;
                let with = found
                    .expand_references(replacement)
                    .ok()?
                    .map(String::from)
                    .unwrap_or_default();
                let delta = i64::from(breaks_in(with.as_bytes(), 0, with.len()))
                    - i64::from(breaks_in(bytes, s, e));
                moved += delta;
                edits.push(TextEdit {
                    range: s..e,
                    text: with,
                });
            }
            from = e + text[e..].chars().next().map_or(0, char::len_utf8);
        }
        found.next().ok()?;
    }
    edits.reverse();
    Some(Plan {
        edits,
        last_line: i32::try_from(last_line).ok()?,
    })
}
fn breaks_in(b: &[u8], from: usize, to: usize) -> u32 {
    (from..to)
        .filter(|&i| match b[i] {
            b'\n' => true,
            b'\r' => b.get(i + 1) != Some(&b'\n'),
            0xE2 => b[i + 1..].starts_with(&[0x80, 0xA9]),
            _ => false,
        })
        .count() as u32
}
fn is_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\r' | '\u{c}' | '\u{b}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
    )
}
pub fn execute(editor: &Editor, command: &str) -> bool {
    let (Some(im), Some(sub)) = (editor.vim(), parse(command)) else {
        return false;
    };
    let Some(rx) = compile(&sub.pattern, sub.caseless) else {
        return false;
    };
    let (doc, buf) = (editor.document(), editor.buffer());
    let (start, end) = bounds(doc, buf, sub.range);
    let text = document::buffer_text(buf);
    let Some(pl) = plan(
        text.as_gstr(),
        &rx,
        &sub.replacement,
        start,
        end,
        sub.global,
    ) else {
        return false;
    };
    if pl.edits.is_empty() {
        return false;
    }
    drop(text);
    im.execute_command(&format!(":1,1{}", sub.command));
    if let Err(e) = envtools::without_live_rename(|| doc.apply_edits(&pl.edits, Origin::User)) {
        tracing::warn!("{command}: {e}");
        return true;
    }
    let mut cur = buf
        .iter_at_line(pl.last_line)
        .unwrap_or_else(|| buf.end_iter());
    while !cur.ends_line() && is_space(cur.char()) {
        cur.forward_char();
    }
    buf.select_range(&cur, &cur);
    true
}
fn bounds(doc: &Document, buf: &sourceview5::Buffer, range: Range) -> (usize, Option<usize>) {
    let cur = || buf.iter_at_mark(&buf.get_insert());
    let pos = |a| {
        let (c, s) = (cur(), buf.iter_at_mark(&buf.selection_bound()));
        let ls = |l| buf.iter_at_line(l).unwrap_or_else(|| buf.end_iter());
        match a {
            Address::Line(n) => ls(i32::try_from(n.saturating_sub(1)).unwrap_or(i32::MAX)),
            Address::Current => ls(c.line()),
            Address::End => buf.end_iter(),
            Address::Below(n) => {
                let mut i = c;
                i.forward_lines(i32::try_from(n).unwrap_or(i32::MAX));
                if !i.ends_line() {
                    i.forward_to_line_end();
                }
                i
            }
            Address::SelectionStart => {
                let mut i = c.min(s);
                i.set_line_offset(0);
                i
            }
            Address::SelectionEnd => {
                let mut i = c.max(s);
                if !i.ends_line() && i.starts_line() {
                    i.backward_char();
                }
                i
            }
        }
    };
    let (a, b) = match range {
        Range::Cursor => {
            let s = buf.selection_bounds().map_or_else(cur, |(s, _)| s);
            return (doc.byte_offset(&s), None);
        }
        Range::Whole => buf.bounds(),
        Range::Between(a, b) => (pos(a), pos(b)),
    };
    (doc.byte_offset(&a), Some(doc.byte_offset(&b)))
}

#[cfg(test)]
mod tests {
    use super::{Address::*, Range::*, *};
    #[test]
    fn parse_and_plan() {
        assert_eq!(parse(":%s/with/WITH/g").unwrap().command, "s/with/WITH/g");
        let p = |c, r, pat: &str, w: &str, f: u8| {
            let s = parse(c).unwrap();
            let got = (
                s.range,
                &*s.pattern,
                &*s.replacement,
                u8::from(s.global) | (u8::from(s.caseless) << 1),
            );
            assert_eq!(got, (r, pat, w, f), "{c}");
        };
        p(":%s/with/WITH/g", Whole, "with", "WITH", 1);
        p(":s/a/b/", Cursor, "a", "b", 0);
        p(":10,20s/a/b/gi", Between(Line(10), Line(20)), "a", "b", 3);
        p(":.,$s/a/b/", Between(Current, End), "a", "b", 0);
        p(":.,+3s/a/b/", Between(Current, Below(3)), "a", "b", 0);
        p(
            ":'<,'>s/a/b/",
            Between(SelectionStart, SelectionEnd),
            "a",
            "b",
            0,
        );
        p(":s/a/b/xgcI", Cursor, "a", "b", 1);
        p(":s/a/b/ix", Cursor, "a", "b", 2);
        p(":s#a/b#c\\#d#", Cursor, "a/b", "c#d", 0);
        p(":s/a\\/b/\\1\\n/", Cursor, "a/b", "\\1\\n", 0);
        p(":s/foo", Cursor, "foo", "", 0);
        p(":s/foo/bar", Cursor, "foo", "bar", 0);
        p(":s/a b/c d/", Cursor, "a b", "c d", 0);
        p("%s/x/y/", Whole, "x", "y", 0);
        let bads = ":s|:s/|:s//x/|:s/a\\|:sort|:set hls|:sav x.tex|:sx|:s a b |:s\\a\\b\\|:5s/a/b/|:.s/a/b/|:'a,'bs/x/y/|:1,s/x/y/|:+,3s/x/y/|:1234567890,2s/x/y/|: s/x/y/|:%sort|:w|:%d";
        for b in bads.split('|') {
            assert_eq!(parse(b), None, "{b}");
        }
        let r = |t: &str, pat, w, s, e: usize, g, want| {
            let (rx, gs) = (compile(pat, false).unwrap(), glib::GString::from(t));
            let pl = plan(gs.as_gstr(), &rx, w, s, (e > 0).then_some(e), g).unwrap();
            let mut out = gs.to_string();
            for ed in &pl.edits {
                out.replace_range(ed.range.clone(), &ed.text);
            }
            assert_eq!(out, want);
        };
        let (t2, cr) = ("x a a\nb a a\n", "a\r\nb\r\nc\r\n");
        r("aaa\n", "a", "b", 0, 0, true, "bab\n");
        r("aaaaaa\n", "aa", "X", 0, 0, true, "XaaX\n");
        r("a a a\n", "a", "b", 2, 0, true, "a b b\n");
        r("a a a\n", "a", "b", 2, 0, false, "a b a\n");
        r(t2, "a", "Z", 0, t2.len(), false, "x Z a\nb Z a\n");
        r(t2, "a", "Z", 0, t2.len(), true, "x Z Z\nb Z Z\n");
        r(
            "x a\nb a\nc a\nd a\n",
            "a",
            "Z",
            0,
            8,
            false,
            "x Z\nb Z\nc a\nd a\n",
        );
        r(
            "foo bar\n",
            "(foo) (bar)",
            "\\2 \\1",
            0,
            0,
            false,
            "bar foo\n",
        );
        r(
            "foo bar\n",
            "(?<x>foo)",
            "\\g<x>\\g<0>",
            0,
            0,
            false,
            "foofoo bar\n",
        );
        r("abc\n", "b", "\\U&x", 0, 0, false, "a&Xc\n");
        r("ab\ncd\nef\n", "b\\ncd\\ne", "X", 0, 9, false, "aXf\n");
        r("caf\u{e9} x\n", "\\w+", "W", 0, 0, true, "W W\n");
        r("a a\na\n", "a", "\\n", 0, 0, true, "\n a\na\n");
        r("a\na\na\n", "a", "b\\nc", 0, 6, false, "b\nc\nb\nc\nb\nc\n");
        r("aXa aXa\n", "a", "aa", 0, 0, true, "aaXaa aaXaa\n");
        r(cr, "\\r", "", 0, cr.len(), false, "a\nb\nc\n");
        r(cr, "\\r", "", 0, 0, true, "a\nb\r\nc\r\n");
        r(cr, "\\n", ";", 0, cr.len(), false, "a\r;b\r\nc\r;");
        r("x\ny\n", "^", "> ", 0, 4, false, "x\ny\n");
        let (rx, gs) = (
            compile("a", false).unwrap(),
            glib::GString::from("a\na\nb\na\n"),
        );
        let pl = plan(gs.as_gstr(), &rx, "x\\ny", 0, Some(gs.len()), false).unwrap();
        assert_eq!((pl.edits.len(), pl.last_line), (3, 5));
        assert!(
            pl.edits
                .windows(2)
                .all(|w| w[1].range.end <= w[0].range.start)
        );
        let t3 = glib::GString::from("a\na\na\n");
        assert_eq!(
            plan(t3.as_gstr(), &rx, "x\\r", 0, Some(6), false)
                .unwrap()
                .last_line,
            4
        );
        assert_eq!(plan(gs.as_gstr(), &rx, "\\g", 0, None, false), None);
        assert_eq!(
            plan(gs.as_gstr(), &rx, "\\x00y", 0, None, false)
                .unwrap()
                .edits[0]
                .text,
            "y"
        );
        assert_eq!(
            (breaks_in(b"a\r\nb", 1, 2), breaks_in(b"a\r\nb", 2, 3)),
            (0, 1)
        );
        assert_eq!(breaks_in("x\r\ny\nz\r\u{2029}w".as_bytes(), 0, 11), 4);
        assert!(is_space('\u{3000}') && !is_space('\u{85}') && !is_space('x'));
    }
}
