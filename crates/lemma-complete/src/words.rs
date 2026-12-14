//! [`WordList`]: dictionary words and the words/commands seen in the project.

use lemma_syntax::{Scanner, Token, TokenKind};
use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

/// Dictionary words for completion, plus words and control words from project sources.
#[derive(Debug, Default)]
pub struct WordList {
    base: Option<Arc<WordList>>,
    words: Vec<Box<str>>,
    /// Indices into `words` sorted by ASCII-lowercase fold, for O(log N) prefix narrowing.
    by_fold: OnceLock<Vec<u32>>,
    commands: HashSet<Box<str>>,
}

impl Clone for WordList {
    fn clone(&self) -> Self {
        let (base, words, commands) =
            (self.base.clone(), self.words.clone(), self.commands.clone());
        Self {
            base,
            words,
            by_fold: OnceLock::new(),
            commands,
        }
    }
}

fn fold_cmp(a: &[u8], b: &[u8]) -> Ordering {
    a.iter()
        .map(u8::to_ascii_lowercase)
        .cmp(b.iter().map(u8::to_ascii_lowercase))
}

fn build_fold(words: &[Box<str>]) -> Vec<u32> {
    let mut idx: Vec<u32> = (0..words.len() as u32).collect();
    idx.sort_unstable_by(|&a, &b| {
        fold_cmp(words[a as usize].as_bytes(), words[b as usize].as_bytes()).then(a.cmp(&b))
    });
    idx
}

impl WordList {
    fn finish<T: AsRef<str>>(mut self, texts: impl IntoIterator<Item = T>) -> Self {
        self.add_project_texts(texts);
        if !self.words.is_empty() {
            let _ = self.by_fold.set(build_fold(&self.words));
        }
        self
    }

    pub fn from_text(texts: &[&str]) -> Self {
        let (mut seen, mut words, mut srcs) = (HashSet::new(), Vec::new(), Vec::new());
        for &text in texts {
            if text.contains(['\\', '$']) {
                srcs.push(text);
                continue;
            }
            for e in text
                .lines()
                .map(str::trim)
                .filter(|e| !e.is_empty() && !e.starts_with('#'))
            {
                if e.chars().count() <= 64 && e.split_whitespace().count() <= 4 && seen.insert(e) {
                    words.push(Box::from(e));
                }
            }
        }
        words.sort_unstable();
        Self {
            words,
            ..Self::default()
        }
        .finish(srcs)
    }

    pub fn from_project(texts: &[&str]) -> Self {
        Self::default().finish(texts)
    }
    pub fn with_project_texts<T: AsRef<str>>(
        base: Arc<WordList>,
        texts: impl IntoIterator<Item = T>,
    ) -> Self {
        Self {
            base: Some(base),
            ..Self::default()
        }
        .finish(texts)
    }
    pub fn add_project_text(&mut self, text: &str) {
        self.add_project_texts([text]);
    }

