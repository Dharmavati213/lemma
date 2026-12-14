//! Commands and built-in environment lists for the structure pass.
use crate::IncludeKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Cmd {
    Section(u8, bool),
    Label,
    RefCite(u8), // 0: ref1, 1: reflist, 2: refrange, 3: hyperref, 4: cite1, 5: citemulti
    Begin,
    End,
    Inc(IncludeKind, bool, u8), // (kind, is_list, max_optionals)
    Import,
    DocumentClass,
    NewItem(bool, bool), // (xparse, is_env)
    Def,
    Let,
    MathOperator,
    PairedDelimiter,
    NewTheorem,
    DeclareTheorem,
    NewIf,
    Caption,
    Verb(u8), // 0: \verb, 1: \url, 2: \lstinline, 3: \mint, 4: \href
    IfFalse,
    EndInput,
}

#[inline(always)]
const fn bloom_bits(b: &[u8]) -> (usize, u64, usize, u64) {
    let (n, f, m, l) = (
        b.len(),
        b[0] as usize,
        b[b.len() >> 1] as usize,
        b[b.len() - 1] as usize,
    );
    let h1 = (n * 31 + f * 7 + l) & 2047;
    let h2 = (n * 17 + m * 13 + f) & 2047;
    (h1 >> 6, 1u64 << (h1 & 63), h2 >> 6, 1u64 << (h2 & 63))
}

macro_rules! define_lookup {
    ($( $($name:literal)|+ => $val:expr ),+ $(,)?) => {
        const CMD_NAMES: &[&str] = &[$($($name,)+)+];
        const CMD_LEN_BOUNDS: (usize, usize) = {
            let (mut lo, mut hi, mut i) = (usize::MAX, 0usize, 0);
            while i < CMD_NAMES.len() {
                let n = CMD_NAMES[i].len();
                if n < lo { lo = n; }
                if n > hi { hi = n; }
                i += 1;
            }
            (lo, hi)
        };
        const CMD_BLOOM: [u64; 32] = {
            let mut bits = [0u64; 32];
            let mut i = 0;
            while i < CMD_NAMES.len() {
                let (w1, m1, w2, m2) = bloom_bits(CMD_NAMES[i].as_bytes());
                bits[w1] |= m1;
                bits[w2] |= m2;
                i += 1;
            }
            bits
        };
        #[inline]
        pub(super) fn lookup(name: &str) -> Option<Cmd> {
            let b = name.as_bytes();
            if b.len() < CMD_LEN_BOUNDS.0 || b.len() > CMD_LEN_BOUNDS.1 {
                return None;
            }
            let (w1, m1, w2, m2) = bloom_bits(b);
            if (CMD_BLOOM[w1] & m1) == 0 || (CMD_BLOOM[w2] & m2) == 0 {
                return None;
            }
            lookup_match(name)
        }
        #[inline(never)]
        fn lookup_match(name: &str) -> Option<Cmd> {
            use Cmd::*;
            use IncludeKind as I;
            const NC: Cmd = NewItem(false, false);
            const DC: Cmd = NewItem(true, false);
            const C1: Cmd = RefCite(4);
            const CM: Cmd = RefCite(5);
            Some(match name {
                $( $($name)|+ => $val, )+
                _ => return None,
            })
        }
    };
}

