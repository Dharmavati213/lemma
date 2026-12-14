//! Agent quick-action prompt templates (`data/prompts.default.toml` + user `prompts.toml`).

use serde::{Deserialize, Serialize};
use std::collections::HashSet;

const DEFAULTS_TOML: &str = include_str!("../../../data/prompts.default.toml");

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PromptContext {
    #[default]
    Selection,
    Diagnostic,
    File,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptTemplate {
    pub name: String,
    #[serde(default)]
    pub key: Option<String>,
    pub prompt: String,
    #[serde(default)]
    pub needs_selection: bool,
    #[serde(default)]
    pub context: PromptContext,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PromptVars<'a> {
    pub selection: &'a str,
    pub file: &'a str,
    pub line: Option<u32>,
    pub diagnostic: &'a str,
}

impl PromptTemplate {
    pub fn slug(&self) -> String {
        slug(&self.name)
    }
    pub fn fill(&self, v: &PromptVars<'_>) -> String {
        let ln = v.line.map_or_else(|| "?".into(), |l| l.to_string());
        let ps = [
            ("{selection}", v.selection),
            ("{file}", v.file),
            ("{line}", &ln),
            ("{diagnostic}", v.diagnostic),
        ];
        let (mut out, mut rest) = (
            String::with_capacity(self.prompt.len() + v.selection.len()),
            self.prompt.as_str(),
        );
        while let Some(i) = rest.find('{') {
            out.push_str(&rest[..i]);
            let t = &rest[i..];
            let (val, n) = ps
                .into_iter()
                .find(|(k, _)| t.starts_with(k))
                .map_or(("{", 1), |(k, x)| (x, k.len()));
            out.push_str(val);
            rest = &t[n..];
        }
        out + rest
    }
}

fn slug(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.truncate(out.trim_end_matches('-').len());
    out
}

pub fn parse_prompts(src: &str) -> Result<Vec<PromptTemplate>, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct File {
        #[serde(default, rename = "prompt")]
        prompts: Vec<PromptTemplate>,
    }
    let file: File = toml::from_str(src).map_err(|e| e.to_string())?;
    let mut seen = HashSet::new();
    for t in &file.prompts {
        if t.name.trim().is_empty() {
            return Err("a prompt has an empty name".into());
        }
        if !seen.insert(t.name.to_lowercase()) {
            return Err(format!("the prompt name {:?} is used twice", t.name));
        }
    }
    Ok(file.prompts)
}

pub fn default_prompts() -> Vec<PromptTemplate> {
    parse_prompts(DEFAULTS_TOML).expect("data/prompts.default.toml is valid")
}

pub fn merge_prompts(
    mut defs: Vec<PromptTemplate>,
    user: Vec<PromptTemplate>,
) -> Vec<PromptTemplate> {
    for t in user {
        let low = t.name.to_lowercase();
        match defs.iter_mut().find(|d| d.name.to_lowercase() == low) {
            Some(slot) => *slot = t,
            None => defs.push(t),
        }
    }
    defs.retain(|t| !t.prompt.trim().is_empty());
    defs
}

pub fn find_prompt<'a>(ts: &'a [PromptTemplate], q: &str) -> Option<&'a PromptTemplate> {
    let q = q.trim();
    let (low, want) = (q.to_lowercase(), slug(q));
    ts.iter()
        .find(|t| t.name.to_lowercase() == low)
        .or_else(|| (!want.is_empty()).then(|| ts.iter().find(|t| t.slug() == want))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_fill_merge_lookup_errors_and_round_trip() {
        let d = default_prompts();
        let want = "Fix this error|Explain|Proofread|Make this proof more detailed|Convert to align|Translate to English";
        assert!(d.iter().map(|t| &*t.name).eq(want.split('|')));
        assert!(d[0].context == PromptContext::Diagnostic && !d[0].needs_selection);
        assert!(
            d[1..]
                .iter()
                .all(|t| t.context == PromptContext::Selection && t.needs_selection)
        );
        assert!(d[1..].iter().all(|t| t.prompt.contains("{selection}")));
        assert!(
            d.iter()
                .all(|t| t.name == "Explain" || t.prompt.contains("mcp__lemma__edit"))
        );
        assert!(d[1].prompt.contains("Do not edit") && d[2].prompt.contains("keep every formula"));
        let mut t = d[0].clone();
        let v = PromptVars {
            selection: "a {file} \\begin{align}",
            file: "ch/1.tex",
            line: Some(12),
            diagnostic: "Undef",
        };
        t.prompt = "{diagnostic} {file}:{line} {selection} {x} {".into();
        let exp = "Undef ch/1.tex:12 a {file} \\begin{align} {x} {";
        assert_eq!(t.fill(&v), exp);
        t.prompt = "line {line}".into();
        assert_eq!(t.fill(&PromptVars::default()), "line ?");
        t.prompt = "{{line}}".into();
        assert_eq!(t.fill(&v), "{12}");
        assert!(parse_prompts("").unwrap().is_empty());
        let bads = "[[prompt]]\nname = \"x\"|[[prompt]]\nname = \"x\"\nprompt = \"p\"\ncolor = 1|[[prompt]]\nname = \"X\"\nprompt = \"p\"\n[[prompt]]\nname = \"x\"\nprompt = \"q\"|[[prompt]]\nname = \" \"\nprompt = \"p\"|[[prompt]]\nname = \"x\"\nprompt = \"p\"\ncontext = \"page\"";
        assert!(bads.split('|').all(|s| parse_prompts(s).is_err()));
        let u = parse_prompts("[[prompt]]\nname = \"proofread\"\nprompt = \"Mine: {selection}\"\nkey = \"<Control>p\"\n[[prompt]]\nname = \"Explain\"\nprompt = \"\"\n[[prompt]]\nname = \"Shorten\"\nprompt = \"Shorten {selection}\"\nneeds_selection = true\n").unwrap();
        let m = merge_prompts(d.clone(), u);
        let mw = "Fix this error|proofread|Make this proof more detailed|Convert to align|Translate to English|Shorten";
        assert!(m.iter().map(|t| &*t.name).eq(mw.split('|')));
        assert_eq!(m[1].key.as_deref(), Some("<Control>p"));
        assert!(d[0].slug() == "fix-this-error" && slug("  Ünïcode -- name! ") == "ünïcode-name");
        let qs = "proofread=Proofread|PROOFREAD=Proofread|fix this error=Fix this error|convert-to-align=Convert to align|Convert to   align!=Convert to align";
        let f = |q| find_prompt(&d, q).unwrap().name.as_str();
        assert!(
            qs.split('|')
                .filter_map(|p| p.split_once('='))
                .all(|(q, e)| f(q) == e)
        );
        assert!(find_prompt(&d, "nope").is_none() && find_prompt(&d, " -- ").is_none());
        #[derive(Serialize)]
        struct Out<'a> {
            prompt: &'a [PromptTemplate],
        }
        let rt = toml::to_string(&Out { prompt: &d }).unwrap();
        assert_eq!(parse_prompts(&rt).unwrap(), d);
    }
}
