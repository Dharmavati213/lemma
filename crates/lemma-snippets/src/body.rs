//! Snippet bodies: parsing into chunks and indenting continuation lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Chunk {
    Text(String),
    Stop { n: u8, default: String },
    Mirror(u8),
}
pub fn parse_body(body: &str) -> Result<Vec<Chunk>, String> {
    parse(body).map_err(|e| e.map_or_else(|m| m, |n| format!("the default of ${n} contains `$`")))
}
/// Returns `Err(Ok(n))` if stop `n`'s default contains `$`, or `Err(Err(msg))` otherwise.
pub(crate) fn parse(mut rest: &str) -> Result<Vec<Chunk>, Result<u8, String>> {
    let (mut out, mut seen) = (Vec::<Chunk>::new(), [false; 10]);
    let mk_s = |n, d: &str| Chunk::Stop {
        n,
        default: d.into(),
    };
    let push = |v: &mut Vec<Chunk>, s: &str| match v.last_mut() {
        _ if s.is_empty() => {}
        Some(Chunk::Text(t)) => t.push_str(s),
        _ => v.push(Chunk::Text(s.to_owned())),
    };
    while let Some(d) = rest.find('$') {
        push(&mut out, &rest[..d]);
        let (after, b) = (&rest[d + 1..], &rest.as_bytes()[d + 1..]);
        let dig = |i: usize| b.get(i).filter(|c| c.is_ascii_digit()).map(|c| c - b'0');
        let (stop, used) = match (b.first(), dig(0), dig(1), b.get(2)) {
            (_, Some(n), _, _) => (Some((n, "")), 1),
            _ if after.starts_with("{$}") => (None, 3),
            (Some(b'{'), _, Some(n), Some(b'}')) => (Some((n, "")), 3),
            (Some(b'{'), _, Some(n), Some(b':')) => {
                let (mut dep, mut i) = (0usize, 3);
                while i < b.len() && !(b[i] == b'}' && dep == 0) {
                    match b[i] {
                        b'\\' => i += 1,
                        b'{' => dep += 1,
                        b'}' => dep -= 1,
                        _ => {}
                    }
                    i += 1;
                }
                if i >= b.len() {
                    return Err(Err(format!("the default of ${n} has no closing `}}`")));
                }
                let def = &after[3..i];
                if def.contains('$') {
                    return Err(Ok(n));
                }
                (Some((n, def)), i + 1)
            }
            _ => (None, 0),
        };
        match stop {
            None => push(&mut out, "$"),
            Some((n, d)) if !std::mem::replace(&mut seen[n as usize], true) => {
                out.push(mk_s(n, d));
            }
            Some((0, _)) => return Err(Err("`$0` may appear only once".into())),
            Some((n, d)) if !d.is_empty() => {
                return Err(Err(format!(
                    "${n} repeats with a default; only its first occurrence may have one"
                )));
            }
            Some((n, _)) => out.push(Chunk::Mirror(n)),
        }
        rest = &after[used..];
    }
    push(&mut out, rest);
    if !seen[0] {
        out.push(mk_s(0, ""));
    }
    Ok(out)
}
pub fn with_indent(chunks: &[Chunk], indent: &str) -> Vec<Chunk> {
    let mut out = chunks.to_vec();
    for c in &mut out {
        if let Chunk::Text(s) | Chunk::Stop { default: s, .. } = c
            && !indent.is_empty()
            && let n = s.matches('\n').count()
            && n > 0
        {
            let mut r = String::with_capacity(s.len() + n * indent.len());
            for (k, l) in s.split('\n').enumerate() {
                if k > 0 {
                    r.push('\n');
                    if !l.is_empty() || k == n {
                        r.push_str(indent);
                    }
                }
                r.push_str(l);
            }
            *s = r;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse_errors_and_indent() {
        let t = |x: &str| Chunk::Text(x.into());
        let d = |n, v: &str| Chunk::Stop {
            n,
            default: v.into(),
        };
        let (s, m) = (|n| d(n, ""), Chunk::Mirror);
        for (body, exp) in [
            ("$$1$$0", vec![t("$"), s(1), t("$"), s(0)]),
            ("${$}$1${$}$0", vec![t("$"), s(1), t("$"), s(0)]),
            ("a${$}1b", vec![t("a$1b"), s(0)]),
            (
                r"${1:\frac{a}{b}}x",
                vec![d(1, r"\frac{a}{b}"), t("x"), s(0)],
            ),
            (r"${1:\}}x", vec![d(1, r"\}"), t("x"), s(0)]),
            (
                "${1:x}-${1}-$1",
                vec![d(1, "x"), t("-"), m(1), t("-"), m(1), s(0)],
            ),
            (
                r"\frac{$1}{$2}",
                vec![t(r"\frac{"), s(1), t("}{"), s(2), t("}"), s(0)],
            ),
            ("", vec![s(0)]),
            ("$0x", vec![s(0), t("x")]),
            ("α$1β${1}γ", vec![t("α"), s(1), t("β"), m(1), t("γ"), s(0)]),
        ] {
            assert_eq!(parse_body(body).unwrap(), exp, "{body:?}");
        }
        assert_eq!(
            (parse("${1:$2}"), parse_body("${2:$}")),
            (Err(Ok(1)), Err("the default of $2 contains `$`".into()))
        );
        assert!(
            ["${1:abc", r"${1:\}", "$0$0", "$1${1:x}"]
                .into_iter()
                .all(|b| matches!(parse(b), Err(Err(_))))
        );
        assert_eq!(
            with_indent(&parse_body("\\[\n  $1\n\\]\n$0").unwrap(), "  "),
            [t("\\[\n    "), s(1), t("\n  \\]\n  "), s(0)]
        );
        assert_eq!(
            with_indent(&[t("a\n\nb\n"), d(1, "x\ny")], "  "),
            [t("a\n\n  b\n  "), d(1, "x\n  y")]
        );
    }
}