define_lookup! {
    "part" => Section(0, false),
    "addpart" => Section(0, true),
    "chapter" => Section(1, false),
    "addchap" => Section(1, true),
    "section" => Section(2, false),
    "addsec" => Section(2, true),
    "subsection" => Section(3, false),
    "subsubsection" => Section(4, false),
    "paragraph" => Section(5, false),
    "minisec" => Section(5, true),
    "subparagraph" => Section(6, false),
    "label" => Label,
    "Autoref" | "Fref" | "Nameref" | "Vref" | "autopageref" | "autoref"
        | "eqref" | "fref" | "lcnamecref" | "nameCref" | "namecref" | "nameref"
        | "pageref" | "ref" | "subref" | "vpageref" | "vref" | "zref" => RefCite(0),
    "Cpageref" | "Cref" | "cpageref" | "cref" | "labelcpageref" | "labelcref"
        | "lcnamecrefs" | "nameCrefs" | "namecrefs" | "zcpageref" | "zcref" => RefCite(1),
    "Cpagerefrange" | "Crefrange" | "Vpagerefrange" | "Vrefrange"
        | "cpagerefrange" | "crefrange" | "vpagerefrange" | "vrefrange" => RefCite(2),
    "hyperref" => RefCite(3),
    "Autocite" | "Cite" | "Citealp" | "Citealt" | "Citeauthor" | "Citep" | "Citet"
        | "Citetitle" | "Notecite" | "Parencite" | "Pvolcite" | "Smartcite" | "Textcite"
        | "Volcite" | "autocite" | "avolcite" | "cite" | "citealp" | "citealt"
        | "citeauthor" | "citedate" | "citenum" | "citep" | "citet" | "citetitle"
        | "citeurl" | "citeyear" | "citeyearpar" | "fnotecite" | "footcite"
        | "footcitetext" | "footfullcite" | "fullcite" | "fvolcite" | "nocite"
        | "notecite" | "parencite" | "pnotecite" | "pvolcite" | "smartcite"
        | "supercite" | "textcite" | "tvolcite" | "volcite" => C1,
    "Autocites" | "Cites" | "Parencites" | "Smartcites" | "Textcites" | "autocites"
        | "cites" | "footcites" | "footcitetexts" | "parencites" | "smartcites"
        | "supercites" | "textcites" => CM,
    "begin" => Begin,
    "end" => End,
    "input" => Inc(I::Input, false, 0),
    "InputIfFileExists" | "includestandalone" => Inc(I::Input, false, 1),
    "include" => Inc(I::Include, false, 1),
    "subfile" | "subfileinclude" => Inc(I::Subfile, false, 1),
    "import" | "includefrom" | "inputfrom" | "subimport" | "subincludefrom" | "subinputfrom" => Import,
    "includegraphics" | "includepdf" | "includesvg" => Inc(I::Graphics, false, 2),
    "bibliography" => Inc(I::Bibliography, true, 0),
    "addbibresource" | "addglobalbib" | "addsectionbib" => Inc(I::BibResource, false, 1),
    "RequirePackage" | "RequirePackageWithOptions" | "usepackage" => Inc(I::Package, true, 1),
    "documentclass" | "documentstyle" => DocumentClass,
    "DeclareRobustCommand" | "newcommand" | "newrobustcmd" | "providecommand"
        | "providerobustcmd" | "renewcommand" | "renewrobustcmd" => NC,
    "def" | "edef" | "gdef" | "xdef" => Def,
    "DeclareCommandCopy" | "NewCommandCopy" | "RenewCommandCopy" | "let" => Let,
    "DeclareMathOperator" => MathOperator,
    "DeclarePairedDelimiter" | "DeclarePairedDelimiterX" => PairedDelimiter,
    "DeclareDocumentCommand" | "DeclareExpandableDocumentCommand"
        | "NewDocumentCommand" | "NewExpandableDocumentCommand"
        | "ProvideDocumentCommand" | "ProvideExpandableDocumentCommand"
        | "RenewDocumentCommand" | "RenewExpandableDocumentCommand" => DC,
    "newenvironment" | "renewenvironment" => NewItem(false, true),
    "DeclareDocumentEnvironment" | "NewDocumentEnvironment"
        | "ProvideDocumentEnvironment" | "RenewDocumentEnvironment" => NewItem(true, true),
    "newtheorem" => NewTheorem,
    "declaretheorem" => DeclareTheorem,
    "newif" => NewIf,
    "caption" => Caption,
    "Verb" | "verb" => Verb(0),
    "nolinkurl" | "url" => Verb(1),
    "lstinline" => Verb(2),
    "mint" | "mintinline" => Verb(3),
    "href" => Verb(4),
    "iffalse" => IfFalse,
    "endinput" => EndInput,
}

#[inline]
pub(super) fn is_default_theorem(name: &str) -> bool {
    matches!(
        name.strip_suffix('*').unwrap_or(name),
        "assumption"
            | "axiom"
            | "claim"
            | "conj"
            | "conjecture"
            | "construction"
            | "convention"
            | "cor"
            | "corollary"
            | "criterion"
            | "defi"
            | "definition"
            | "defn"
            | "dfn"
            | "example"
            | "exercise"
            | "fact"
            | "hypothesis"
            | "lem"
            | "lemma"
            | "notation"
            | "observation"
            | "problem"
            | "prop"
            | "proposition"
            | "question"
            | "rem"
            | "remark"
            | "rmk"
            | "situation"
            | "theorem"
            | "thm"
    )
}
#[inline]
pub(super) fn is_verbatim_env(name: &str) -> bool {
    matches!(
        name,
        "verbatim"
            | "verbatim*"
            | "Verbatim"
            | "Verbatim*"
            | "BVerbatim"
            | "LVerbatim"
            | "VerbatimOut"
            | "spverbatim"
            | "lstlisting"
            | "minted"
            | "comment"
            | "filecontents"
            | "filecontents*"
            | "luacode"
            | "luacode*"
    )
}
#[inline]
pub(super) fn is_primitive_conditional(name: &str) -> bool {
    matches!(
        name,
        "if" | "ifcat"
            | "ifnum"
            | "ifdim"
            | "ifodd"
            | "ifvmode"
            | "ifhmode"
            | "ifmmode"
            | "ifinner"
            | "ifvoid"
            | "ifhbox"
            | "ifvbox"
            | "ifx"
            | "ifeof"
            | "iftrue"
            | "iffalse"
            | "ifcase"
            | "ifdefined"
            | "ifcsname"
            | "iffontchar"
            | "ifincsname"
            | "ifpdfprimitive"
            | "ifabsnum"
            | "ifabsdim"
            | "ifprimitive"
            | "ifpdf"
            | "ifpdftex"
            | "ifluatex"
            | "ifxetex"
            | "ifPDFTeX"
            | "ifLuaTeX"
            | "ifXeTeX"
            | "if@twoside"
            | "if@twocolumn"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lookup_and_theorems() {
        assert_eq!(
            (lookup("section"), lookup("addchap")),
            (Some(Cmd::Section(2, false)), Some(Cmd::Section(1, true)))
        );
        assert_eq!(
            (lookup("cref"), lookup("parencites")),
            (Some(Cmd::RefCite(1)), Some(Cmd::RefCite(5)))
        );
        assert_eq!((lookup("sectionx"), lookup("")), (None, None));
        assert!(is_default_theorem("theorem*") && !is_default_theorem("proof"));
    }
}
