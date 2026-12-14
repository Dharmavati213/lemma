//! Parser for TeXstudio `.cwl` completion word lists.

pub const UNUSUAL: u8 = 1;
pub const HIDDEN: u8 = 2;
pub const MATH: u8 = 4;
pub const TEXT: u8 = 8;
pub const SECTIONING: u8 = 16;
pub const ENV_MATH: u8 = 32;

pub type Entry = (bool, String, String, u8, Option<char>);
pub type Sig = (String, String, [usize; 3], bool, Option<char>);

pub fn parse(src: &str) -> (Vec<String>, Vec<Entry>) {
    let (mut incs, mut ents, mut kv, mut depth) = (Vec::new(), Vec::new(), false, 0usize);
    for line in src.lines().map(str::trim_end) {
        if kv {
            kv = !line.starts_with("#endkeyvals");
        } else if let Some(d) = line.strip_prefix('#') {
            if d.starts_with("keyvals:") {
                kv = true;
            } else if d.starts_with("ifOption:") {
                depth += 1;
            } else if d.starts_with("endif") {
                depth = depth.saturating_sub(1);
            } else if let Some(n) = d.strip_prefix("include:").map(str::trim)
                && depth == 0
                && !n.is_empty()
                && !incs.iter().any(|i| i == n)
            {
                incs.push(n.into());
            }
        } else if depth == 0
            && let Some(e) = parse_entry(line)
        {
            ents.push(e);
        }
    }
    (incs, ents)
}

fn parse_entry(line: &str) -> Option<Entry> {
    let body = line.strip_prefix('\\')?;
    let (b, mut d, mut i) = (body.as_bytes(), 0i32, 0);
    while i < b.len() && !(b[i] == b'#' && d <= 0 && i > 0) {
        d += i32::from(b[i] == b'{') - i32::from(b[i] == b'}');
        i += 1 + usize::from(b[i] == b'\\');
    }
    let (code, (fl, arg)) = (&body[..i], parse_cls(body.get(i + 1..).unwrap_or("")));
    if let Some(after) = code.strip_prefix("begin{").filter(|a| !a.starts_with("%<")) {
        let (name, rest) = after.split_once('}')?;
        let ok = !name.is_empty() && !name.contains(['%', '\\', '{']);
        return ok.then(|| (true, name.into(), rest.into(), fl, arg));
    }
    if code.starts_with("end{") && !code.starts_with("end{%<") {
        return None;
    }
    let n = code
        .bytes()
        .take_while(|c| c.is_ascii_alphabetic() || *c == b'@')
        .count();
    let end = n + usize::from(code.as_bytes().get(n) == Some(&b'*'));
    (n > 0).then(|| (false, code[..end].into(), code[end..].into(), fl, arg))
}

pub fn parse_cls(s: &str) -> (u8, Option<char>) {
    let (mut fl, mut arg) = (0u8, None);
    for seg in s.split('#') {
        if seg
            .bytes()
            .take_while(|b| b.is_ascii_alphabetic() || *b == b'*')
            .count()
            >= 5
        {
            continue;
        }
        let (b, mut i) = (seg.as_bytes(), 0);
        while i < b.len() {
            match b[i] {
                b'\\' => {
                    fl |= u8::from(seg[i + 1..].split(',').any(|a| a == "math")) * ENV_MATH;
                    break;
                }
                b'/' | b'%' => break,
                b'L' if b.get(i + 1).is_some_and(u8::is_ascii_digit) => {
                    fl |= SECTIONING;
                    i += 1;
                }
                b'*' => fl |= UNUSUAL,
                b'S' => fl |= HIDDEN,
                b'm' => fl |= MATH,
                b'n' => fl |= TEXT,
                b'r' => _ = arg.get_or_insert('R'),
                b'c' | b'C' => _ = arg.get_or_insert('C'),
                b'l' => _ = arg.get_or_insert('L'),
                b'i' | b'I' | b'g' | b'b' => _ = arg.get_or_insert('F'),
                b'u' => _ = arg.get_or_insert('P'),
                _ => {}
            }
            i += 1;
        }
    }
    (fl, arg)
}

fn push_ch(out: &mut String, s: &str) -> usize {
    let n = s.chars().next().map_or(1, char::len_utf8);
    out.push_str(if s.starts_with('$') { "${$}" } else { &s[..n] });
    n
}

fn matching(b: &[u8], mut i: usize, open: u8, close: u8) -> Option<usize> {
    let mut depth = 0usize;
    while i < b.len() {
        if b[i] == b'\\' {
            i += 2;
            continue;
        }
        depth = depth + usize::from(b[i] == open) - usize::from(b[i] == close);
        if depth == 0 {
            return Some(i);
        }
        i += 1;
    }
    None
}

