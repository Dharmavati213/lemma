//! Generated completion tables (`packages.zst`) and lazy per-package zstd decoding.

use crate::generated::PACKED_BYTES;
use crate::{CmdEntry, EnvEntry, Mode};
use lemma_syntax::ArgKind;
use std::collections::HashMap;
use std::io::Read as _;
use std::sync::{LazyLock, RwLock};

pub(crate) const FLAG_UNUSUAL: u8 = 1;
pub(crate) const FLAG_TEXT_LEANING: u8 = 2;
pub(crate) type Common = (i32, u32);
pub(crate) const NO_COMMON: Common = (0, u32::MAX);
pub(crate) type Packed = (&'static str, u32, u32, &'static [&'static str]);

#[derive(Clone, Debug)]
pub(crate) struct GenCmd(pub CmdEntry, pub &'static str, pub u8, pub Common);
#[derive(Clone, Debug)]
pub(crate) struct GenEnv(pub EnvEntry, pub Mode, pub u8, pub Common);
#[derive(Debug)]
pub(crate) struct Package(
    pub &'static str,
    pub &'static [&'static str],
    pub &'static [GenCmd],
    pub &'static [GenEnv],
    pub &'static [(&'static str, ArgKind)],
);
pub(crate) struct Meta(
    usize,
    pub(crate) Vec<Packed>,
    Vec<(&'static str, char)>,
    [Vec<(&'static str, Common)>; 2],
    pub(crate) [Vec<&'static str>; 3],
);

pub(crate) static META: LazyLock<Meta> = LazyLock::new(|| decode_meta().expect("packed meta"));
static DECODED: LazyLock<RwLock<HashMap<&'static str, &'static Package>>> =
    LazyLock::new(Default::default);

fn leak<T>(v: Vec<T>) -> &'static [T] {
    Box::leak(v.into_boxed_slice())
}

fn decompress_leak(frame: &[u8]) -> Option<&'static str> {
    let mut buf = Vec::new();
    ruzstd::decoding::StreamingDecoder::new(frame)
        .ok()?
        .read_to_end(&mut buf)
        .ok()?;
    Some(Box::leak(String::from_utf8(buf).ok()?.into_boxed_str()))
}

fn split<const N: usize>(s: &'static str, sep: char) -> Option<[&'static str; N]> {
    let (mut it, mut out) = (s.split(sep), [""; N]);
    for slot in &mut out {
        *slot = it.next()?;
    }
    it.next().is_none().then_some(out)
}

fn decode_meta() -> Option<Meta> {
    let data_offset = 4 + u32::from_le_bytes(PACKED_BYTES.get(..4)?.try_into().ok()?) as usize;
    let raw = decompress_leak(PACKED_BYTES.get(4..data_offset)?)?;
    let [dir_s, gly_s, cc_s, ce_s, pkg_s, cls_s, tk_s] = split(raw, '\u{1d}')?;
    let (mut packed, mut glyphs) = (Vec::new(), Vec::new());
    for r in dir_s.split_terminator('\u{1e}') {
        let [name, at, len, inc] = split(r, '\u{1f}')?;
        let incs = if inc.is_empty() {
            &[][..]
        } else {
            leak(inc.split(',').collect())
        };
        packed.push((name, at.parse().ok()?, len.parse().ok()?, incs));
    }
    for r in gly_s.split_terminator('\u{1e}') {
        let [cmd, g] = split(r, '\u{1f}')?;
        glyphs.push((cmd, g.chars().next()?));
    }
    let mut common = [Vec::new(), Vec::new()];
    for (i, sec) in [cc_s, ce_s].into_iter().enumerate() {
        for r in sec.split_terminator('\u{1e}') {
            let [k, b, rk] = split(r, '\u{1f}')?;
            common[i].push((k, (b.parse().ok()?, rk.parse().ok()?)));
        }
    }
    let names = [pkg_s, cls_s, tk_s].map(|x| x.split_terminator('\u{1e}').collect());
    Some(Meta(data_offset, packed, glyphs, common, names))
}

fn decode_pkg(p: &Packed, frame: &[u8]) -> Option<Package> {
    let [cmds_s, envs_s, args_s] = split(decompress_leak(frame)?, '\u{1d}')?;
    let (pkg, mut cmds, mut envs, mut args) = (p.0, Vec::new(), Vec::new(), Vec::new());
    let fl = |s: &str| u8::from(s.contains('u')) | (u8::from(s.contains('t')) << 1);
    let mode = |m| match m {
        "M" => Some(Mode::MathOnly),
        "T" => Some(Mode::TextOnly),
        "A" => Some(Mode::Any),
        _ => None,
    };
    for r in cmds_s.split_terminator('\u{1e}') {
        let [name, snippet, m, g, sig, f] = split(r, '\u{1f}')?;
        let (mode, glyph) = (mode(m)?, g.chars().next());
        let e = CmdEntry {
            name,
            snippet,
            mode,
            package: pkg,
            glyph,
        };
        cmds.push(GenCmd(e, sig, fl(f), common(false, name)));
    }
    for r in envs_s.split_terminator('\u{1e}') {
        let [name, body, math, m, f] = split(r, '\u{1f}')?;
        let e = EnvEntry {
            name,
            body,
            math: math == "1",
            package: pkg,
        };
        envs.push(GenEnv(e, mode(m)?, fl(f), common(true, name)));
    }
    for r in args_s.split_terminator('\u{1e}') {
        let [cmd, k] = split(r, '\u{1f}')?;
        let kind = match k {
            "R" => ArgKind::Ref,
            "C" => ArgKind::Cite,
            "L" => ArgKind::Label,
            "F" => ArgKind::File,
            "P" => ArgKind::Package,
            _ => return None,
        };
        args.push((cmd, kind));
    }
    Some(Package(pkg, p.3, leak(cmds), leak(envs), leak(args)))
}

pub(crate) fn package(name: &str) -> Option<&'static Package> {
    if let Some(&p) = DECODED.read().unwrap_or_else(|e| e.into_inner()).get(name) {
        return Some(p);
    }
    let m = &*META;
    let p = &m.1[m.1.binary_search_by(|x| x.0.cmp(name)).ok()?];
    let at = m.0 + p.1 as usize;
    let pkg = decode_pkg(p, PACKED_BYTES.get(at..at + p.2 as usize)?)?;
    let mut map = DECODED.write().unwrap_or_else(|e| e.into_inner());
    Some(*map.entry(p.0).or_insert_with(|| Box::leak(Box::new(pkg))))
}

pub(crate) fn common(is_env: bool, k: &str) -> Common {
    let t = &META.3[usize::from(is_env)];
    t.binary_search_by(|(x, _)| (*x).cmp(k))
        .map_or(NO_COMMON, |i| t[i].1)
}

pub(crate) fn package_label(name: &str) -> &str {
    match name {
        "latex-document" | "latex-dev" => "LaTeX",
        "amstext" | "amsopn" | "amsbsy" => "amsmath",
        "amsfonts" => "amssymb",
        "tikzlibrarycd" => "tikz-cd",
        _ => name.strip_prefix("class-").unwrap_or(name),
    }
}

/// The Unicode glyph for math code (`\alpha` → α, `\mathbb{Z}` → ℤ, `\mathbb Z` → ℤ).
pub fn glyph_for(code: &str) -> Option<char> {
    let mut s = code.trim();
    while let Some(inner) = s
        .strip_prefix("\\ensuremath")
        .map_or(s, str::trim_start)
        .strip_prefix('{')
        .and_then(|r| r.strip_suffix('}'))
    {
        let mut d = 0i32;
        if inner.bytes().all(|b| {
            d += i32::from(b == b'{') - i32::from(b == b'}');
            d >= 0
        }) && d == 0
        {
            s = inner.trim();
        } else {
            break;
        }
    }
    s = s.strip_prefix("\\ensuremath").map_or(s, str::trim_start);
    let norm = s.strip_prefix('\\').and_then(|r| {
        let n = r.bytes().take_while(u8::is_ascii_alphabetic).count();
        let (cmd, arg) = (n > 0 && n < r.len()).then(|| r.split_at(n))?;
        let a = arg.trim();
        let a = a
            .strip_prefix('{')
            .and_then(|x| x.strip_suffix('}'))
            .map_or(a, str::trim);
        let ch = a
            .chars()
            .next()
            .filter(|c| a.len() == 1 && c.is_ascii_alphanumeric())?;
        Some(format!("\\{cmd}{{{ch}}}"))
    });
    let key = norm.as_deref().unwrap_or(s);
    META.2
        .binary_search_by(|(k, _)| (*k).cmp(key))
        .ok()
        .map(|i| META.2[i].1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_sorted_cached_and_glyphs() {
        let m = &*META;
        assert!(m.1.windows(2).all(|w| w[0].0 < w[1].0));
        assert!(m.2.windows(2).all(|w| w[0].0 < w[1].0));
        assert!(m.3[0].windows(2).all(|w| w[0].0 < w[1].0));
        assert!(m.3[1].windows(2).all(|w| w[0].0 < w[1].0));
        assert!(!PACKED_BYTES.is_empty() && PACKED_BYTES.len() <= (3 << 20));
        assert!(package("no-such-package").is_none());
        let a = package("siunitx").unwrap();
        assert!(std::ptr::eq(a, package("siunitx").unwrap()));
        assert_eq!(
            a.2.iter().find(|c| c.0.name == "SI").unwrap().0.mode,
            Mode::Any
        );
        for p in &m.1 {
            let d = package(p.0).unwrap();
            assert!(d.2.windows(2).all(|w| w[0].0.name < w[1].0.name));
            assert!(d.3.windows(2).all(|w| w[0].0.name < w[1].0.name));
            assert!(d.4.windows(2).all(|w| w[0].0 < w[1].0));
        }
        assert_eq!(package_label("latex-dev"), "LaTeX");
        assert_eq!(
            (package_label("amsopn"), package_label("class-amsart")),
            ("amsmath", "amsart")
        );
        assert_eq!(
            (common(false, "frac"), common(true, "align").0),
            ((4, 0), 4)
        );
        assert!(
            common(false, "frown") == NO_COMMON
                && common(false, "mathbb").1 < common(false, "sum").1
        );
        for (i, w) in [
            (r"\alpha", Some('α')),
            (r"\mathbb{Z}", Some('ℤ')),
            (r"\mathbb Z", Some('ℤ')),
            (r"{\mathbb{ Z }}", Some('ℤ')),
            (r"\ensuremath{\mathbb{N}}", Some('ℕ')),
            (r"\mathcal{O}", Some('𝒪')),
            (r"\to", Some('→')),
            (r"\operatorname{Hom}", None),
            (r"\mathbb{ZZ}", None),
            (r"{\alpha}{\beta}", None),
            (r"\hat", None),
            ("", None),
        ] {
            assert_eq!(glyph_for(i), w, "{i}");
        }
    }
}
