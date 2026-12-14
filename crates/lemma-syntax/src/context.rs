//! Syntactic context at the cursor and tracked command/environment argument signatures.
use crate::lex::{Frame as F, Stop, Tables};
use crate::structure::args::skip_blanks;
use crate::tokens::TokenKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgKind {
    Ref,
    Cite,
    Label,
    File,
    Env,
    Package,
    Key,
    Other,
}
impl ArgKind {
    pub(crate) fn is_list(self) -> bool {
        matches!(
            self,
            Self::Ref | Self::Cite | Self::File | Self::Package | Self::Key
        )
    }
    pub(crate) fn token_kind(self) -> TokenKind {
        use TokenKind::*;
        [
            RefArg, CiteArg, LabelArg, FileArg, EnvName, PackageArg, KeyArg, Text,
        ][self as usize]
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Context {
    Text,
    Math {
        display: bool,
        env: Option<Box<str>>,
    },
    TextInMath,
    Comment,
    Verbatim,
    CommandName {
        start: u32,
    },
    Arg {
        cmd: Box<str>,
        idx: u8,
        kind: ArgKind,
        start: u32,
    },
}
impl Context {
    pub fn is_math(&self) -> bool {
        matches!(self, Context::Math { .. })
    }
}

pub(crate) fn resolve(t: &Tables, fr: &[F], stop: Stop, arg_s: usize, l: &[u8]) -> Context {
    use Context as C;
    let arg = |cmd, idx, kind, from: usize| C::Arg {
        cmd,
        idx,
        kind,
        start: skip_blanks(l, from.min(l.len())) as u32,
    };
    let verb = |e: u16| {
        if t.env_entries[usize::from(e)].3 {
            C::Comment
        } else {
            C::Verbatim
        }
    };
    let math = |display, env| C::Math { display, env };
    match stop {
        Stop::Comment => C::Comment,
        Stop::CommandName(s) => C::CommandName { start: s as u32 },
        Stop::EnvName(e, s) => arg(["begin", "end"][usize::from(e)].into(), 0, ArgKind::Env, s),
        Stop::Verbatim => match fr.last() {
            Some(&F::Verbatim(e, _)) => verb(e),
            _ => C::Verbatim,
        },
        Stop::Content => {
            for &f in fr.iter().rev() {
                return match f {
                    F::Arg(spec, idx, cl, _) => {
                        let s = &t.specs[usize::from(spec)];
                        let Some(kind) = s.kind(idx, cl) else {
                            continue;
                        };
                        arg(s.0.clone(), idx, kind, arg_s)
                    }
                    F::TextInMath(_) => C::TextInMath,
                    F::Dollar | F::Paren | F::Ensure(_) => math(false, None),
                    F::DoubleDollar | F::Bracket => math(true, None),
                    F::MathEnv(e, star) => {
                        let ent = &t.env_entries[usize::from(e)];
                        let n = if star {
                            format!("{}*", ent.0).into()
                        } else {
                            ent.0.clone()
                        };
                        math(!ent.2, Some(n))
                    }
                    F::Verbatim(e, _) => verb(e),
                };
            }
            C::Text
        }
    }
}

/// Argument signature: `(opt, args, nargs, flags)` (`flags`: 1=repeat, 2=`(…)`, 4=text-only).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Shape(pub(crate) Option<ArgKind>, [ArgKind; 3], u8, pub(crate) u8);
impl Shape {
    pub(crate) fn parse(code: &str) -> Self {
        use ArgKind::*;
        const K: [ArgKind; 7] = [Ref, Cite, Label, File, Env, Package, Key];
        let mut b = code.bytes();
        let (opt, flags) = match b.next().unwrap_or(b'-') {
            b'X' => (Some(Other), 0),
            b'K' => (Some(Key), 0),
            b'R' => (Some(Ref), 0),
            b'*' => (Some(Other), 3),
            b'T' => (Some(Key), 4),
            _ => (None, 0),
        };
        let (mut args, mut nargs) = ([Other; 3], 0u8);
        for c in b {
            args[nargs as usize] = b"RCLFEPK"
                .iter()
                .position(|&x| x == c)
                .map_or(Other, |i| K[i]);
            nargs += 1;
        }
        Self(opt, args, nargs, flags)
    }
    pub(crate) fn args(&self) -> &[ArgKind] {
        &self.1[..usize::from(self.2)]
    }
}

pub(crate) const COMMANDS: &str = "\
-R:ref pageref eqref autoref Autoref nameref Nameref vref Vref fref Fref cref Cref cpageref Cpageref labelcref labelcpageref namecref nameCref lcnamecref namecrefs nameCrefs lcnamecrefs zref zpageref subref
XR:vpageref Vpageref
KR:zcref zcpageref
RX:hyperref
-RR:crefrange Crefrange cpagerefrange Cpagerefrange vrefrange Vrefrange
XRR:vpagerefrange Vpagerefrange
XC:cite Cite nocite citep Citep citet Citet citealp Citealp citealt Citealt citeauthor Citeauthor citeyear citeyearpar citetitle Citetitle citedate citeurl citenum parencite Parencite textcite Textcite autocite Autocite footcite Footcite footcitetext smartcite Smartcite supercite fullcite footfullcite notecite Notecite pnotecite Pnotecite fnotecite bibitem
*C:cites Cites parencites Parencites footcites footcitetexts smartcites Smartcites textcites Textcites supercites autocites Autocites
KL:label zlabel
-F:input include subfile subfileinclude verbatiminput includeonly bibliography addglobalbib
KF:includegraphics includepdf includestandalone includesvg lstinputlisting addbibresource externaldocument
-FF:import subimport inputfrom includefrom subinputfrom subincludefrom
KKF:inputminted
KP:usepackage RequirePackage documentclass LoadClass usetikzlibrary usepgfplotslibrary tcbuselibrary
-KP:PassOptionsToPackage PassOptionsToClass
-E:newenvironment renewenvironment NewDocumentEnvironment RenewDocumentEnvironment
KEX:newtheorem renewtheorem
KE:declaretheorem
-K:hypersetup geometry newgeometry tikzset pgfplotsset sisetup lstset KOMAoptions ExecuteBibliographyOptions pagestyle thispagestyle pagenumbering theoremstyle bibliographystyle newcounter stepcounter refstepcounter value arabic roman Roman alph Alph fnsymbol color pagecolor usetheme usecolortheme usefonttheme useinnertheme useoutertheme crefname Crefname
KK:captionsetup setlist setminted
-KX:setcounter addtocounter textcolor colorbox
-KK:numberwithin crefalias
-KKK:definecolor
-XK:DeclareMathOperator
T:arrow ar draw fill filldraw node coordinate";

pub(crate) const ENVIRONMENTS: &str = "\
K:figure figure* table table* tikzpicture tikzcd enumerate enumerate* itemize itemize* description description* tcolorbox adjustbox
KK:tabular array longtable
KXK:tabular* tabularx";

pub(crate) const SECTIONING: &str = "part chapter section subsection subsubsection paragraph subparagraph addpart addchap addsec minisec";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LineStates, ScanConfig, StrLines};
    use TokenKind as T;
    #[test]
    fn unique_commands_and_token_kinds() {
        let mut seen = std::collections::HashSet::new();
        let cmds = COMMANDS
            .lines()
            .flat_map(|l| l.split_once(':').unwrap().1.split_whitespace());
        assert!(
            cmds.chain(SECTIONING.split_whitespace())
                .all(|n| seen.insert(n))
        );
        let text = "\\newtheorem{lem}[thm]{Lemma}[section]\n\\hyperref[sec:a]{the text}\n\
            \\crefname{lem}{lemma}{lemmas}\n\\DeclareMathOperator*{\\coker}{coker}\n\
            A \\arrow[rr, \"f\"] & B \\ar[d] \\draw[thick] (0,0); \\node[above] {top};\n";
        let index = lemma_core::LineIndex::new(text);
        let cfg = std::sync::Arc::new(ScanConfig::default());
        let (mut st, mut toks) = (LineStates::new(cfg.clone()), Vec::new());
        st.rebuild(&StrLines {
            text,
            index: &index,
        });
        for (a, w, e) in [
            ("newtheorem", "thm", T::KeyArg),
            ("newtheorem", "Lemma", T::Text),
            ("hyperref", "sec:a", T::RefArg),
            ("crefname", "lem", T::KeyArg),
            ("DeclareMathOperator*{\\coker}", "coker", T::KeyArg),
            ("arrow", "rr", T::KeyArg),
            ("above]", "top", T::Text),
        ] {
            let p = text.find(a).unwrap() + a.len();
            let (l, col) = index.position(p + text[p..].find(w).unwrap());
            toks.clear();
            st.tokens(l, &text[index.line_range(l)], &mut toks);
            let k = toks
                .iter()
                .find(|t| t.start <= col && col < t.end)
                .unwrap()
                .kind;
            assert_eq!(k, e);
        }
        toks.clear();
        let ls = LineStates::new(cfg);
        ls.tokens(0, "\\[ A \\arrow[r, \"\\eta\"] & B \\]", &mut toks);
        assert!(toks.iter().all(|t| !matches!(t.kind, T::KeyArg | T::Text)));
        let arg = |c: &str, kind, start| Context::Arg {
            cmd: c.into(),
            idx: 0,
            kind,
            start,
        };
        for (a, b) in [
            (
                st.context_at(1, "\\hyperref[sec:a]{the text}", 13),
                arg("hyperref", ArgKind::Ref, 10),
            ),
            (
                ls.context_at(0, "\\label[lemma]{lem:main}", 9),
                arg("label", ArgKind::Key, 7),
            ),
            (
                ls.context_at(0, "\\label[lemma]{lem:main}", 18),
                arg("label", ArgKind::Label, 14),
            ),
        ] {
            assert_eq!(a, b);
        }
        let m = Context::Math {
            display: false,
            env: None,
        };
        assert!(m.is_math() && !Context::TextInMath.is_math());
    }
}
