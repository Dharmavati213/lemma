//! `--mem-report`: process memory from `/proc/self/smaps_rollup`.

use std::io::{self, Write};

const ROLLUP: &str = "/proc/self/smaps_rollup";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemReport {
    pub rss_kb: u64,
    pub pss_kb: u64,
    pub anon_kb: u64,
}

impl MemReport {
    pub fn read() -> io::Result<Self> {
        let text = std::fs::read_to_string(ROLLUP)?;
        let err = || io::Error::new(io::ErrorKind::InvalidData, "no Rss/Pss in smaps_rollup");
        Self::parse(&text).ok_or_else(err)
    }

    pub fn parse(text: &str) -> Option<Self> {
        let (mut rss, mut pss, mut anon) = (None, None, None);
        let num = |s: &str| s.split_whitespace().next()?.parse::<u64>().ok();
        for l in text.lines() {
            if let Some(r) = l.strip_prefix("Rss:") {
                rss = rss.or_else(|| num(r));
            } else if let Some(r) = l.strip_prefix("Pss:") {
                pss = pss.or_else(|| num(r));
            } else if let Some(r) = l.strip_prefix("Anonymous:") {
                anon = anon.or_else(|| num(r));
            }
        }
        Some(Self {
            rss_kb: rss?,
            pss_kb: pss?,
            anon_kb: anon.unwrap_or(0),
        })
    }

    pub fn format(&self, label: &str) -> String {
        let (r, p, a) = (self.rss_kb, self.pss_kb, self.anon_kb);
        format!("[mem] {label}\nRss:       {r:>8} kB\nPss:       {p:>8} kB\nAnonymous: {a:>8} kB\n")
    }
}

pub fn print_report(label: &str) {
    match MemReport::read() {
        Ok(r) => {
            let mut out = io::stdout().lock();
            let _ = out
                .write_all(r.format(label).as_bytes())
                .and_then(|()| out.flush());
        }
        Err(e) => tracing::error!("--mem-report: cannot read {ROLLUP}: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format_rollup() {
        let s = "55-7f ---p 0 0:0 0 [rollup]\nRss: 98500 kB\nPss: 45012 kB\nAnonymous: 23000 kB\n";
        let exp = MemReport {
            rss_kb: 98500,
            pss_kb: 45012,
            anon_kb: 23000,
        };
        assert_eq!(MemReport::parse(s), Some(exp));
        assert_eq!(MemReport::parse("Pss: 1 kB\n"), None);
        assert_eq!(
            MemReport::parse("Rss: 1 kB\nPss: 2 kB\n").unwrap().anon_kb,
            0
        );
        let text = exp.format("idle");
        let rss = text.lines().find(|l| l.starts_with("Rss:")).unwrap();
        assert!(text.starts_with("[mem] idle\n"));
        assert_eq!(
            rss.split_whitespace().collect::<Vec<_>>(),
            ["Rss:", "98500", "kB"]
        );
        assert_eq!(MemReport::parse(&text), Some(exp));
        #[cfg(target_os = "linux")]
        assert!({
            let r = MemReport::read().unwrap();
            r.rss_kb > 0 && r.pss_kb > 0
        });
    }
}
