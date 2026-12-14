//! Plain-English explanations of common TeX/LaTeX errors and their quick-fix edits.
use lemma_core::TextEdit;
use std::ops::Range;

macro_rules! error_kinds {
    ($($v:ident)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum ErrorKind { $($v),* }
        impl ErrorKind {
            pub const ALL: [ErrorKind; 0 $(+ { let _ = stringify!($v); 1 })*] = [$(Self::$v),*];
            pub fn is_warning(self) -> bool { (self as u8) >= (Self::ReferenceUndefined as u8) }
        }
    };
}
error_kinds! {
    UndefinedControlSequence MissingDollar EnvironmentUndefined MismatchedEnd FileNotFound
    MissingBeginDocument ExtraBraceOrDollar TooManyBraces MissingBrace ExtraAlignmentTab
    MisplacedAlignmentTab DoubleScript DisplayMathEnd ParagraphEnded FileEnded NoLineToEnd
    AlreadyDefined MissingItem OnlyInPreamble UnicodeCharacter InvalidInMathMode MissingNumber
    IllegalUnit OptionClash NotInOuterParMode LeftRight ArgumentExtraBrace IllegalParameter
    CapacityExceeded DimensionTooLarge UnknownKey UndefinedColor FloatsLost TooManyFloats
    OutputLoop ReferenceUndefined CitationUndefined LabelMultiplyDefined OverfullBox UnderfullBox
}

