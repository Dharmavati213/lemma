//! `.aux` parsing for label numbers.
use crate::lex::is_letter;
use crate::structure::args::{at, delim, strip_outer_braces};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuxInfo {
    pub labels: BTreeMap<String, (String, String)>,
}
pub fn parse_aux(text: &str) -> AuxInfo {
    let (b, mut labels) = (text.as_bytes(), BTreeMap::new());
    for p in memchr::memmem::find_iter(b, b"\\newlabel") {
        if !is_letter(at(b, p + 9))
            && let Some((nr, e)) = delim(b, p + 9, b'{')
            && let name = text[nr].trim()
            && !name.is_empty()
            && !name.ends_with("@cref")
            && let Some((data, _)) = delim(b, e, b'{')
            && let Some((num, e)) = delim(b, data.start, b'{')
        {
            let pg = delim(b, e, b'{').filter(|(r, _)| r.end < data.end);
            let n = strip_outer_braces(text[num].trim()).trim();
            labels.insert(
                name.into(),
                (n.into(), pg.map_or("", |(r, _)| text[r].trim()).into()),
            );
        }
    }
    AuxInfo { labels }
}
pub fn aux_inputs(text: &str) -> Vec<String> {
    let b = text.as_bytes();
    memchr::memmem::find_iter(b, b"\\@input")
        .filter_map(|p| delim(b, p + 7, b'{').map(|(r, _)| text[r].trim()))
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}
