//! Build requests, latexmk command lines, build queue, and copy-PDF helper.
use crate::{Engine, log_env, norm, rstex};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

crate::pub_types! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum Compiler { #[default] Auto, Rstex, Latexmk }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct BuildRequest {
        pub root: PathBuf, pub engine: Engine, pub outdir: String, pub mirror_dirs: Vec<PathBuf>,
        pub timeout: Duration, pub compiler: Compiler, pub rstex: PathBuf, pub latexmk: PathBuf,
    }
    #[derive(Debug, Default)]
    pub struct BuildQueue { running: bool, waiting: Option<BuildRequest> }
}

impl BuildRequest {
    pub fn uses_rstex(&self) -> bool {
        self.rstex_program().is_some()
    }
    pub(crate) fn rstex_program(&self) -> Option<PathBuf> {
        if !rstex::supports_engine(self.engine) {
            return None;
        }
        match self.compiler {
            Compiler::Latexmk => None,
            Compiler::Auto => {
                if self.latexmk != Path::new("latexmk") && self.rstex == Path::new("rstex") {
                    return None;
                }
                rstex::resolve_rstex(&self.rstex)
            }
            Compiler::Rstex => {
                Some(rstex::resolve_rstex(&self.rstex).unwrap_or_else(|| self.rstex.clone()))
            }
        }
    }
}

impl BuildQueue {
    pub fn request(&mut self, req: BuildRequest) -> Option<BuildRequest> {
        if self.running {
            self.waiting = Some(req);
            None
        } else {
            self.running = true;
            Some(req)
        }
    }
    pub fn finished(&mut self) -> Option<BuildRequest> {
        let next = self.waiting.take();
        self.running = next.is_some();
        next
    }
    pub fn is_running(&self) -> bool {
        self.running
    }
    pub fn waiting(&self) -> Option<&BuildRequest> {
        self.waiting.as_ref()
    }
    pub fn clear_waiting(&mut self) -> Option<BuildRequest> {
        self.waiting.take()
    }
}

pub const LOG_ENV: [(&str, &str); 3] = [
    ("max_print_line", "10000"),
    ("error_line", "254"),
    ("half_error_line", "238"),
];

pub fn command_line(req: &BuildRequest) -> (Vec<OsString>, Vec<(String, String)>) {
    let mut args: Vec<OsString> = engine_flag(req.engine)
        .into_iter()
        .map(Into::into)
        .collect();
    args.extend(
        "-synctex=1 -interaction=nonstopmode -file-line-error -recorder"
            .split(' ')
            .map(OsString::from),
    );
    args.extend([outdir_arg(req), root_arg(req)]);
    (args, log_env())
}

pub fn clean_command_line(req: &BuildRequest) -> Vec<OsString> {
    let mut args: Vec<OsString> = engine_flag(req.engine)
        .into_iter()
        .map(Into::into)
        .collect();
    if !outdir_is_root_dir(req) {
        args.push("-bibtex-cond1".into());
    }
    args.extend(["-c".into(), outdir_arg(req), root_arg(req)]);
    args
}

pub(crate) fn outdir_is_root_dir(req: &BuildRequest) -> bool {
    let d = req.root.parent().unwrap_or(Path::new(""));
    norm(&d.join(&req.outdir)) == norm(d)
}
fn outdir_arg(req: &BuildRequest) -> OsString {
    let mut s = OsString::from("-outdir=");
    s.push(&req.outdir);
    s
}
pub(crate) fn root_arg(req: &BuildRequest) -> OsString {
    req.root.file_name().map_or_else(
        || req.root.clone().into_os_string(),
        |n| {
            let mut a = OsString::from("./");
            a.push(n);
            a
        },
    )
}
fn engine_flag(engine: Engine) -> Option<&'static str> {
    match engine {
        Engine::PdfLatex => Some("-pdf"),
        Engine::LuaLatex => Some("-lualatex"),
        Engine::XeLatex => Some("-xelatex"),
        Engine::Latexmkrc => None,
    }
}