crate::pub_types! {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum FixHint {
        WrapInMath, UndefinedCommand { name: String }, UndefinedEnvironment { name: String },
        MismatchedEnd { begin: String, end: String }, FileNotFound { name: String }, MissingBeginDocument,
    }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Explanation { pub kind: ErrorKind, pub text: String, pub fix: Option<FixHint> }
    #[derive(Clone, Copy)]
    enum Ext { Between, Shown, ShownTrim, TrimDot, Word(&'static str), Quoted(&'static str), QuotedIf(&'static str) }
}

use ErrorKind as E;
macro_rules! simple_tbl {
    ($([$($p:literal),+] => $k:ident : $t:literal;)*) => {
        const SIMPLE_RULES: &[(&[&str], ErrorKind, &str)] = &[$( (&[$($p),+], E::$k, $t) ),*];
    };
}
simple_tbl! {
    ["Missing $ inserted"] => MissingDollar : "Something that only works in math (such as _, ^ or \\alpha) appeared in text, so TeX started a formula on its own; put the formula between $ and $.";
    ["Missing \\begin{document}"] => MissingBeginDocument : "Text was found before \\begin{document}: a stray character in the preamble, or \\begin{document} itself is missing.";
    ["Extra }, or forgotten"] => ExtraBraceOrDollar : "A closing brace } has no matching {, or the $ that should close a formula before it is missing.";
    ["Too many }'s"] => TooManyBraces : "There is a closing brace } without a matching opening brace {.";
    ["Missing } inserted", "Missing { inserted"] => MissingBrace : "TeX expected a brace here: a group or formula is not closed properly, usually because a { or } is missing.";
    ["Extra alignment tab has been changed"] => ExtraAlignmentTab : "A row of this table or alignment has more & separators than it has columns; add a column to the column specification or remove an &.";
    ["Misplaced alignment tab character"] => MisplacedAlignmentTab : "& separates the columns of tables and alignments and cannot appear in ordinary text; write \\& for an ampersand.";
    ["Double superscript"] => DoubleScript : "A symbol has two superscripts, as in x^2^3; write x^{2^3} or {x^2}^3.";
    ["Double subscript"] => DoubleScript : "A symbol has two subscripts, as in x_1_2; write x_{1_2} or {x_1}_2.";
    ["Display math should end with $$"] => DisplayMathEnd : "A display formula opened with $$ is closed by a single $ (or the other way round); write displays as \\[ … \\].";
    ["Runaway argument", "Runaway text"] => ParagraphEnded : "An argument was never closed: TeX read on to a blank line or the end of the file looking for its closing brace }.";
    ["There's no line here to end"] => NoLineToEnd : "A line break \\\\ comes where no line has started (at the start of a paragraph or right after a list); use a blank line or \\vspace instead.";
    ["Something's wrong--perhaps a missing \\item", "Lonely \\item"] => MissingItem : "List environments (itemize, enumerate, description) need \\item before their text, and \\item only works inside such a list.";
    ["Can be used only in preamble"] => OnlyInPreamble : "This command (such as \\usepackage) only works before \\begin{document}; move it to the preamble.";
    ["Missing number, treated as zero"] => MissingNumber : "TeX expected a number or a length here; a common cause is a [ right after \\\\, which TeX reads as an optional spacing argument.";
    ["Illegal unit of measure"] => IllegalUnit : "A length is missing its unit (pt, cm, mm, em, ex, …), as in \\vspace{2}.";
    ["Not in outer par mode"] => NotInOuterParMode : "A figure, table or \\marginpar is inside a box, minipage or footnote, where floats cannot go; move it out, or use the [H] placement of the float package.";
    ["Missing \\right. inserted", "Extra \\right", "Missing delimiter"] => LeftRight : "\\left and \\right must come in pairs within one formula (and one line of an alignment); use \\left. or \\right. for an invisible side.";
    ["Dimension too large"] => DimensionTooLarge : "A length came out larger than TeX allows (about 5.75 m); in TikZ and pgfplots, coordinates or data values that are too large cause this, so scale them down.";
    ["Float(s) lost"] => FloatsLost : "A figure, table or margin note (\\marginpar, \\todo) inside a box, a footnote or another figure could not be placed and is missing from the output; move it out.";
    ["Too many unprocessed floats"] => TooManyFloats : "Too many figures and tables wait to be placed, usually because an earlier one has nowhere to go (only [h] or [b], or too large); allow [htbp], make it smaller, or add a \\clearpage.";
    ["Overfull \\hbox"] => OverfullBox : "A line sticks out into the margin because TeX found no good place to break it; rephrase, allow hyphenation with \\-, or break a long formula.";
    ["Underfull \\hbox"] => UnderfullBox : "A line is spaced too loosely, often because of \\\\ or \\newline at the end of a paragraph or a very short line; usually harmless.";
    ["Overfull \\vbox"] => OverfullBox : "Something is too tall for its page or box and sticks out at the bottom: usually a figure, table or formula taller than the page, or a box of fixed height.";
    ["Underfull \\vbox"] => UnderfullBox : "A page is spaced too loosely from top to bottom, often because a large figure or a page break left too little text to fill it; usually harmless.";
}

macro_rules! tpl_tbl {
    ($($pre:literal, $suf:literal, $ext:expr => $k:ident : $t:literal;)*) => {
        const TEMPLATE_RULES: &[(&str, &str, Ext, ErrorKind, &str)] = &[$(($pre, $suf, $ext, E::$k, $t)),*];
    };
}
tpl_tbl! {
    "Paragraph ended before ", " was complete", Ext::Shown => ParagraphEnded : "The argument of $1 contains a blank line, or its closing brace } is missing.";
    "File ended while scanning use of ", "", Ext::ShownTrim => FileEnded : "The file ended inside the argument of $1: a closing brace } is missing (the problem starts where that argument begins).";
    "Command ", " already defined", Ext::Between => AlreadyDefined : "\\newcommand cannot define $1, because it already exists; choose another name, or use \\renewcommand to replace it.";
    "Unicode character ", "", Ext::Word("this character") => UnicodeCharacter : "pdfLaTeX has no glyph for the character $1; type the LaTeX command for it, or build with LuaLaTeX or XeLaTeX.";
    "Command ", " invalid in math mode", Ext::Between => InvalidInMathMode : "$1 only works in text but appears inside a formula; often a closing $ is missing before it.";
    "Option clash for package ", "", Ext::TrimDot => OptionClash : "The package $1 is loaded twice with different options (perhaps once by the class or another package); load it once with all its options.";
    "Argument of ", " has an extra }", Ext::Shown => ArgumentExtraBrace : "A } ends the argument of $1 before it began; usually a { is missing.";
    "Illegal parameter number in definition of ", "", Ext::TrimDot => IllegalParameter : "The definition of $1 uses #1, #2, … beyond its number of arguments, or a # that should be written \\#.";
    "Package keyval: ", " undefined", Ext::Between => UnknownKey : "“$1” is not an option of the command or package it is given to: it is misspelled, or it belongs to another command.";
    "Package pgfkeys: I do not know the key", "", Ext::Quoted("this key") => UnknownKey : "The key “$1” is unknown: it is misspelled, or the TikZ library (\\usetikzlibrary) or package that defines it is not loaded.";
    "Package xcolor: Undefined color", "", Ext::Quoted("this color") => UndefinedColor : "The color “$1” is not defined: it is misspelled, or it needs a \\definecolor (or an xcolor option such as dvipsnames) first.";
    "Output loop---", " consecutive dead cycles", Ext::Between => OutputLoop : "LaTeX failed to finish a page $1 times in a row, which follows from an earlier error (usually about figures and tables); fix that one first.";
    "Reference ", " undefined", Ext::QuotedIf("this label") => ReferenceUndefined : "There is no \\label{$1} in the project, or the document needs one more build to resolve it.";
    "Citation ", " undefined", Ext::QuotedIf("this key") => CitationUndefined : "The key $1 is in no bibliography file the document reads, or BibTeX or biber has not run since it was added.";
    "Label ", "multiply defined", Ext::QuotedIf("this label") => LabelMultiplyDefined : "Two \\label commands use the name $1, so references to it may point to the wrong place.";
}

const GENERATED_EXTS: &str = ".aux .toc .lof .lot .out .bbl .nav .snm";

pub fn explain(message: &str, context: Option<&str>) -> Option<Explanation> {
    let m = message.trim();
    let exp = |kind, text: String, fix| Some(Explanation { kind, text, fix });
    for &(prefixes, kind, text) in SIMPLE_RULES {
        if prefixes.iter().any(|p| m.starts_with(p)) {
            let fix = match kind {
                E::MissingDollar => Some(FixHint::WrapInMath),
                E::MissingBeginDocument => Some(FixHint::MissingBeginDocument),
                _ => None,
            };
            return exp(kind, text.to_owned(), fix);
        }
    }
    if m.starts_with("Undefined control sequence") {
        let name = context.and_then(undefined_name);
        let text = name.as_ref().map_or_else(
            || "TeX does not know a command on this line: it is misspelled, or it comes from a package that is not loaded.".to_owned(),
            |n| format!("TeX does not know the command \\{n}: it is misspelled, or it comes from a package that is not loaded."),
        );
        return exp(
            E::UndefinedControlSequence,
            text,
            name.map(|name| FixHint::UndefinedCommand { name }),
        );
    }
    if let Some(n) = m
        .strip_prefix("Environment ")
        .and_then(|r| r.find(" undefined").map(|i| &r[..i]))
    {
        let t = format!(
            "LaTeX does not know the environment “{n}”: it is misspelled, or the package (or the \\newtheorem) that defines it is missing."
        );
        return exp(
            E::EnvironmentUndefined,
            t,
            Some(FixHint::UndefinedEnvironment { name: n.into() }),
        );
    }
    if let Some((begin, rest)) = m.strip_prefix("\\begin{").and_then(|r| r.split_once('}'))
        && let Some((end, _)) = rest
            .split_once("ended by \\end{")
            .and_then(|(_, r)| r.split_once('}'))
    {
        if begin == "document" {
            let t = format!(
                "LaTeX found \\end{{{end}}} without a matching \\begin{{{end}}}; this is often a consequence of an earlier error about “{end}”."
            );
            return exp(E::MismatchedEnd, t, None);
        }
        let opened = rest
            .trim_start()
            .strip_prefix("on input line ")
            .and_then(|r| r.find(" ended").map(|i| &r[..i]))
            .map_or_else(String::new, |l| format!(" opened on line {l}"));
        let t = format!(
            "The environment “{begin}”{opened} is closed by \\end{{{end}}}; the names of \\begin and \\end must match."
        );
        return exp(
            E::MismatchedEnd,
            t,
            Some(FixHint::MismatchedEnd {
                begin: begin.into(),
                end: end.into(),
            }),
        );
    }
    let missing_file = m
        .strip_prefix("File `")
        .and_then(|r| r.split_once("' not found").map(|(n, _)| (n, false)))
        .or_else(|| {
            m.strip_prefix("I can't find file `")
                .and_then(|r| r.split_once('\'').map(|(n, _)| (n, true)))
        });
    if let Some((n, own)) = missing_file {
        if own && GENERATED_EXTS.split(' ').any(|e| n.ends_with(e)) {
            let t = format!(
                "TeX could not read its own file “{n}”; this follows from an earlier error (often a missing \\begin{{document}})."
            );
            return exp(E::FileNotFound, t, None);
        }
        let t = format!(
            "TeX cannot find the file “{n}”: check its name and folder (paths are relative to the main document)."
        );
        return exp(
            E::FileNotFound,
            t,
            Some(FixHint::FileNotFound { name: n.into() }),
        );
    }
    if let Some(r) = m.strip_prefix("TeX capacity exceeded") {
        let what = r
            .split_once('[')
            .and_then(|(_, r)| r.split_once('='))
            .map_or("memory", |(w, _)| w.trim());
        let text = match what {
            "input stack size" | "grouping levels" | "parameter stack size" | "save size" | "semantic nest size" | "expansion depth" =>
                format!("TeX reached its limit of {what}, almost always because a command calls itself without end, such as a \\renewcommand whose new definition uses the command itself."),
            "text input levels" => "Files are \\input inside each other too deeply, usually because a file inputs itself.".into(),
            _ => format!("TeX reached its limit of {what}: a command may call itself without end, or the document builds something (a table, a picture, a plot) too large for TeX."),
        };
        return exp(E::CapacityExceeded, text, None);
    }
    for &(pre, suf, ext, kind, tpl) in TEMPLATE_RULES {
        let Some(rest) = m.strip_prefix(pre) else {
            continue;
        };
        let val = match ext {
            Ext::Between => rest.find(suf).map(|i| &rest[..i]),
            Ext::Shown => rest.find(suf).map(|i| shown_command(&rest[..i])),
            Ext::ShownTrim => Some(shown_command(rest.trim_end_matches(['.', ' ']))),
            Ext::TrimDot => Some(rest.trim_end_matches('.')),
            Ext::Word(d) => Some(rest.split_whitespace().next().unwrap_or(d)),
            Ext::Quoted(d) => Some(quoted(rest).unwrap_or(d)),
            Ext::QuotedIf(d) => rest.contains(suf).then(|| quoted(m).unwrap_or(d)),
        };
        if let Some(v) = val {
            return exp(kind, tpl.replace("$1", v), None);
        }
    }
    None
}

fn quoted(s: &str) -> Option<&str> {
    let start = s.find(['`', '\''])? + 1;
    Some(&s[start..start + s[start..].find('\'')?]).filter(|n| !n.is_empty())
}
fn shown_command(cmd: &str) -> &str {
    let c = cmd.trim();
    if c.contains('@') || c.is_empty() {
        "a command"
    } else {
        c
    }
}
fn split_context(ctx: &str) -> Option<(&str, &str)> {
    let (pre, post) = ctx.split_once(" <HERE>")?;
    Some((pre, post.trim_start()))
}

pub fn undefined_name(context: &str) -> Option<String> {
    let pre = split_context(context)?.0.trim_end();
    let name = &pre[pre.rfind('\\')? + 1..];
    let letters = name
        .bytes()
        .take_while(|b| b.is_ascii_alphabetic() || *b == b'@')
        .count();
    if letters == 0 {
        let mut ch = name.chars();
        let sym = ch.next()?;
        return ch.next().is_none().then(|| sym.to_string());
    }
    (letters == name.len()).then(|| name.to_owned())
}

pub fn error_point(line_text: &str, context: &str) -> Option<usize> {
    let (pre, post) = split_context(context)?;
    let (pre, post) = (
        pre.strip_prefix("...").unwrap_or(pre),
        post.strip_suffix("...").unwrap_or(post),
    );
    let post_head: String = post
        .strip_suffix("^^M")
        .unwrap_or(post)
        .trim()
        .chars()
        .take(24)
        .collect();
    if pre.trim().is_empty() {
        let indent = line_text.len() - line_text.trim_start().len();
        return line_text[indent..]
            .starts_with(post_head.as_str())
            .then_some(indent);
    }
    let mut found = None;
    for (at, _) in line_text.match_indices(pre) {
        let pt = at + pre.len();
        if post_head.is_empty() || line_text[pt..].trim_start().starts_with(post_head.as_str()) {
            if found.is_some() {
                return None;
            }
            found = Some(pt);
        }
    }
    found
}

const OPERATORS: &str = "+ - = < > / | \\le \\ge \\leq \\geq \\neq \\to \\cdot \\times \\in \\subset \\subseteq \\approx \\sim \\cong \\simeq \\equiv \\mapsto \\pm \\circ \\otimes \\oplus \\cap \\cup";

pub fn math_run(
    line_text: &str,
    point: usize,
    is_math_command: &dyn Fn(&str) -> bool,
) -> Option<Range<usize>> {
    let bytes = line_text.as_bytes();
    let point = point.min(bytes.len());
    let before = line_text
        .is_char_boundary(point)
        .then(|| &line_text[..point])?;
    let letters = before
        .bytes()
        .rev()
        .take_while(u8::is_ascii_alphabetic)
        .count();
    let math_trig = before.ends_with(['_', '^'])
        || (letters > 0
            && before[..before.len() - letters].ends_with('\\')
            && is_math_command(&before[before.len() - letters..]));
    if !math_trig {
        return None;
    }
    let (mut start, mut end, mut depth) = (point, point, 0i32);
    while start > 0 {
        match bytes[start - 1] {
            b' ' | b'\t' | b'$' => break,
            b'}' => depth += 1,
            b'{' if depth == 0 => break,
            b'{' => depth -= 1,
            _ => {}
        }
        start -= 1;
    }
    depth = 0;
    while end < bytes.len() {
        match bytes[end] {
            b' ' | b'\t' | b'$' | b'\r' | b'%' => break,
            b'{' => depth += 1,
            b'}' if depth == 0 => break,
            b'}' => depth -= 1,
            _ => {}
        }
        end += 1;
    }
    let unbal = |r: &str, o: char, c: char, gt: bool| {
        if gt {
            r.starts_with(o) && r.matches(o).count() > r.matches(c).count()
        } else {
            r.ends_with(c) && r.matches(o).count() < r.matches(c).count()
        }
    };
    while {
        let r = &line_text[start..end];
        (r.ends_with(['.', ',', ';', ':', '!', '?']) && end > point)
            || unbal(r, '(', ')', false)
            || unbal(r, '[', ']', false)
    } {
        end -= 1;
    }
    while start < end && {
        let r = &line_text[start..end];
        unbal(r, '(', ')', true) || unbal(r, '[', ']', true)
    } {
        start += 1;
    }
    if start >= end || point < start || point > end {
        return None;
    }
    let is_op = |s: &str| OPERATORS.split(' ').any(|o| o == s);
    let is_operand = |w: &str| {
        let w = w.trim_end_matches(['.', ',', ';', ':', '!', '?']);
        let mathy = w.contains(['_', '^'])
            || w.match_indices('\\').any(|(at, _)| {
                let r = &w[at + 1..];
                let n = r.bytes().take_while(u8::is_ascii_alphabetic).count();
                n > 0 && is_math_command(&r[..n])
            });
        !w.is_empty()
            && !w.contains('$')
            && (mathy
                || w.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                || (w.len() <= 2 && w.bytes().all(|b| b.is_ascii_alphanumeric()))
                || (w.starts_with(['(', '[']) && w.bytes().any(|b| b.is_ascii_alphanumeric())))
    };
    while let Some((op, operand)) = {
        let mut it = words(&line_text[end..]);
        it.next().zip(it.next())
    } && is_op(op.1)
        && is_operand(operand.1)
    {
        end = line_text[..end + operand.0.end]
            .trim_end_matches(['.', ',', ';', ':', '!', '?'])
            .len();
    }
    while let Some((operand, op)) = {
        let (mut p, mut l) = (None, None);
        for w in words(&line_text[..start]) {
            (p, l) = (l, Some(w));
        }
        p.zip(l)
    } && is_op(op.1)
        && is_operand(operand.1)
    {
        start = operand.0.start;
    }
    Some(start..end)
}

fn words(text: &str) -> impl Iterator<Item = (Range<usize>, &str)> {
    let mut off = 0;
    text.split(' ').filter_map(move |w| {
        let s = off;
        off += w.len() + 1;
        (!w.is_empty()).then_some((s..s + w.len(), w))
    })
}

pub fn wrap_in_math_edit(
    line_text: &str,
    line_start: usize,
    context: &str,
    is_math_command: &dyn Fn(&str) -> bool,
) -> Option<Vec<TextEdit>> {
    let run = math_run(line_text, error_point(line_text, context)?, is_math_command)?;
    Some(vec![
        TextEdit::insert(line_start + run.end, "$"),
        TextEdit::insert(line_start + run.start, "$"),
    ])
}

fn osa_distance(a: &[char], b: &[char], rows: &mut Vec<usize>) -> usize {
    let (n, m, w) = (a.len(), b.len(), b.len() + 1);
    if rows.len() < 3 * w {
        rows.resize(3 * w, 0);
    }
    rows[..w].iter_mut().enumerate().for_each(|(j, c)| *c = j);
    for i in 1..=n {
        let (cur, prev, prev2) = ((i % 3) * w, ((i - 1) % 3) * w, ((i + 1) % 3) * w);
        rows[cur] = i;
        for j in 1..=m {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut v = (rows[prev + j] + 1)
                .min(rows[cur + j - 1] + 1)
                .min(rows[prev + j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                v = v.min(rows[prev2 + j - 2] + 1);
            }
            rows[cur + j] = v;
        }
    }
    rows[(n % 3) * w + m]
}

pub fn edit_distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    osa_distance(&a, &b, &mut Vec::with_capacity(3 * (b.len() + 1)))
}

pub fn closest<'a>(name: &str, candidates: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let a: Vec<char> = name.chars().collect();
    let limit = match a.len() {
        0..=4 => 1,
        5..=8 => 2,
        _ => 3,
    };
    let (mut b, mut rows, mut best) = (
        Vec::with_capacity(a.len() + limit + 1),
        vec![0; 3 * (a.len() + limit + 2)],
        None::<(usize, &str)>,
    );
    for c in candidates {
        if c == name || c.len().abs_diff(name.len()) > limit {
            continue;
        }
        b.clear();
        b.extend(c.chars());
        let d = osa_distance(&a, &b, &mut rows);
        if d <= limit && best.is_none_or(|(bd, _)| d < bd) {
            best = Some((d, c));
        }
    }
    best.map(|(_, c)| c)
}

fn lines_with_offsets(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut off = 0;
    text.split('\n').map(move |l| {
        let s = off;
        off += l.len() + 1;
        (s, l)
    })
}
fn code_part(line: &str) -> &str {
    lemma_core::comment_start(line).map_or(line, |at| &line[..at])
}
fn begin_document(text: &str) -> Option<usize> {
    lines_with_offsets(text)
        .find_map(|(s, l)| code_part(l).find("\\begin{document}").map(|at| s + at))
}

pub fn loads_package(text: &str, package: &str) -> bool {
    text[..begin_document(text).unwrap_or(text.len())]
        .split('\n')
        .any(|line| {
            let code = code_part(line);
            ["\\usepackage", "\\RequirePackage"].iter().any(|cmd| {
                code.match_indices(cmd).any(|(at, _)| {
                    let mut r = code[at + cmd.len()..].trim_start();
                    if let Some(after) = r.strip_prefix('[') {
                        r = after.split_once(']').map_or(r, |(_, x)| x.trim_start());
                    }
                    r.strip_prefix('{')
                        .and_then(|x| x.split_once('}'))
                        .is_some_and(|(ns, _)| ns.split(',').any(|n| n.trim() == package))
                })
            })
        })
}

fn preamble_insertion_point(text: &str, after: &[&str]) -> Option<usize> {
    let preamble = &text[..begin_document(text).unwrap_or(text.len())];
    let (mut class_end, mut last) = (None, None);
    for (start, line) in lines_with_offsets(preamble) {
        let code = code_part(line);
        let ends = |n: &str| arguments_end(preamble, start + code.rfind(n)? + n.len());
        class_end = ends("\\documentclass").or(class_end);
        last = after.iter().filter_map(|a| ends(a)).max().or(last);
    }
    let end = last.or(class_end)?;
    Some(
        preamble[end..]
            .find('\n')
            .map_or(preamble.len(), |k| end + k + 1),
    )
}

fn arguments_end(text: &str, mut at: usize) -> Option<usize> {
    let b = text.as_bytes();
    let eol = |p: usize| text[p..].find('\n').map_or(b.len(), |k| p + k);
    at += usize::from(b.get(at) == Some(&b'*'));
    let mut end = at;
    loop {
        while let Some(&c) = b.get(at) {
            match c {
                b' ' | b'\t' | b'\r' | b'\n' => at += 1,
                b'%' => at = eol(at),
                _ => break,
            }
        }
        if !matches!(b.get(at), Some(b'[' | b'{')) {
            return Some(end);
        }
        let mut depth = 0usize;
        loop {
            match *b.get(at)? {
                b'\\' => at += 1,
                b'%' => at = eol(at),
                b'[' | b'{' => depth += 1,
                b']' | b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            at += 1;
        }
        at += 1;
        end = at;
    }
}

pub fn usepackage_edit(text: &str, package: &str) -> Option<TextEdit> {
    if loads_package(text, package) {
        return None;
    }
    let at = preamble_insertion_point(text, &["\\usepackage", "\\RequirePackage"])?;
    let pfx = ["", "\n"][usize::from(at == text.len() && !text.ends_with('\n'))];
    Some(TextEdit::insert(
        at,
        format!("{pfx}\\usepackage{{{package}}}\n"),
    ))
}

pub fn newtheorem_edit(text: &str, env: &str, shared: Option<&str>) -> Option<TextEdit> {
    let end = begin_document(text).unwrap_or(text.len());
    let has_thm = text[..end]
        .lines()
        .any(|l| code_part(l).contains("\\newtheorem"));
    let at = preamble_insertion_point(
        text,
        if has_thm {
            &["\\newtheorem"]
        } else {
            &["\\usepackage", "\\RequirePackage"]
        },
    )?;
    let base = env.trim_end_matches('*');
    let title = THEOREM_NAMES.iter().find(|(n, _)| *n == base).map_or_else(
        || {
            let mut c = base.chars();
            c.next()
                .map(|f| f.to_uppercase().chain(c).collect())
                .unwrap_or_default()
        },
        |(_, t)| (*t).to_owned(),
    );
    let ctr = shared.map_or_else(String::new, |s| format!("[{s}]"));
    Some(TextEdit::insert(
        at,
        format!("\\newtheorem{{{env}}}{ctr}{{{title}}}\n"),
    ))
}

macro_rules! pairs { ($($a:literal => $b:literal),* $(,)?) => { &[$(($a, $b)),*] }; }
pub const COMMAND_PACKAGES: &[(&str, &str)] = pairs! {
    "AxiomC" => "bussproofs", "BinaryInfC" => "bussproofs", "UnaryInfC" => "bussproofs", "TrinaryInfC" => "bussproofs",
    "bcancel" => "cancel", "blindtext" => "blindtext", "bm" => "bm", "bra" => "braket", "braket" => "braket",
    "cancel" => "cancel", "captionof" => "caption", "captionsetup" => "caption", "ding" => "pifont", "doublespacing" => "setspace",
    "enquote" => "csquotes", "euro" => "eurosym", "fancyfoot" => "fancyhdr", "fancyhead" => "fancyhdr", "fancyhf" => "fancyhdr",
    "hhline" => "hhline", "hl" => "soul", "ifthenelse" => "ifthen", "includepdf" => "pdfpages", "inferrule" => "mathpartir",
    "ket" => "braket", "lipsum" => "lipsum", "listoftodos" => "todonotes", "marginnote" => "marginnote", "mathbbm" => "bbm",
    "mathds" => "dsfont", "missingfigure" => "todonotes", "multirow" => "multirow", "nameref" => "nameref", "newcolumntype" => "array",
    "onehalfspacing" => "setspace", "setstretch" => "setspace", "sout" => "ulem", "subcaption" => "subcaption", "subcaptionbox" => "subcaption",
    "titleformat" => "titlesec", "titlespacing" => "titlesec", "todo" => "todonotes", "uline" => "ulem", "url" => "url",
    "uwave" => "ulem", "xcancel" => "cancel", "xspace" => "xspace", "xymatrix" => "xy",
};
pub const ENVIRONMENT_PACKAGES: &[(&str, &str)] = pairs! {
    "algorithm" => "algorithm", "appendices" => "appendix", "comment" => "comment", "doublespace" => "setspace",
    "framed" => "framed", "landscape" => "pdflscape", "longtable" => "longtable", "mdframed" => "mdframed",
    "multicols" => "multicol", "multicols*" => "multicol", "onehalfspace" => "setspace", "prooftree" => "bussproofs",
    "spacing" => "setspace", "subfigure" => "subcaption", "subtable" => "subcaption", "tabularx" => "tabularx",
    "wrapfigure" => "wrapfig", "wraptable" => "wrapfig",
};
pub const THEOREM_NAMES: &[(&str, &str)] = pairs! {
    "theorem" => "Theorem", "thm" => "Theorem", "lemma" => "Lemma", "lem" => "Lemma", "proposition" => "Proposition",
    "prop" => "Proposition", "corollary" => "Corollary", "cor" => "Corollary", "definition" => "Definition", "defn" => "Definition",
    "conjecture" => "Conjecture", "claim" => "Claim", "remark" => "Remark", "rem" => "Remark", "example" => "Example",
    "exercise" => "Exercise", "notation" => "Notation", "observation" => "Observation", "question" => "Question", "fact" => "Fact",
};

pub fn replace_command_edits(
    line_text: &str,
    line_start: usize,
    from: &str,
    to: &str,
) -> Vec<TextEdit> {
    let (needle, code) = (format!("\\{from}"), code_part(line_text));
    let mut edits: Vec<_> = code
        .match_indices(&needle)
        .filter(|(at, _)| {
            let whole = !from.bytes().all(|b| b.is_ascii_alphabetic())
                || !code[at + needle.len()..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '@');
            whole
                && code[..*at]
                    .bytes()
                    .rev()
                    .take_while(|&b| b == b'\\')
                    .count()
                    % 2
                    == 0
        })
        .map(|(at, _)| TextEdit {
            range: line_start + at + 1..line_start + at + needle.len(),
            text: to.to_owned(),
        })
        .collect();
    edits.reverse();
    edits
}

pub fn fix_end_edit(
    line_text: &str,
    line_start: usize,
    begin: &str,
    end: &str,
) -> Option<TextEdit> {
    let at = find_env_command(code_part(line_text), "end", end)?;
    Some(TextEdit {
        range: line_start + at.start..line_start + at.end,
        text: begin.to_owned(),
    })
}

fn find_env_command(text: &str, cmd: &str, name: &str) -> Option<Range<usize>> {
    let needle = format!("\\{cmd}");
    text.match_indices(&needle).find_map(|(at, _)| {
        let rest = &text[at + needle.len()..];
        let skipped = rest.len() - rest.trim_start().len();
        let inner = rest.trim_start().strip_prefix('{')?.split_once('}')?.0;
        (inner.trim() == name).then(|| {
            let s = at + needle.len() + skipped + 1 + (inner.len() - inner.trim_start().len());
            s..s + name.len()
        })
    })
}

pub fn rename_environment_edits(
    text: &str,
    from: usize,
    old: &str,
    new: &str,
) -> Option<Vec<TextEdit>> {
    let line_end = text[from..].find('\n').map_or(text.len(), |i| from + i);
    let b = find_env_command(code_part(&text[from..line_end]), "begin", old)?;
    let (begin, mut depth) = (from + b.start..from + b.end, 0usize);
    for (start, line) in lines_with_offsets(&text[begin.end..]) {
        let (code, mut events) = (code_part(line), Vec::new());
        for (cmd, opens) in [("begin", true), ("end", false)] {
            let mut pos = 0;
            while let Some(r) = find_env_command(&code[pos..], cmd, old) {
                events.push((pos + r.start, opens, pos + r.start..pos + r.end));
                pos += r.end;
            }
        }
        events.sort_by_key(|e| e.0);
        for (_, opens, r) in events {
            if opens {
                depth += 1;
            } else if depth == 0 {
                let base = begin.end + start;
                return Some(vec![
                    TextEdit {
                        range: base + r.start..base + r.end,
                        text: new.to_owned(),
                    },
                    TextEdit {
                        range: begin,
                        text: new.to_owned(),
                    },
                ]);
            } else {
                depth -= 1;
            }
        }
    }
    None
}

pub fn begin_document_edit(text: &str, line: u32) -> Option<TextEdit> {
    if begin_document(text).is_some() || !text.contains("\\documentclass") {
        return None;
    }
    Some(TextEdit::insert(
        lines_with_offsets(text)
            .nth(line.checked_sub(1)? as usize)?
            .0,
        "\\begin{document}\n",
    ))
}

pub fn file_argument(
    line_text: &str,
    line_start: usize,
    requested: &str,
) -> Option<(Range<usize>, String)> {
    let (code, wanted, mut pos) = (
        code_part(line_text),
        requested.strip_suffix(".tex").unwrap_or(requested),
        0,
    );
    while let Some(open) = code[pos..].find('{') {
        let start = pos + open + 1;
        let len = code[start..].find('}')?;
        let arg = code[start..start + len].trim();
        if arg.strip_suffix(".tex").unwrap_or(arg) == wanted && !arg.is_empty() {
            let s = line_start + start + (code[start..].len() - code[start..].trim_start().len());
            return Some((s..s + arg.len(), arg.to_owned()));
        }
        pos = start + len + 1;
    }
    None
}

pub fn replacement_name(written: &str, found: &str) -> String {
    let has_ext = std::path::Path::new(written)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.contains('.'));
    if has_ext {
        return found.to_owned();
    }
    match found.rsplit_once('.') {
        Some((stem, _)) if !stem.ends_with('/') && !stem.is_empty() => stem.to_owned(),
        _ => found.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn apply(text: &str, edits: &[TextEdit]) -> String {
        let mut s = text.to_owned();
        lemma_core::apply_all(&mut s, edits);
        s
    }
    #[test]
    fn distances_math_edits_and_explanations() {
        for (a, b, d) in [
            ("lamda", "lambda", 1),
            ("alpah", "alpha", 1),
            ("equivalnce", "equiv", 5),
            ("", "abc", 3),
        ] {
            assert_eq!(edit_distance(a, b), d);
        }
        assert_eq!(
            closest("lamda", ["alpha", "lambda", "Lambda"]),
            Some("lambda")
        );
        assert!(
            closest("equivalnce", ["equiv", "equal"]).is_none() && closest("x", ["x"]).is_none()
        );
        assert_eq!(closest("beign", ["begin", "being"]), Some("begin"));
        macro_rules! chk {
            (u $($c:literal => $w:expr;)*) => { $(assert_eq!(undefined_name($c).as_deref(), $w);)* };
            (m $f:expr; $($l:literal, $c:literal => $w:expr;)*) => { $(assert_eq!(error_point($l, $c).and_then(|p| math_run($l, p, &$f)).map(|r| &$l[r]), $w, "{}", $l);)* };
            (e $($m:literal, $c:expr => $k:ident, $n:literal;)*) => { $(let e = explain($m, $c).unwrap(); assert!(e.kind == E::$k && e.text.contains($n), "{} -> {}", $m, e.text);)* };
        }
        chk! { u
            "is \\equivalnce <HERE> of" => Some("equivalnce"); "Hello \\foo and \\lamda <HERE> ." => Some("lamda");
            "x \\# <HERE> y" => Some("#"); "\\foo{a} <HERE> b" => None;
        }
        let math = |n: &str| ["alpha", "beta", "le", "cdot"].contains(&n);
        chk! { m math;
            "Exactness \\alpha_n follows", "Exactness \\alpha <HERE> _n follows" => Some("\\alpha_n");
            "The value x_1 is positive.", "The value x_ <HERE> 1 is positive." => Some("x_1");
            "so x^2 + y^2 = 1, done", "so x^ <HERE> 2 + y^2 = 1, done" => Some("x^2 + y^2 = 1");
            "see \\emph{x_1} here", "see \\emph{x_ <HERE> 1} here" => Some("x_1");
            "(see f(x)_i).", "(see f(x)_ <HERE> i)." => Some("f(x)_i");
            "where a \\le b_1 holds", "where a \\le b_ <HERE> 1 holds" => Some("a \\le b_1");
            "\\end{proof}", "\\end{proof} <HERE>" => None; "a \\emph{b} c", "a \\emph <HERE> {b} c" => None;
        }
        let doc = "\\documentclass{article}\n\\usepackage{amsmath}\n% \\usepackage{x}\n\\begin{document}\nHi\n";
        assert_eq!(
            apply(doc, &[usepackage_edit(doc, "amssymb").unwrap()]),
            "\\documentclass{article}\n\\usepackage{amsmath}\n\\usepackage{amssymb}\n% \\usepackage{x}\n\\begin{document}\nHi\n"
        );
        assert!(
            usepackage_edit(doc, "amsmath").is_none()
                && loads_package(
                    "\\documentclass{a}\n\\usepackage[x]{b, amssymb}\n",
                    "amssymb"
                )
        );
        let multi = "\\documentclass[\n  a4paper\n]{article}\n\\usepackage[\n  colorlinks, % [ blue\n  linkcolor=blue\n]{hyperref}\n\\begin{document}\n";
        assert!(
            apply(multi, &[usepackage_edit(multi, "bm").unwrap()])
                .contains("]{hyperref}\n\\usepackage{bm}\n\\begin{document}")
        );
        let thm = "\\documentclass{article}\n\\newtheorem{theorem}{Theorem}[\n  section]\n\\begin{document}\n";
        assert!(
            apply(
                thm,
                &[newtheorem_edit(thm, "lemma", Some("theorem")).unwrap()]
            )
            .contains("  section]\n\\newtheorem{lemma}[theorem]{Lemma}\n")
        );
        let mut s = "xxxxxxxxxxHello \\lamda and \\lamdas, \\\\lamda \\lamda.".to_owned();
        let edits = replace_command_edits(&s[10..], 10, "lamda", "lambda");
        lemma_core::apply_all(&mut s, &edits);
        assert_eq!(&s[10..], "Hello \\lambda and \\lamdas, \\\\lamda \\lambda.");
        let fe = "\\end {enumerate} % \\end{enumerate}";
        assert_eq!(
            apply(fe, &[fix_end_edit(fe, 0, "itemize", "enumerate").unwrap()]),
            "\\end {itemize} % \\end{enumerate}"
        );
        let env = "\\begin{equaiton}\nx \\begin{equaiton} y \\end{equaiton}\n\\end{equaiton}\nz";
        assert_eq!(
            apply(
                env,
                &rename_environment_edits(env, 0, "equaiton", "equation").unwrap()
            ),
            "\\begin{equation}\nx \\begin{equaiton} y \\end{equaiton}\n\\end{equation}\nz"
        );
        assert!(
            apply(
                "\\documentclass{a}\nText.\n",
                &[begin_document_edit("\\documentclass{a}\nText.\n", 2).unwrap()]
            )
            .contains("\\begin{document}\nText.")
        );
        assert_eq!(
            file_argument("  \\input{chapters/intor} % x", 100, "chapters/intor.tex"),
            Some((109..123, "chapters/intor".into()))
        );
        assert!(
            replacement_name("a/b", "a/c.tex") == "a/c"
                && replacement_name("f.pdf", "g.pdf") == "g.pdf"
        );
        chk! { e
            "Undefined control sequence.", Some("is \\equivalnce <HERE> of") => UndefinedControlSequence, "\\equivalnce";
            "\\begin{itemize} on input line 3 ended by \\end{enumerate}.", None => MismatchedEnd, "line 3";
            "Paragraph ended before \\text@command was complete.", None => ParagraphEnded, "argument of a command";
            "Package keyval: widht undefined.", None => UnknownKey, "“widht” is not an option";
            "Package pgfkeys: I do not know the key '/tikz/colr'.", None => UnknownKey, "“/tikz/colr”";
            "Package xcolor: Undefined color `redd'.", None => UndefinedColor, "“redd”";
            "TeX capacity exceeded, sorry [input stack size=10000].", None => CapacityExceeded, "calls itself";
            "TeX capacity exceeded, sorry [text input levels=15].", None => CapacityExceeded, "inputs itself";
            "TeX capacity exceeded, sorry [main memory size=5000000].", None => CapacityExceeded, "too large";
            "TeX capacity exceeded, sorry.", None => CapacityExceeded, "limit of memory";
            "Overfull \\vbox (28.45276pt too high) detected at line 7", None => OverfullBox, "too tall";
            "Underfull \\vbox (badness 10000) has occurred while \\output is active", None => UnderfullBox, "A page is spaced too loosely";
        }
        assert_eq!(explain("Something entirely new.", None), None);
    }
}
