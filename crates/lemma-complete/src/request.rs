//! [`CompletionRequest`]: what is being completed and which source answers it.

use crate::CompletionDb;
use lemma_syntax::{ArgKind, Context};

#[derive(Clone, Copy, Debug)]
pub struct CompletionRequest<'a> {
    pub ctx: &'a Context,
    pub prefix: &'a str,
    pub line_before: &'a str,
}

impl<'a> CompletionRequest<'a> {
    pub fn new(ctx: &'a Context, line_before: &'a str) -> Self {
        let prefix = match ctx {
            Context::Arg { start, .. } => line_before.get(*start as usize..).unwrap_or(""),
            Context::CommandName { .. } => command_prefix(line_before).unwrap_or(""),
            _ => command_prefix(line_before)
                .or_else(|| {
                    let s = &line_before[arg_item(line_before)?.1..];
                    let sep = |c: char| ":-._/".contains(c);
                    let (b, st) = s.strip_suffix('*').map_or((s, false), |b| (b, true));
                    ((st || b.chars().any(sep)) && b.chars().all(|c| c.is_alphanumeric() || sep(c)))
                        .then_some(s)
                })
                .unwrap_or_else(|| {
                    let n = line_before
                        .chars()
                        .rev()
                        .take_while(|c| c.is_alphanumeric())
                        .map(char::len_utf8)
                        .sum::<usize>();
                    &line_before[line_before.len() - n..]
                }),
        };
        Self {
            ctx,
            prefix,
            line_before,
        }
    }

    pub fn is_command(&self) -> bool {
        let a = !matches!(self.ctx, Context::Arg { .. });
        let b = self.prefix.bytes().all(|b| b.is_ascii_alphabetic());
        a && b
            && self
                .line_before
                .strip_suffix(self.prefix)
                .is_some_and(unescaped_bs)
    }