pub fn copy_pdf_beside_root(pdf: &Path, root: &Path) -> io::Result<Option<PathBuf>> {
    let (pdf, root) = (
        norm(&std::path::absolute(pdf)?),
        norm(&std::path::absolute(root)?),
    );
    let (Some(dir), Some(name)) = (root.parent(), pdf.file_name()) else {
        return Ok(None);
    };
    let copy = dir.join(name);
    if copy == pdf {
        return Ok(None);
    }
    let src = fs::metadata(&pdf)?;
    let modified = src.modified()?;
    if fs::metadata(&copy)
        .is_ok_and(|m| m.len() == src.len() && m.modified().ok() == Some(modified))
    {
        return Ok(None);
    }
    let mut temp = OsString::from(".");
    temp.push(name);
    temp.push(format!(".{}.tmp", std::process::id()));
    let temp = dir.join(temp);
    let written = fs::copy(&pdf, &temp)
        .and_then(|_| File::options().write(true).open(&temp))
        .and_then(|f| f.set_modified(modified))
        .and_then(|()| fs::rename(&temp, &copy));
    if let Err(e) = written {
        let _ = fs::remove_file(&temp);
        return Err(e);
    }
    Ok(Some(copy))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{resolve, test_req, with_tex};
    use std::time::UNIX_EPOCH;

    #[test]
    fn request_queue_paths_and_copy_pdf() {
        for (a, b) in [
            ("/a/./b/../c.tex", "/a/c.tex"),
            ("./main.tex", "main.tex"),
            ("../x/../y", "../y"),
            ("/../a", "/a"),
            ("a/../../b", "../b"),
        ] {
            assert_eq!(norm(Path::new(a)), Path::new(b));
        }
        assert_eq!(
            resolve(Path::new("/p"), Path::new("./c/a.tex")),
            Path::new("/p/c/a.tex")
        );
        assert_eq!(
            resolve(Path::new("/p"), Path::new("/u/x.sty")),
            Path::new("/u/x.sty")
        );
        assert_eq!(with_tex("../main".into()), PathBuf::from("../main.tex"));
        assert_eq!(with_tex("fig.tikz".into()), PathBuf::from("fig.tikz"));

        let strs = |a: Vec<OsString>| {
            a.into_iter()
                .map(|x| x.into_string().unwrap())
                .collect::<Vec<_>>()
        };
        for (eng, flag) in [
            (Engine::PdfLatex, Some("-pdf")),
            (Engine::LuaLatex, Some("-lualatex")),
            (Engine::XeLatex, Some("-xelatex")),
            (Engine::Latexmkrc, None),
        ] {
            let mut r = test_req("/home/u/thesis/main.tex", eng, Compiler::Latexmk);
            let (args, env) = command_line(&r);
            let w: Vec<_> = flag
                .into_iter()
                .chain("-synctex=1 -interaction=nonstopmode -file-line-error -recorder -outdir=.build ./main.tex".split(' '))
                .collect();
            assert!(strs(args) == w && env.len() == 3);
            let cw: Vec<_> = flag
                .into_iter()
                .chain(["-bibtex-cond1", "-c", "-outdir=.build", "./main.tex"])
                .collect();
            assert_eq!(strs(clean_command_line(&r)), cw);
            for od in [".", "./", "", "out/..", "/home/u/thesis"] {
                r.outdir = od.into();
                assert!(!strs(clean_command_line(&r)).contains(&"-bibtex-cond1".to_owned()));
            }
            r.outdir = "../build".into();
            assert!(strs(clean_command_line(&r)).contains(&"-bibtex-cond1".to_owned()));
        }
        let r = test_req(
            "/p/-pdflatex=touch x;true.tex",
            Engine::XeLatex,
            Compiler::Latexmk,
        );
        assert_eq!(
            strs(command_line(&r).0).last().map(String::as_str),
            Some("./-pdflatex=touch x;true.tex")
        );
        assert_eq!(
            strs(clean_command_line(&r)).last().map(String::as_str),
            Some("./-pdflatex=touch x;true.tex")
        );

        let req = |n: &str| test_req(format!("/p/{n}.tex"), Engine::PdfLatex, Compiler::Auto);
        let mut q = BuildQueue::default();
        assert!(
            !q.is_running()
                && q.request(req("a")) == Some(req("a"))
                && q.is_running()
                && q.waiting().is_none()
        );
        assert!(
            q.request(req("b")).is_none()
                && q.request(req("c")).is_none()
                && q.waiting() == Some(&req("c"))
        );
        assert!(
            q.finished() == Some(req("c"))
                && q.is_running()
                && q.finished().is_none()
                && !q.is_running()
        );
        assert!(q.request(req("d")) == Some(req("d")) && q.request(req("e")).is_none());
        assert!(
            q.clear_waiting() == Some(req("e")) && q.finished().is_none() && q.finished().is_none()
        );

        let dir = tempfile::tempdir().unwrap();
        let (root, pdf, copy) = (
            dir.path().join("main.tex"),
            dir.path().join(".build/main.pdf"),
            dir.path().join("main.pdf"),
        );
        fs::write(&root, "\\documentclass{article}").unwrap();
        fs::create_dir(dir.path().join(".build")).unwrap();
        let touch = |p: &Path, s| {
            File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::new(s, 250_000_000))
                .unwrap()
        };
        fs::write(&copy, "%PDF-1.5 old").unwrap();
        fs::write(&pdf, "%PDF-1.5 new").unwrap();
        touch(&pdf, 1_800_000_000);
        assert_eq!(
            copy_pdf_beside_root(&pdf, &root).unwrap(),
            Some(copy.clone())
        );
        assert!(
            fs::read(&copy).unwrap() == b"%PDF-1.5 new"
                && copy_pdf_beside_root(&pdf, &root).unwrap().is_none()
        );
        fs::write(&pdf, "%PDF-1.5 two").unwrap();
        touch(&pdf, 1_800_000_060);
        assert_eq!(
            copy_pdf_beside_root(&pdf, &root).unwrap(),
            Some(copy.clone())
        );
        assert_eq!(
            copy_pdf_beside_root(&dir.path().join("./main.pdf"), &root).unwrap(),
            None
        );
        #[cfg(unix)]
        {
            fs::remove_file(&copy).unwrap();
            std::os::unix::fs::symlink(".build/main.pdf", &copy).unwrap();
            assert_eq!(copy_pdf_beside_root(&pdf, &root).unwrap(), None);
        }
        fs::remove_file(&copy).unwrap();
        fs::create_dir(&copy).unwrap();
        assert!(
            copy_pdf_beside_root(&pdf, &root).is_err()
                && fs::read_dir(dir.path()).unwrap().count() == 3
        );
    }
}
