//! Minimal line-preserving in-place TOML editor for `config.toml`.

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ConfigValue<'a> {
    Bool(bool),
    Int(i64),
    Str(&'a str),
    Strings(&'a [String]),
    Ints(&'a [i64]),
}

pub fn set_string(src: &str, sec: &str, key: &str, val: &str) -> Result<String, String> {
    set_value(src, sec, key, ConfigValue::Str(val))
}
pub fn set_value(src: &str, sec: &str, key: &str, val: ConfigValue<'_>) -> Result<String, String> {
    use toml::Value as V;
    let v = match val {
        ConfigValue::Bool(b) => V::Boolean(b),
        ConfigValue::Int(i) => V::Integer(i),
        ConfigValue::Str(s) => V::String(s.into()),
        ConfigValue::Strings(xs) => V::Array(xs.iter().map(|s| V::String(s.clone())).collect()),
        ConfigValue::Ints(xs) => V::Array(xs.iter().map(|&i| V::Integer(i)).collect()),
    };
    edit(src, sec, key, Some(v))
}
pub fn remove_key(src: &str, sec: &str, key: &str) -> Result<String, String> {
    edit(src, sec, key, None)
}

fn edit(src: &str, sec: &str, key: &str, val: Option<toml::Value>) -> Result<String, String> {
    let lines: Vec<&str> = src.lines().collect();
    let (hit, after) = find_key(&lines, sec, key);
    let text = if val.is_none() && hit.is_none() {
        src.to_owned()
    } else {
        let mut out: Vec<String> = lines.iter().map(|&l| l.into()).collect();
        let entry = |v: &toml::Value| format!("{} = {v}", toml_key(key));
        match (&val, hit, after) {
            (None, Some(i), _) => drop(out.remove(i)),
            (Some(v), Some(i), _) => out[i] = entry(v),
            (Some(v), None, Some(i)) => out.insert(i + 1, entry(v)),
            (Some(v), None, None) => {
                if out.last().is_some_and(|l| !l.trim().is_empty()) {
                    out.push(String::new());
                }
                out.extend([format!("[{}]", toml_key(sec)), entry(v)]);
            }
            (None, None, _) => unreachable!(),
        }
        let cr = src.find('\n').is_some_and(|i| src[..i].ends_with('\r'));
        let nl = if cr { "\r\n" } else { "\n" };
        format!("{}{nl}", out.join(nl))
    };
    let table: toml::Table = toml::from_str(&text).map_err(|e| e.to_string())?;
    if table.get(sec).and_then(|s| s.get(key)) == val.as_ref() {
        return Ok(text);
    }
    let (a, b) = if val.is_some() {
        ("set", "in")
    } else {
        ("remove", "from")
    };
    Err(format!("could not {a} {sec}.{key} {b} this file"))
}

fn unquote(s: &str) -> &str {
    let b = s.as_bytes();
    let q = b.len() >= 2 && b[0] == b[b.len() - 1] && matches!(b[0], b'"' | b'\'');
    if q { &s[1..s.len() - 1] } else { s }
}

fn find_key(lines: &[&str], sec: &str, key: &str) -> (Option<usize>, Option<usize>) {
    let (mut in_s, mut found, mut hit, mut after) = (false, false, None, None);
    for (i, &raw) in lines.iter().enumerate() {
        let t = raw.trim_start_matches(|c| i == 0 && c == '\u{feff}').trim();
        let (mut q, mut cut) = (None, t.len());
        for (j, c) in t.char_indices() {
            match (q, c) {
                (None, '#') => {
                    cut = j;
                    break;
                }
                (None, '"' | '\'') => q = Some(c),
                (Some(o), c) if c == o => q = None,
                _ => {}
            }
        }
        let nc = t[..cut].trim();
        let hdr = if nc.starts_with("[[") {
            Some("")
        } else {
            nc.strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .map(|s| unquote(s.trim()))
        };
        if let Some(name) = hdr {
            in_s = name == sec;
            if in_s {
                (found, after) = (true, Some(i));
            }
            continue;
        }
        if !in_s || t.is_empty() || t.starts_with('#') {
            continue;
        }
        after = Some(i);
        if t.split_once('=')
            .is_some_and(|(k, _)| unquote(k.trim()) == key)
        {
            hit = Some(i);
        }
    }
    (hit, found.then_some(after).flatten())
}

fn toml_key(k: &str) -> String {
    let bare = !k.is_empty()
        && k.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    if bare {
        k.into()
    } else {
        toml::Value::String(k.into()).to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ConfigValue as V;

    #[test]
    fn edit_set_remove_bom_crlf_and_errors() {
        macro_rules! chk {
            (ss $($s:expr, $sec:literal, $k:literal, $v:literal => $w:expr;)*) => { $(assert_eq!(set_string($s, $sec, $k, $v).unwrap(), $w);)* };
            (sv $($s:expr, $sec:literal, $k:literal, $v:expr => $w:expr;)*) => { $(assert_eq!(set_value($s, $sec, $k, $v).unwrap(), $w);)* };
            (rm $($s:expr, $sec:literal, $k:literal => $w:expr;)*) => { $(assert_eq!(remove_key($s, $sec, $k).unwrap(), $w);)* };
            (err $($r:expr;)*) => { $(assert!($r.is_err());)* };
        }
        chk! { ss
            "# top\n[editor]\nvim = false # k\n\n[agent]\nnode = \"/old\" # a\nclaude = \"/c\"\n", "agent", "node", "/new" => "# top\n[editor]\nvim = false # k\n\n[agent]\nnode = \"/new\"\nclaude = \"/c\"\n";
            "[agent]\nmodel = \"opus\"\n\n[build]\non_save = false\n", "agent", "claude", "/c" => "[agent]\nmodel = \"opus\"\nclaude = \"/c\"\n\n[build]\non_save = false\n";
            "", "agent", "node", "/n" => "[agent]\nnode = \"/n\"\n";
            "[editor]\nvim = true", "agent", "node", "/n" => "[editor]\nvim = true\n\n[agent]\nnode = \"/n\"\n";
            "[keys]\n\"win.save\" = \"<Control>s\"\n", "keys", "win.save", "" => "[keys]\n\"win.save\" = \"\"\n";
        }
        let o = set_string(
            "[spell]\nnode = \"x\"\n[agent]\n",
            "agent",
            "node",
            "C:\\p \"q\"",
        );
        let t: toml::Table = toml::from_str(&o.unwrap()).unwrap();
        assert!(t["agent"]["node"].as_str() == Some("C:\\p \"q\""));
        assert!(t["spell"]["node"].as_str() == Some("x"));
        let envs = ["tikzcd".to_owned(), "tikz picture".to_owned()];
        let sv = |s: &str, a, b, v| set_value(s, a, b, v).unwrap();
        let o = sv(
            "# p\n[editor]\nvim = true\n",
            "editor",
            "vim",
            V::Bool(false),
        );
        let o = sv(&o, "preview", "delay_ms", V::Int(450));
        let o = sv(&o, "preview", "envs", V::Strings(&envs));
        let c = crate::parse(&sv(&o, "lint", "disabled", V::Ints(&[1, 8]))).unwrap();
        assert!(!c.editor.vim && c.preview.delay_ms == 450 && c.preview.envs == envs);
        assert_eq!(c.lint.disabled, [1, 8]);
        let bom = "\u{feff}[editor]\nvim = true\n";
        let crlf = "# m\r\n[editor]\r\nvim = true\r\n";
        chk! { rm
            "# top\n[editor]\nvim = true\nwrap = false\n", "editor", "vim" => "# top\n[editor]\nwrap = false\n";
            "# top\n[editor]\nwrap = false\n", "editor", "vim" => "# top\n[editor]\nwrap = false\n";
            "", "editor", "vim" => ""; bom, "editor", "vim" => "\u{feff}[editor]\n"; crlf, "editor", "vim" => "# m\r\n[editor]\r\n";
        }
        chk! { sv
            bom, "editor", "vim", V::Bool(false) => "\u{feff}[editor]\nvim = false\n";
            crlf, "editor", "vim", V::Bool(false) => "# m\r\n[editor]\r\nvim = false\r\n";
            crlf, "git", "gutter", V::Bool(false) => "# m\r\n[editor]\r\nvim = true\r\n\r\n[git]\r\ngutter = false\r\n";
        }
        chk! { err
            set_value("[editor]\nmath_envs = [\n\"a\",\n]\n", "editor", "math_envs", V::Strings(&[]));
            set_string("[agent\n", "agent", "node", "/n");
            set_string("agent = { node = \"/x\" }\n", "agent", "node", "/n");
            remove_key("editor = { vim = false }\n", "editor", "vim");
        }
        let p = set_string("[[prompt]]\nname = \"a\"\n", "agent", "node", "/n").unwrap();
        assert!(p.starts_with("[[prompt]]\n"));
    }
}
