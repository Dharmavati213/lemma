//! Display helpers for completion details: TeX markup in `.bib` fields, authors, truncation.

const ACCENTS: &str = "\
    '\taeiouyAEIOUYcnszCNSZ\táéíóúýÁÉÍÓÚÝćńśźĆŃŚŹ|`\taeiouAEIOU\tàèìòùÀÈÌÒÙ|\
    ^\taeiouAEIOU\tâêîôûÂÊÎÔÛ|\"\taeiouyAEIOUY\täëïöüÿÄËÏÖÜŸ|~\tanoANO\tãñõÃÑÕ|\
    =\taeiouAEIOU\tāēīōūĀĒĪŌŪ|.\tzZeE\tżŻėĖ|c\tcCsS\tçÇşŞ|v\tcCsSzZrReEnN\tčČšŠžŽřŘěĚňŇ|\
    u\taAgG\tăĂğĞ|H\toOuU\tőŐűŰ|r\taAuU\tåÅůŮ|k\taAeE\tąĄęĘ";
const LETTERS: &str = "ss=ß o=ø O=Ø ae=æ AE=Æ oe=œ OE=Œ aa=å AA=Å l=ł L=Ł i=ı j=ȷ";

pub(crate) fn detex(s: &str) -> String {
    let acc = |a: char, b: char| {
        let mut p = ACCENTS
            .split('|')
            .find(|l| l.starts_with(a))?
            .split('\t')
            .skip(1);
        let (f, t) = (p.next()?, p.next()?);
        t.chars().nth(f.chars().position(|c| c == b)?)
    };
    let (mut out, mut rest) = (String::with_capacity(s.len()), s);
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        match c {
            '{' | '}' => {}
            '~' => out.push(' '),
            '\\' => {
                let Some(next) = rest.chars().next() else {
                    break;
                };
                if next.is_ascii_alphabetic() {
                    let n = rest.bytes().take_while(u8::is_ascii_alphabetic).count();
                    let (word, tail) = rest.split_at(n);
                    rest = tail;
                    if word.len() == 1 && "cvuHrk".contains(next) {
                        if let Some((b, after)) = accent_arg(rest)
                            && let Some(l) = acc(next, b)
                        {
                            out.push(l);
                            rest = after;
                        }
                    } else if let Some(l) = LETTERS
                        .split(' ')
                        .find_map(|p| p.split_once('=').filter(|x| x.0 == word).map(|x| x.1))
                    {
                        out.push_str(l);
                        rest = rest.trim_start_matches(' ');
                    }
                } else if "'`^\"~=.".contains(next) {
                    rest = &rest[next.len_utf8()..];
                    if let Some((b, after)) = accent_arg(rest) {
                        out.push(acc(next, b).unwrap_or(b));
                        rest = after;
                    }
                } else {
                    out.push(next);
                    rest = &rest[next.len_utf8()..];
                }
            }
            _ => out.push(c),
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn accent_arg(rest: &str) -> Option<(char, &str)> {
    let r = rest.trim_start_matches(' ');
    match r.chars().next()? {
        '{' => {
            let cl = r.find('}')?;
            let b = match r[1..cl].trim() {
                "\\i" => 'i',
                "\\j" => 'j',
                s if s.chars().count() == 1 => s.chars().next()?,
                _ => return None,
            };
            Some((b, &r[cl + 1..]))
        }
        '\\' => match r[1..].chars().next()? {
            c @ ('i' | 'j') => Some((c, &r[2..])),
            _ => None,
        },
        c if c.is_alphabetic() => Some((c, &r[c.len_utf8()..])),
        _ => None,
    }
}

fn family_name(name: &str) -> String {
    let name = name.trim();
    if name.starts_with('{') && name.ends_with('}') && !name[1..name.len() - 1].contains('}') {
        return detex(name);
    }
    let (mut depth, mut sp) = (0i32, 0);
    for (i, b) in name.bytes().enumerate() {
        depth += i32::from(b == b'{') - i32::from(b == b'}');
        if depth == 0 && b == b',' {
            return detex(&name[..i]);
        }
        if depth == 0 && b == b' ' {
            sp = i + 1;
        }
    }
    let inst = sp > 0 && name[sp..].starts_with(char::is_lowercase);
    detex(if inst { name } else { &name[sp..] })
}

pub(crate) fn short_authors(s: &str) -> String {
    let (b, mut parts, mut depth, mut start, mut i) = (s.as_bytes(), Vec::new(), 0i32, 0, 0);
    while i < b.len() {
        depth += i32::from(b[i] == b'{') - i32::from(b[i] == b'}');
        let sep = depth == 0
            && b[i].is_ascii_whitespace()
            && s[i + 1..].starts_with("and")
            && b.get(i + 4).is_some_and(u8::is_ascii_whitespace);
        if sep {
            parts.push(s[start..i].trim());
            i += 4;
            start = i;
        }
        i += 1;
    }
    parts.push(s[start..].trim());
    parts.retain(|n| !n.is_empty());
    let others = parts.last() == Some(&"others");
    let names: Vec<_> = parts
        .into_iter()
        .filter(|&n| n != "others")
        .map(family_name)
        .collect();
    match names.as_slice() {
        [] => String::new(),
        [a] if !others => a.clone(),
        [a, b] if !others => format!("{a} and {b}"),
        [a, ..] => format!("{a} et al."),
    }
}

pub(crate) fn truncate(s: &str, max: usize) -> String {
    if s.char_indices().nth(max).is_none() {
        return s.to_owned();
    }
    let cut: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", cut.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detex_authors_and_truncate() {
        for (i, w) in [
            (
                r"Rev{\^e}tements {\'e}tales (SGA 1)",
                "Revêtements étales (SGA 1)",
            ),
            (r#"K\"ahler"#, "Kähler"),
            (r"\v{C}ech", "Čech"),
            (r"Erd\H{o}s", "Erdős"),
            (r#"G\"{o}del"#, "Gödel"),
            (r"Stra\ss e", "Straße"),
            (r#"Na\"{\i}ve \emph{set} theory"#, "Naïve set theory"),
            (r"A \& B~C", "A & B C"),
            (r"\'{}", ""),
            ("x\\", "x"),
        ] {
            assert_eq!(detex(i), w, "{i}");
        }
        for (i, w) in [
            ("Grothendieck, Alexander", "Grothendieck"),
            ("Mac Lane, Saunders", "Mac Lane"),
            ("{The Stacks project authors}", "The Stacks project authors"),
            ("Mac Lane, S. and Moerdijk, I.", "Mac Lane and Moerdijk"),
            ("Saunders Mac Lane", "Lane"),
            ("The Stacks project authors", "The Stacks project authors"),
            ("A, B and C, D and E, F", "A et al."),
            ("A, B and others", "A et al."),
            ("Ab{and}on, X", "Abandon"),
            ("", ""),
        ] {
            assert_eq!(short_authors(i), w, "{i}");
        }
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("a longer title here", 10), "a longer…");
        assert_eq!(truncate("ééééééé", 4), "ééé…");
    }
}
