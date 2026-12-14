//! Incremental per-line scanner states and single-pass streaming scanner.
use crate::context;
use crate::lex::{self, Frame, FxBuild, SmallStack, Tables};
use crate::tokens::{Collect, Discard};
use crate::{Context, Lines, ScanConfig, Token};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::{fmt, ops::Range};

static DEFAULT_TABLES: LazyLock<(ScanConfig, Arc<Tables>)> = LazyLock::new(|| {
    let cfg = ScanConfig::default();
    let t = Arc::new(Tables::new(&cfg));
    (cfg, t)
});
fn tables_for(cfg: &ScanConfig) -> Arc<Tables> {
    if cfg == &DEFAULT_TABLES.0 {
        Arc::clone(&DEFAULT_TABLES.1)
    } else {
        Arc::new(Tables::new(cfg))
    }
}

pub struct LineStates(Vec<u32>, Arc<ScanConfig>, Arc<Tables>, Interner);
impl LineStates {
    pub fn new(cfg: Arc<ScanConfig>) -> Self {
        let t = tables_for(&cfg);
        Self(Vec::new(), cfg, t, Interner::new())
    }
    pub fn config(&self) -> &Arc<ScanConfig> {
        &self.1
    }
    pub fn line_count(&self) -> u32 {
        self.0.len() as u32
    }
    pub fn rebuild(&mut self, src: &impl Lines) {
        let n = src.line_count();
        (self.3, self.0) = (Interner::new(), Vec::with_capacity(n as usize));
        let (mut fr, mut st) = (SmallStack::new(), 0u32);
        for i in 0..n {
            self.0.push(st);
            st = self.advance(st, &mut fr, src.line(i).as_bytes());
        }
    }
    pub fn apply_edit(
        &mut self,
        src: &impl Lines,
        first: u32,
        removed: u32,
        added: u32,
    ) -> Range<u32> {
        let (total, old) = (src.line_count(), self.line_count());
        let ok = first < old
            && first
                .checked_add(removed)
                .is_some_and(|e| e <= old && old - removed + added == total);
        if !ok {
            self.rebuild(src);
            return 0..total;
        }
        if self.3.0.len() > 4096 {
            let (mut fresh, mut remap) = (Interner::new(), vec![u32::MAX; self.3.0.len()]);
            for id in &mut self.0 {
                let s = &mut remap[*id as usize];
                if *s == u32::MAX {
                    *s = fresh.intern(self.3.get(*id));
                }
                *id = *s;
            }
            self.3 = fresh;
        }
        let (a, b) = (self.0.get(first as usize).copied(), first + added.max(1));
        let start = a.unwrap_or(0);
        self.0.splice(
            first as usize..first as usize + removed as usize,
            std::iter::repeat_n(start, added as usize),
        );
        if first >= total {
            return first..first;
        }
        self.0[first as usize] = start;
        let (mut fr, mut st, mut line) = (SmallStack::new(), start, first);
        fr.reset(self.3.get(start));
        while line < total {
            st = self.advance(st, &mut fr, src.line(line).as_bytes());
            line += 1;
            if let Some(slot) = self.0.get_mut(line as usize) {
                if line >= b && *slot == st {
                    break;
                }
                *slot = st;
            }
        }
        first..line
    }
    pub fn tokens(&self, line_no: u32, line: &str, out: &mut Vec<Token>) {
        let (mut fr, b) = (self.start_frames(line_no), line.as_bytes());
        lex::scan(&self.2, &mut fr, b, b.len(), Collect::new(out));
    }
    pub fn context_at(&self, line_no: u32, line: &str, byte: u32) -> Context {
        let (mut fr, b) = (self.start_frames(line_no), line.as_bytes());
        let end = (byte as usize).min(b.len());
        let (stop, arg) = lex::scan(&self.2, &mut fr, b, end, Discard);
        context::resolve(&self.2, &fr, stop, arg, &b[..end])
    }
    fn start_frames(&self, line_no: u32) -> SmallStack {
        let mut s = SmallStack::new();
        s.reset(
            self.3
                .get(self.0.get(line_no as usize).copied().unwrap_or(0)),
        );
        s
    }
    fn advance(&mut self, state: u32, fr: &mut SmallStack, line: &[u8]) -> u32 {
        lex::scan(&self.2, fr, line, line.len(), Discard);
        if state == 0 && fr.is_empty() {
            0
        } else if &**fr == self.3.get(state) {
            state
        } else {
            self.3.intern(fr)
        }
    }
}
impl PartialEq for LineStates {
    fn eq(&self, o: &Self) -> bool {
        let eq = |(&x, &y): (&u32, &u32)| self.3.get(x) == o.3.get(y);
        self.1 == o.1 && self.0.len() == o.0.len() && self.0.iter().zip(&o.0).all(eq)
    }
}
impl fmt::Debug for LineStates {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LineStates")
            .field("lines", &self.0.len())
            .field("interned_states", &self.3.0.len())
            .finish_non_exhaustive()
    }
}