    pub fn add_project_texts<T: AsRef<str>>(&mut self, texts: impl IntoIterator<Item = T>) {
        let (base, own) = (self.base.as_deref(), &self.words);
        let (mut found, mut sc, mut toks) = (
            HashSet::<Box<str>>::new(),
            Scanner::default(),
            Vec::<Token>::new(),
        );
        let mut on_w = |w: &str| {
            let ok = !found.contains(w)
                && own.binary_search_by(|x| x.as_ref().cmp(w)).is_err()
                && !base.is_some_and(|b| b.contains_word(w));
            if ok {
                found.insert(Box::from(w));
            }
        };
        for text in texts {
            sc.reset();
            for raw in text.as_ref().split('\n') {
                let line = raw.strip_suffix('\r').unwrap_or(raw);
                toks.clear();
                sc.scan_line(line, &mut toks);
                for t in &toks {
                    let Some(s) = line.get(t.start as usize..t.end as usize) else {
                        continue;
                    };
                    match t.kind {
                        TokenKind::Text => collect_words(s, &mut on_w),
                        TokenKind::Command | TokenKind::MathCommand | TokenKind::Sectioning => {
                            let nm = s.strip_prefix('\\').unwrap_or("");
                            let n = nm.bytes().take_while(u8::is_ascii_alphabetic).count();
                            if n > 0 && !self.commands.contains(&nm[..n]) {
                                self.commands.insert(Box::from(&nm[..n]));
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        if !found.is_empty() {
            self.words.extend(found);
            self.words.sort();
            self.by_fold = OnceLock::new();
        }
    }

    pub fn words(&self) -> &[Box<str>] {
        &self.words
    }
    pub fn contains_word(&self, word: &str) -> bool {
        self.words
            .binary_search_by(|w| w.as_ref().cmp(word))
            .is_ok()
            || self.base.as_deref().is_some_and(|b| b.contains_word(word))
    }
    pub fn len(&self) -> usize {
        self.words.len() + self.base.as_deref().map_or(0, Self::len)
    }
    pub fn is_empty(&self) -> bool {
        self.words.is_empty() && self.base.as_deref().is_none_or(Self::is_empty)
    }
    pub(crate) fn uses_command(&self, name: &str) -> bool {
        (!self.commands.is_empty() && self.commands.contains(name))
            || self.base.as_deref().is_some_and(|b| b.uses_command(name))
    }

    pub fn for_each_word_slice<'a>(&'a self, mut f: impl FnMut(&'a [Box<str>])) {
        fn visit<'a>(w: &'a WordList, f: &mut impl FnMut(&'a [Box<str>])) {
            w.base.iter().for_each(|b| visit(b, f));
            if !w.words.is_empty() {
                f(&w.words);
            }
        }
        visit(self, &mut f);
    }

    /// Visits prefix candidates: O(log N) binary-search range for ASCII, scan fallback otherwise.
    pub(crate) fn for_each_prefix_match<'a>(&'a self, prefix: &str, mut f: impl FnMut(&'a str)) {
        fn visit<'a>(w: &'a WordList, low: &[u8], f: &mut impl FnMut(&'a str)) {
            w.base.iter().for_each(|b| visit(b, low, f));
            if w.words.is_empty() {
                return;
            }
            let idx = w.by_fold.get_or_init(|| build_fold(&w.words));
            let lo =
                idx.partition_point(|&i| fold_cmp(w.words[i as usize].as_bytes(), low).is_lt());
            let len = idx[lo..].partition_point(|&i| {
                let wb = w.words[i as usize].as_bytes();
                wb.len() >= low.len() && wb[..low.len()].eq_ignore_ascii_case(low)
            });
            idx[lo..lo + len]
                .iter()
                .for_each(|&i| f(&w.words[i as usize]));
        }
        if !prefix.is_ascii() {
            return self.for_each_word_slice(|list| list.iter().for_each(|w| f(w)));
        }
        let (mut buf, owned) = ([0u8; 64], Vec::new());
        let mut owned = owned;
        let low: &[u8] = if prefix.len() <= 64 {
            buf.iter_mut()
                .zip(prefix.bytes())
                .for_each(|(d, s)| *d = s.to_ascii_lowercase());
            &buf[..prefix.len()]
        } else {
            owned.extend(prefix.bytes().map(|b| b.to_ascii_lowercase()));
            &owned
        };
        visit(self, low, &mut f);
    }
}

fn collect_words<'a>(text: &'a str, out: &mut impl FnMut(&'a str)) {
    let (mut start, mut letters, mut end) = (None, 0usize, 0usize);
    let mut cs = text
        .char_indices()
        .chain(std::iter::once((text.len(), ' ')))
        .peekable();
    while let Some((i, c)) = cs.next() {
        if c.is_alphabetic() {
            if start.is_none() {
                (start, letters) = (Some(i), 0);
            }
            (letters, end) = (letters + 1, i + c.len_utf8());
        } else if matches!(c, '-' | '\'' | '’')
            && start.is_some()
            && end == i
            && cs.peek().is_some_and(|(_, n)| n.is_alphabetic())
        {
            continue;
        } else if let Some(s) = start.take()
            && (4..=48).contains(&letters)
        {
            out(&text[s..end]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn dictionary_project_layered_and_prefix_narrowing() {
        let w = WordList::from_text(&[
            "abelian\nBarr-Beck\n\nMac Lane\n",
            "abelian\n# c\nétale\n",
            "a phrase far too long to be a word-list entry\n",
        ]);
        let got: Vec<&str> = w.words().iter().map(AsRef::as_ref).collect();
        assert_eq!(got, ["Barr-Beck", "Mac Lane", "abelian", "étale"]);
        let mut hits = Vec::new();
        w.for_each_prefix_match("bar", |s| hits.push(s));
        w.for_each_prefix_match("MA", |s| hits.push(s));
        assert_eq!(hits, ["Barr-Beck", "Mac Lane"]);
        let src = "\\section{Quasi-coherent sheaves}\\label{sec:q}\nGrothendieck's theorem on étale $\\mathrm{Spec}\\, gives$ % comment\n\\begin{verbatim}\nverbatimword\n\\end{verbatim}\nThe Hom.\n";
        let p = WordList::from_project(&[src]);
        assert!(
            "Quasi-coherent sheaves Grothendieck's theorem étale"
                .split(' ')
                .all(|k| p.contains_word(k))
        );
        assert!(
            "Spec gives comment verbatimword The Hom section"
                .split(' ')
                .all(|k| !p.contains_word(k))
        );
        assert!(p.uses_command("section") && p.uses_command("mathrm") && !p.uses_command("frac"));
        let mut sp = BTreeSet::new();
        collect_words("well-known -dash- it's word. co--op longword'", &mut |s| {
            _ = sp.insert(s)
        });
        assert_eq!(
            sp.into_iter().collect::<Vec<_>>(),
            ["dash", "longword", "well-known", "word"]
        );
        let base = Arc::new(WordList::from_text(&[
            "abelian\nsheaves\nZorn\n",
            "\\usepackage{amsmath}\n",
        ]));
        let ts = [
            "\\section{Sheaves}\nAbelian sheaves and stacks.\n",
            "Zorn's lemma: \\cite{z} bounds.\n",
        ];
        let (mut seq, mut batch) = ((*base).clone(), (*base).clone());
        ts.iter().for_each(|t| seq.add_project_text(t));
        batch.add_project_texts(ts);
        assert_eq!(batch.words(), seq.words());
        let layered = WordList::with_project_texts(Arc::clone(&base), ts);
        assert_eq!(layered.len(), batch.len());
        assert!(!layered.words().iter().any(|w| base.contains_word(w)));
        assert!(WordList::with_project_texts(Arc::new(WordList::default()), [""; 0]).is_empty());
        assert!(
            layered.contains_word("Zorn")
                && layered.contains_word("stacks")
                && layered.uses_command("cite")
        );
    }
}
