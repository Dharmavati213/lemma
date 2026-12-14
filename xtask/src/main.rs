//! Lemma's data generation tasks (`gen-completion [--check]`, `licenses [--target T]`).

mod cwl;
mod generate;
mod licenses;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::{env, fs};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map_or_else(|| ".".into(), Path::to_path_buf)
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let r = root();
    let res = match a.as_slice() {
        ["gen-completion"] | ["gen-completion", "--check"] => gen_completion(&r, a.len() == 2),
        ["licenses"] | ["licenses", "--target", _] => licenses::run(&r, a.get(2).copied())
            .and_then(|t| {
                std::io::stdout()
                    .write_all(t.as_bytes())
                    .map_err(|e| format!("{e}"))
            }),
        _ => {
            eprintln!("usage: xtask gen-completion [--check] | licenses [--target T]");
            return ExitCode::from(2);
        }
    };
    if let Err(e) = res {
        eprintln!("{e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn gen_completion(root: &Path, check: bool) -> Result<(), String> {
    let (rust, packed) = generate::generate(root).map_err(|e| format!("gen-completion: {e}"))?;
    for (rel, b) in [
        (generate::OUTPUT, rust.as_bytes()),
        (generate::PACKED_OUTPUT, &packed),
    ] {
        let p = root.join(rel);
        if fs::read(&p).unwrap_or_default() == b {
            println!("gen-completion: {rel} is up to date");
        } else if check {
            return Err(format!("gen-completion: {rel} is out of date"));
        } else {
            fs::write(&p, b).map_err(|e| format!("gen-completion: {}: {e}", p.display()))?;
            println!("gen-completion: wrote {rel} ({} bytes)", b.len());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_files_are_up_to_date_and_deterministic() {
        let r = root();
        let a = generate::generate(&r).expect("inputs");
        assert_eq!(fs::read(r.join(generate::OUTPUT)).unwrap(), a.0.as_bytes());
        assert_eq!(fs::read(r.join(generate::PACKED_OUTPUT)).unwrap(), a.1);
        assert_eq!(a, generate::generate(&r).expect("inputs"));
    }
}
