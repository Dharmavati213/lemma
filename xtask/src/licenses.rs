//! `cargo run -p xtask -- licenses [--target TRIPLE]`: third-party crate licences.

use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Deserialize)]
struct Meta {
    packages: Vec<Pkg>,
    resolve: Resolve,
}
#[derive(Debug, Deserialize)]
struct Pkg {
    id: String,
    name: String,
    version: String,
    license: Option<String>,
    repository: Option<String>,
    manifest_path: PathBuf,
    source: Option<String>,
    license_file: Option<String>,
}
#[derive(Deserialize)]
struct Resolve {
    nodes: Vec<Node>,
}
#[derive(Deserialize)]
struct Node {
    id: String,
    #[serde(default)]
    deps: Vec<Dep>,
}
#[derive(Deserialize)]
struct Dep {
    pkg: String,
    #[serde(default)]
    dep_kinds: Vec<DepKind>,
}
#[derive(Deserialize)]
struct DepKind {
    kind: Option<String>,
}

fn crates_of(meta: &Meta) -> Result<Vec<&Pkg>, String> {
    let pkgs: BTreeMap<&str, &Pkg> = meta.packages.iter().map(|p| (&*p.id, p)).collect();
    let nodes: BTreeMap<&str, &Node> = meta.resolve.nodes.iter().map(|n| (&*n.id, n)).collect();
    let mut q = Vec::new();
    for r in ["lemma-app", "lemma-mcp"] {
        let p = pkgs.values().find(|p| p.name == r && p.source.is_none());
        q.push(&*p.ok_or_else(|| format!("missing {r}"))?.id);
    }
    let mut seen: BTreeSet<&str> = q.iter().copied().collect();
    while let Some(id) = q.pop() {
        for d in &nodes.get(id).ok_or_else(|| format!("no node {id}"))?.deps {
            if d.dep_kinds.iter().any(|k| k.kind.is_none()) && seen.insert(&d.pkg) {
                q.push(&d.pkg);
            }
        }
    }
    let mut out = Vec::new();
    for id in seen {
        let p = *pkgs.get(id).ok_or_else(|| format!("no pkg {id}"))?;
        if p.source.is_some() {
            out.push(p);
        }
    }
    out.sort_by_key(|p| (&p.name, &p.version, &p.license, &p.repository));
    Ok(out)
}

fn norm(text: &str) -> String {
    let b: String = text
        .lines()
        .map(|l| format!("{}\n", l.trim_end()))
        .collect();
    format!("{}\n", b.trim_matches('\n'))
}

fn is_lic(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    "license licence copying copyright notice unlicense"
        .split(' ')
        .any(|p| l.starts_with(p))
}

fn license_files(p: &Pkg) -> Result<Vec<(String, String)>, String> {
    let dir = p.manifest_path.parent().unwrap_or(Path::new(""));
    let rd = std::fs::read_dir(dir).map_err(|e| format!("{} {}: {e}", p.name, p.version))?;
    let mut names = BTreeSet::new();
    for e in rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
    {
        if let Ok(n) = e.file_name().into_string()
            && is_lic(&n)
        {
            names.insert(n);
        }
    }
    if let Some(f) = &p.license_file
        && dir.join(f).is_file()
    {
        names.insert(f.clone());
    }
    let mut out = Vec::new();
    for n in names {
        let b = std::fs::read(dir.join(&n)).map_err(|e| format!("{}: {n}: {e}", p.name))?;
        out.push((n, norm(&String::from_utf8_lossy(&b))));
    }
    Ok(out)
}

fn document(
    crates: &[&Pkg],
    files: impl Fn(&Pkg) -> Result<Vec<(String, String)>, String>,
) -> Result<String, String> {
    let mut texts: Vec<(String, Vec<String>)> = Vec::new();
    let mut idx = BTreeMap::new();
    let mut out = String::from(
        "Lemma's programs contain the Rust crates listed below, each under the licence named\n\
         after it. The texts of their licence files follow the list; a text that several crates\n\
         share is printed once, with all of them named above it.\n\n",
    );
    for p in crates {
        let found = files(p)?;
        let lic = p
            .license
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("see its licence file");
        let _ = write!(out, "{} {} ({lic})", p.name, p.version);
        if let Some(r) = p.repository.as_deref().filter(|s| !s.is_empty()) {
            let _ = write!(out, ", {r}");
        }
        if found.is_empty() {
            out.push_str("; its package has no licence file");
        }
        out.push('\n');
        for (n, text) in found {
            let lbl = format!("{} {} ({n})", p.name, p.version);
            let i = *idx.entry(text.clone()).or_insert_with(|| {
                texts.push((text, Vec::new()));
                texts.len() - 1
            });
            texts[i].1.push(lbl);
        }
    }
    let rule = "=".repeat(78);
    for (text, labels) in &texts {
        let _ = write!(out, "\n{rule}\n{}\n{rule}\n\n{text}", labels.join("\n"));
    }
    Ok(out)
}

