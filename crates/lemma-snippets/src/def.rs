//! The `[[snippet]]` table of `snippets.toml`.
use serde::Deserialize;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Cond {
    #[default]
    Any,
    Math,
    Text,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnippetDef {
    pub trigger: String,
    pub body: String,
    #[serde(default)]
    pub auto: bool,
    #[serde(default)]
    pub context: Cond,
    #[serde(default = "yes")]
    pub word_trig: bool,
    #[serde(default)]
    pub line_begin: bool,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub if_undefined: Option<String>,
}
fn yes() -> bool {
    true
}
impl SnippetDef {
    pub fn required_macro(&self) -> Option<&str> {
        let n = self
            .if_undefined
            .as_ref()
            .and(self.body.strip_prefix('\\'))?;
        (!n.is_empty() && n.bytes().all(|b| b.is_ascii_alphabetic())).then_some(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn required_macro_and_serde() {
        let d: SnippetDef = toml::from_str("trigger='a'\nbody='b'").unwrap();
        assert!(!d.auto && d.word_trig && !d.line_begin && d.context == Cond::Any);
        let mk = |b: &str, a: Option<&str>| SnippetDef {
            body: b.into(),
            if_undefined: a.map(Into::into),
            ..d.clone()
        };
        assert_eq!(
            (
                mk(r"\N", Some("x")).required_macro(),
                mk(r"\N", None).required_macro()
            ),
            (Some("N"), None)
        );
        for b in [r"\frac{$1}", r"\N ", "N", r"\", r"\,", r"\N1"] {
            assert_eq!(mk(b, Some("x")).required_macro(), None);
        }
        assert_eq!(
            toml::from_str::<SnippetDef>("trigger='a'\nbody='b'\ncontext='math'")
                .unwrap()
                .context,
            Cond::Math
        );
        assert!(toml::from_str::<SnippetDef>("trigger='a'\nbody='b'\ncontext='Math'").is_err());
        assert!(toml::from_str::<SnippetDef>("trigger='a'\nbody='b'\nwordtrig=false").is_err());
    }
}
