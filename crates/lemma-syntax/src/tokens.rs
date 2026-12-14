//! Token kinds produced per line for highlighting and spell-check exclusion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TokenKind {
    Text,
    Command,
    Sectioning,
    Begin,
    End,
    EnvName,
    Brace,
    Bracket,
    Special,
    MathDelim,
    Math,
    MathCommand,
    Comment,
    Verbatim,
    LabelArg,
    RefArg,
    CiteArg,
    FileArg,
    PackageArg,
    KeyArg,
}
impl TokenKind {
    pub fn no_spell(self) -> bool {
        self != TokenKind::Text
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token {
    pub start: u32,
    pub end: u32,
    pub kind: TokenKind,
}
pub(crate) trait Sink {
    const WANTS_TOKENS: bool;
    fn token(&mut self, start: usize, end: usize, kind: TokenKind);
}
pub(crate) struct Discard;
impl Sink for Discard {
    const WANTS_TOKENS: bool = false;
    #[inline]
    fn token(&mut self, _: usize, _: usize, _: TokenKind) {}
}
pub(crate) struct Collect<'a>(pub(crate) &'a mut Vec<Token>, usize);
impl<'a> Collect<'a> {
    pub(crate) fn new(out: &'a mut Vec<Token>) -> Self {
        let first = out.len();
        Self(out, first)
    }
}
impl Sink for Collect<'_> {
    const WANTS_TOKENS: bool = true;
    fn token(&mut self, start: usize, end: usize, kind: TokenKind) {
        let (start, end) = (start as u32, end as u32);
        if self.0.len() > self.1
            && let Some(last) = self.0.last_mut()
            && last.kind == kind
            && last.end == start
        {
            last.end = end;
        } else {
            self.0.push(Token { start, end, kind });
        }
    }
}