pub fn run(root: &Path, target: Option<&str>) -> Result<String, String> {
    let env = |k, d: &str| std::env::var_os(k).unwrap_or_else(|| d.into());
    let host = Command::new(env("RUSTC", "rustc"))
        .arg("-vV")
        .output()
        .ok()
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .find_map(|l| l.strip_prefix("host: ").map(|h| h.trim().to_owned()))
        });
    let mut cmd = Command::new(env("CARGO", "cargo"));
    cmd.current_dir(root)
        .args(["metadata", "--format-version", "1", "--locked"]);
    if let Some(t) = target.or(host.as_deref()) {
        cmd.args(["--filter-platform", t]);
    }
    let out = cmd.output().map_err(|e| format!("cargo metadata: {e}"))?;
    if !out.status.success() {
        let e = String::from_utf8_lossy(&out.stderr);
        return Err(format!("cargo metadata: {}", e.trim()));
    }
    let meta: Meta = serde_json::from_slice(&out.stdout).map_err(|e| format!("meta: {e}"))?;
    let crates = crates_of(&meta)?;
    (!crates.is_empty())
        .then(|| document(&crates, license_files))
        .ok_or("no third-party crates")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_dedups_and_checks_workspace() {
        let j = r#"{"packages":[{"id":"a","name":"lemma-app","version":"1","manifest_path":"/a/Cargo.toml"},{"id":"m","name":"lemma-mcp","version":"1","manifest_path":"/m/Cargo.toml"},{"id":"c","name":"lemma-core","version":"1","manifest_path":"/c/Cargo.toml"},{"id":"u","name":"used","version":"1.0.0","license":"MIT","manifest_path":"/u/Cargo.toml","source":"reg"},{"id":"d","name":"deep","version":"1.0.0","license":"MIT OR Apache-2.0","repository":"https://e.invalid/d","manifest_path":"/d/Cargo.toml","source":"reg"},{"id":"b","name":"bld","version":"1","manifest_path":"/b/Cargo.toml","source":"reg"}],"resolve":{"nodes":[{"id":"a","deps":[{"pkg":"c","dep_kinds":[{"kind":null}]},{"pkg":"b","dep_kinds":[{"kind":"build"}]}]},{"id":"m"},{"id":"c","deps":[{"pkg":"u","dep_kinds":[{"kind":null}]}]},{"id":"u","deps":[{"pkg":"d","dep_kinds":[{"kind":null}]}]},{"id":"d"},{"id":"b"}]}}"#;
        let mut meta: Meta = serde_json::from_str(j).unwrap();
        let crates = crates_of(&meta).unwrap();
        let names: Vec<_> = crates.iter().map(|c| &*c.name).collect();
        assert_eq!(names, ["deep", "used"]);
        let doc = document(&crates, |p| {
            let v = if p.name == "deep" {
                vec![
                    ("L-A".into(), norm("Ap  \r\n")),
                    ("L-M".into(), norm("MIT")),
                ]
            } else {
                vec![("L".into(), norm("\nAp\n"))]
            };
            Ok(v)
        })
        .unwrap();
        assert_eq!(doc.matches("\nAp\n").count(), 1);
        assert!(doc.contains("deep 1.0.0 (L-A)\nused 1.0.0 (L)\n") && doc.ends_with("MIT\n"));
        assert!(
            document(&crates, |_| Ok(vec![]))
                .unwrap()
                .contains("no licence file\n")
        );
        meta.packages.remove(1);
        assert!(crates_of(&meta).unwrap_err().contains("lemma-mcp"));
        assert!(is_lic("LICENSE-MIT") && !is_lic("Cargo.toml"));
        let ws = run(&crate::root(), None).unwrap();
        let has = |p: &str| ws.lines().any(|l| l.starts_with(p));
        assert!(
            has("gtk4 ")
                && has("glib ")
                && has("serde ")
                && !has("lemma-core ")
                && !has("proptest ")
        );
        assert!(ws.contains("Permission is hereby granted, free of charge"));
    }
}
