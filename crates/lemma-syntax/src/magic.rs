//! Magic comments: `% !TEX root`, `% !TEX program` and `\documentclass[parent]{subfiles}`.
use crate::lex::is_letter;
use crate::structure::args::{at, delim};
use std::path::PathBuf;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Magic {
    pub root: Option<PathBuf>,
    pub program: Option<String>,
    pub subfiles_parent: Option<PathBuf>,
}

pub fn parse_magic(text: &str) -> Magic {
    let (mut m, mut cls, mut pre, mut off) = (Magic::default(), false, 0usize, 0usize);
    for line in text.split('\n') {
        let bom = [' ', '\t', if off == 0 { '\u{feff}' } else { ' ' }];
        let trim = line.trim_start_matches(bom).trim_end_matches('\r');
        if let Some(comment) = trim.strip_prefix('%') {
            read_magic_comment(comment, &mut m);
            if m.root.is_some() && m.program.is_some() && cls {
                break;
            }
        } else if !trim.is_empty() {
            let code = line.split_once('%').map_or(line, |(c, _)| c);
            if !cls && let Some(p) = code.find("\\documentclass") {
                cls = true;
                let (a, b) = (off + p + 14, text.as_bytes());
                if !is_letter(at(b, a))
                    && let Some((o, e)) = delim(b, a, b'[')
                    && let Some((c, _)) = delim(b, e, b'{')
                    && text[c].trim() == "subfiles"
                    && !text[o.clone()].trim().is_empty()
                {
                    m.subfiles_parent = Some(PathBuf::from(text[o].trim()));
                }
            }
            if code.contains("\\begin{document}")
                || !cls
                || (m.root.is_some() && m.program.is_some())
            {
                break;
            }
        }
        pre += usize::from(cls);
        if pre >= 256 {
            break;
        }
        off += line.len() + 1;
    }
    m
}

fn read_magic_comment(comment: &str, m: &mut Magic) {
    let Some(r) = comment.trim_start_matches([' ', '\t']).strip_prefix('!') else {
        return;
    };
    let r = r.trim_start();
    if !r.get(..3).is_some_and(|h| h.eq_ignore_ascii_case("tex")) {
        return;
    }
    let s = r[3..].trim_start();
    let Some((k, v)) = (s.len() < r.len() - 3).then(|| s.split_once('=')).flatten() else {
        return;
    };
    let (k, v) = (k.trim_end(), v.trim());
    if k.eq_ignore_ascii_case("root") && m.root.is_none() && !v.is_empty() {
        m.root = Some(PathBuf::from(v));
    } else if (k.eq_ignore_ascii_case("ts-program") || k.eq_ignore_ascii_case("program"))
        && m.program.is_none()
        && !v.is_empty()
        && v.bytes().all(|c| c.is_ascii_alphabetic())
    {
        m.program = Some(v.to_ascii_lowercase());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn comment_forms() {
        let mut m = Magic::default();
        for (line, root, prog) in [
            (" !TeXroot = main.tex", None, None),
            (" ! TeX rooted = x", None, None),
            (" !TeX  ROOT =  ../main.tex \r", Some("../main.tex"), None),
            (
                "!tex program = pdflatex -shell-escape",
                Some("../main.tex"),
                None,
            ),
            (
                "! TEX TS-program = XeLaTeX",
                Some("../main.tex"),
                Some("xelatex"),
            ),
        ] {
            read_magic_comment(line, &mut m);
            assert_eq!(
                (m.root.as_deref(), m.program.as_deref()),
                (root.map(std::path::Path::new), prog)
            );
        }
    }
}