pub fn signature(rest: &str) -> Sig {
    let (mut sig, mut next, mut i, b) = (Sig::default(), 1u8, 0, rest.as_bytes());
    let pairs = [(b'{', b'}'), (b'[', b']'), (b'(', b')'), (b'<', b'>')];
    let mut stop = |s: &mut String, o: &str, c: &str| {
        s.push_str(o);
        if next <= 9 {
            s.push_str(&format!("${next}"));
            next += 1;
        }
        s.push_str(c);
    };
    let ph = |s: &str| {
        let c = s.replace("%<", "").replace("%>", "");
        c.split('%').next().unwrap_or("").trim().to_owned()
    };
    while i < b.len() {
        let tail = &rest[i..];
        let close = pairs.iter().find(|p| p.0 == b[i]).map(|p| p.1);
        if tail.starts_with("%|") {
            sig.0.push_str("$0");
            i += 2;
        } else if let Some(len) = tail.strip_prefix("%<").and_then(|t| t.find("%>")) {
            stop(&mut sig.0, "", "");
            sig.1.push_str(&ph(&tail[2..2 + len]));
            i += len + 4;
        } else if let Some(end) = close.and_then(|c| matching(b, i, b[i], c)) {
            let (inner, o, cl) = (&rest[i + 1..end], &rest[i..i + 1], &rest[end..end + 1]);
            if inner.contains('\\') || inner.contains("%|") {
                sig.0.push_str(o);
                let mut r = inner;
                while !r.is_empty() {
                    let skip = if r.starts_with("%|") {
                        Some(2)
                    } else {
                        r.strip_prefix("%<")
                            .and_then(|t| t.find("%>"))
                            .map(|l| l + 4)
                    };
                    if let Some(n) = skip {
                        sig.0.push_str("$0");
                        r = &r[n..];
                    } else {
                        r = &r[push_ch(&mut sig.0, r)..];
                    }
                }
                sig.0.push_str(cl);
                sig.3 = true;
            } else {
                let tag = inner.rsplit_once('%').map(|x| x.1);
                sig.4 = sig.4.or(match tag {
                    Some("ref") => Some('R'),
                    Some("labeldef") => Some('L'),
                    _ => (inner.trim() == "imagefile").then_some('F'),
                });
                stop(&mut sig.0, o, cl);
                sig.1.push_str(&format!("{o}{}{cl}", ph(inner)));
                let k = usize::from(b[i] == b'{') + 2 * usize::from(matches!(b[i], b'(' | b'<'));
                sig.2[k] += 1;
            }
            i = end + 1;
        } else {
            sig.3 |= !tail.starts_with(char::is_whitespace);
            i += push_ch(&mut sig.0, tail);
        }
    }
    sig
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cwl_and_signatures() {
        let src = "# c\n#include:amstext\n#include:amstext\n\\frac{%<num%:t%>}{%<den%>}#m\n\\begin{align}#\\math,array\n\\end{align}\n\\section*{t}#L2\n\\eqref{l}#r\n\\begin{%<e%>}\n\\end{%<e%>}\n404\n#keyvals:x\n\\no\n#endkeyvals\n#ifOption:f\n\\opt\n#include:h\n#endif\n\\,\n";
        let (incs, ents) = parse(src);
        assert_eq!(incs, ["amstext"]);
        let got: Vec<_> = ents.iter().map(|e| (e.0, &*e.1)).collect();
        let exp = [
            (false, "frac"),
            (true, "align"),
            (false, "section*"),
            (false, "eqref"),
            (false, "begin"),
            (false, "end"),
        ];
        assert_eq!(got, exp);
        assert!(ents[0].3 & MATH != 0 && ents[1].3 & ENV_MATH != 0);
        assert_eq!(
            (parse_cls("beginEnv*#%expl3"), parse_cls("SC").1),
            ((0, None), Some('C'))
        );
        let s = signature("{%<num%:t%>}{%<den%>}");
        assert_eq!((&*s.0, &*s.1, s.2[1]), ("{$1}{$2}", "{num}{den}", 2));
        assert_eq!(
            (&*signature("[r]{a}").0, &*signature("(%|\\Bigg)").0),
            ("[$1]{$2}", "($0\\Bigg)")
        );
        let r = (
            &*signature(" %|").0,
            signature("{k%labeldef}").4,
            &*signature("$").0,
        );
        assert_eq!(r, (" $0", Some('L'), "${$}"));
        let ten = "{a}{b}{c}{d}{e}{f}{g}{h}{i}{j}";
        assert_eq!(signature(ten).0, "{$1}{$2}{$3}{$4}{$5}{$6}{$7}{$8}{$9}{}");
    }
}