    pub fn replace_start(&self) -> usize {
        self.line_before
            .len()
            .saturating_sub(self.prefix.len() + usize::from(self.is_command()))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ModeCtx {
    Math,
    Text,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Target<'a> {
    None,
    Command(ModeCtx),
    Environment(ModeCtx),
    Ref(&'a str),
    Cite,
    File(&'a str),
    Package(&'a str),
    Word(ModeCtx),
}

pub(crate) fn target<'a>(db: &CompletionDb, req: &CompletionRequest<'a>) -> Target<'a> {
    let mode = match req.ctx {
        Context::Comment | Context::Verbatim => return Target::None,
        Context::CommandName { .. } => return Target::Command(ModeCtx::Unknown),
        Context::Arg { cmd, kind, .. } => return arg_target(cmd, *kind),
        Context::Math { .. } => ModeCtx::Math,
        Context::Text | Context::TextInMath => ModeCtx::Text,
    };
    if req.is_command() {
        return Target::Command(mode);
    }
    if let Some((cmd, start)) = arg_item(req.line_before)
        && req.line_before.len() - start == req.prefix.len()
    {
        return match cmd {
            "end" => Target::Environment(ModeCtx::Unknown),
            "begin" => Target::Environment(mode),
            _ => match db.arg_kind(cmd).map(|k| arg_target(cmd, k)) {
                Some(t) if t != Target::None => t,
                _ => Target::Word(mode),
            },
        };
    }
    Target::Word(mode)
}

fn arg_target(cmd: &str, kind: ArgKind) -> Target<'_> {
    match kind {
        ArgKind::Env if matches!(cmd, "begin" | "end") => Target::Environment(ModeCtx::Unknown),
        ArgKind::Ref => Target::Ref(cmd),
        ArgKind::Cite => Target::Cite,
        ArgKind::File => Target::File(cmd),
        ArgKind::Package => Target::Package(cmd),
        _ => Target::None,
    }
}

fn unescaped_bs(s: &str) -> bool {
    s.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1
}

fn command_prefix(line: &str) -> Option<&str> {
    let n = line
        .bytes()
        .rev()
        .take_while(u8::is_ascii_alphabetic)
        .count();
    let (before, prefix) = line.split_at(line.len() - n);
    unescaped_bs(before).then_some(prefix)
}

pub(crate) fn arg_item(line: &str) -> Option<(&str, usize)> {
    let ends = |b| b"{},\\$% \t[]".contains(&b);
    let (b, mut i) = (line.as_bytes(), line.len());
    while i > 0 && !ends(b[i - 1]) {
        i -= 1;
    }
    let item_start = i;
    loop {
        while i > 0 && matches!(b[i - 1], b' ' | b'\t') {
            i -= 1;
        }
        match b.get(i.checked_sub(1)?)? {
            b'{' => break,
            b',' => {
                i -= 1;
                while i > 0 && !ends(b[i - 1]) {
                    i -= 1;
                }
            }
            _ => return None,
        }
    }
    let mut j = i - 1;
    while j > 0 && b[j - 1] == b']' {
        let open = b[..j - 1].iter().rposition(|&c| c == b'[')?;
        if b[open..j - 1].contains(&b'{') {
            return None;
        }
        j = open;
    }
    let name_end = j;
    j -= usize::from(j > 0 && b[j - 1] == b'*');
    let n = b[..j]
        .iter()
        .rev()
        .take_while(|c| c.is_ascii_alphabetic())
        .count();
    let start = (n > 0).then(|| j - n)?;
    unescaped_bs(&line[..start]).then(|| (&line[start..name_end], item_start))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes_arg_items_and_targets() {
        let (m, t) = (
            Context::Math {
                display: false,
                env: None,
            },
            Context::Text,
        );
        for (ctx, line, pfx, cmd, rs) in [
            (&m, r"$a+\fr", "fr", true, 3),
            (&m, r"$\", "", true, 1),
            (&t, r"a\\fr", "fr", false, 3),
            (&t, "  thm", "thm", false, 2),
            (&t, "the étale", "étale", false, 4),
            (&t, r"see \refeq{eq:co", "eq:co", false, 11),
            (&t, r"\emph{quasi-co", "quasi-co", false, 6),
            (&m, r"\frac{a+b", "b", false, 8),
        ] {
            let r = CompletionRequest::new(ctx, line);
            assert_eq!(
                (r.prefix, r.is_command(), r.replace_start()),
                (pfx, cmd, rs),
                "{line}"
            );
        }
        let arg = |c: &str, k, s| Context::Arg {
            cmd: c.into(),
            idx: 0,
            kind: k,
            start: s,
        };
        let cref = arg("cref", ArgKind::Ref, 17);
        assert_eq!(
            CompletionRequest::new(&cref, r"see \cref{sec:a, thm:ma").prefix,
            "thm:ma"
        );
        let cn = Context::CommandName { start: 2 };
        assert_eq!(CompletionRequest::new(&cn, r"$ \alp").replace_start(), 2);
        assert_eq!(CompletionRequest::new(&cn, "$ x+").replace_start(), 4);
        assert_eq!(arg_item(r"\cite[p.~3]{a,b, c"), Some(("cite", 17)));
        assert_eq!(arg_item(r"\cref*{"), Some(("cref*", 7)));
        assert!(
            [r"\\{x", "{x", r"\frac{a}{b", r"\ref{a}", ""]
                .iter()
                .all(|s| arg_item(s).is_none())
        );
        let (db, env, lab) = (
            CompletionDb::builtin(),
            arg("begin", ArgKind::Env, 7),
            arg("label", ArgKind::Label, 7),
        );
        for (ctx, line, want) in [
            (&m, r"\fr", Target::Command(ModeCtx::Math)),
            (&t, r"\fr", Target::Command(ModeCtx::Text)),
            (&t, "wor", Target::Word(ModeCtx::Text)),
            (&Context::Comment, r"\fr", Target::None),
            (&t, r"\eqref{eq:a", Target::Ref("eqref")),
            (&env, r"\begin{al", Target::Environment(ModeCtx::Unknown)),
            (&m, r"\begin{pm", Target::Environment(ModeCtx::Math)),
            (&t, r"\end{align*", Target::Environment(ModeCtx::Unknown)),
            (&m, r"\end{al", Target::Environment(ModeCtx::Unknown)),
            (&lab, r"\label{x", Target::None),
        ] {
            assert_eq!(
                target(&db, &CompletionRequest::new(ctx, line)),
                want,
                "{line}"
            );
        }
    }
}