pub struct Scanner(Arc<Tables>, SmallStack);
impl Default for Scanner {
    fn default() -> Self {
        Self(Arc::clone(&DEFAULT_TABLES.1), SmallStack::new())
    }
}
impl Scanner {
    pub fn new(cfg: &ScanConfig) -> Self {
        Self(tables_for(cfg), SmallStack::new())
    }
    pub fn reset(&mut self) {
        self.1.reset(&[]);
    }
    pub fn scan_line(&mut self, line: &str, out: &mut Vec<Token>) {
        let b = line.as_bytes();
        lex::scan(&self.0, &mut self.1, b, b.len(), Collect::new(out));
    }
}
impl fmt::Debug for Scanner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Scanner")
            .field("depth", &self.1.len())
            .finish_non_exhaustive()
    }
}

struct Interner(Vec<Box<[Frame]>>, HashMap<Box<[Frame]>, u32, FxBuild>);
impl Interner {
    fn new() -> Self {
        Self(
            vec![Box::default()],
            HashMap::from_iter([(Box::default(), 0)]),
        )
    }
    fn get(&self, id: u32) -> &[Frame] {
        self.0.get(id as usize).map_or(&[], |s| s)
    }
    fn intern(&mut self, frames: &[Frame]) -> u32 {
        if let Some(&id) = self.1.get(frames) {
            return id;
        }
        let (id, b): (u32, Box<[Frame]>) = (self.0.len() as u32, frames.into());
        self.0.push(b.clone());
        self.1.insert(b, id);
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StrLines;
    use lemma_core::LineIndex;
    #[test]
    fn states_interning_and_scanner() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<LineStates>();
        let build = |text: &str| {
            let (index, mut s) = (
                LineIndex::new(text),
                LineStates::new(Arc::new(ScanConfig::default())),
            );
            s.rebuild(&StrLines {
                text,
                index: &index,
            });
            s
        };
        let s = build("a\n\\[\nx\ny\n\\]\nb\n$c\nd$\n");
        assert_eq!((s.line_count(), s.3.0.len()), (9, 3));
        assert_eq!(s.0, [0, 0, 1, 1, 1, 0, 0, 2, 0]);
        assert!(Arc::ptr_eq(&s.2, &DEFAULT_TABLES.1));
        let (text, index) = ("a\nb\n", LineIndex::new("a\nb\n"));
        let (src, mut inc) = (
            StrLines {
                text,
                index: &index,
            },
            LineStates::new(Arc::new(ScanConfig::default())),
        );
        assert_eq!(
            (inc.apply_edit(&src, 0, 1, 1), inc.apply_edit(&src, 1, 5, 1)),
            (0..3, 0..3)
        );
        let doc = "\\section{Title}\n$x +\ny$ \\begin{verbatim}\nfoo\n\\end{verbatim}\nafter\n";
        let (ls, mut sc) = (build(doc), Scanner::default());
        for _ in 0..2 {
            sc.reset();
            for (n, line) in doc.split('\n').enumerate() {
                let (mut exp, mut got) = (Vec::new(), Vec::new());
                ls.tokens(n as u32, line, &mut exp);
                sc.scan_line(line, &mut got);
                assert_eq!(got, exp);
            }
        }
    }
}
