//! Hand-written command-line parser (GApplication never sees the arguments).

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const USAGE: &str = "\
Usage: lemma [[+LINE] FILE[:LINE[:COLUMN]]]... [OPTIONS]

FILE is a document or a project directory (`.` for the current one); a document that does
not exist yet is a new one. Without it, Lemma reopens the project and file it had open last.
The first FILE decides the project (its directory, or the directory itself); only the first
can be a directory. The others open in tabs after it, and the first document is shown. +LINE
before a FILE, or :LINE after it, puts the cursor on that line (:LINE:COLUMN, on that
character), counted from 1.

Options:
  --snapshot PNG          render the window to PNG once the first frame is drawn
  --quit-after-ms N       quit N milliseconds after start (after the snapshot, if any)
  --mem-report            print /proc/self/smaps_rollup (Rss, Pss) before any snapshot
  --demo NAME             run a scripted demo: review, pdf, agent, completion, outline,
                          hover-ref, math-preview, pdf-search, palette, search, prefs,
                          pairs or templates
  --apply-as-agent JSON   apply the edits in JSON as if an agent made them
  --build                 build the document (as F5 does) and wait for the result
  --sidebar PAGE          show a sidebar page at the end: files, outline, references,
                          changes, problems or search
  --restore-session       restore the project's session (without FILE, reopen the last
                          one) in a scripted run too
  --agent-scenario JSON   run lemma-fake-agent with this scenario instead of Claude
                          (the binary is found next to lemma or through LEMMA_FAKE_AGENT)
  -h, --help              show this help
  -V, --version           show the version
";

macro_rules! defs { ($($it:item)*) => { $($it)* }; }
macro_rules! str_enum {
    ($vis:vis enum $ty:ident { $($var:ident => $name:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        $vis enum $ty { $($var),+ }
        impl $ty {
            #[allow(dead_code)] const ALL: &'static [Self] = &[$(Self::$var),+];
            fn from_name(s: &str) -> Option<Self> { match s { $($name => Some(Self::$var),)+ _ => None } }
            pub fn name(self) -> &'static str { match self { $(Self::$var => $name),+ } }
        }
    };
}

str_enum! { pub enum Demo {
    Review => "review", Pdf => "pdf", Agent => "agent", Completion => "completion", Outline => "outline",
    HoverRef => "hover-ref", MathPreview => "math-preview", PdfSearch => "pdf-search", Palette => "palette",
    Search => "search", Prefs => "prefs", Pairs => "pairs", Templates => "templates",
} }

str_enum! { pub enum SidebarPage {
    Files => "files", Outline => "outline", References => "references",
    Changes => "changes", Problems => "problems", Search => "search",
} }

defs! {
    #[derive(Clone, Debug, Default, PartialEq, Eq)] pub struct FileArg { pub path: PathBuf, pub line: Option<u32>, pub column: Option<u32> }
    #[derive(Clone, Debug, Default, PartialEq, Eq)] pub struct Options {
        pub files: Vec<FileArg>, pub snapshot: Option<PathBuf>, pub quit_after: Option<Duration>, pub mem_report: bool,
        pub demo: Option<Demo>, pub apply_as_agent: Option<PathBuf>, pub build: bool, pub sidebar: Option<SidebarPage>,
        pub agent_scenario: Option<PathBuf>, pub restore_session: bool,
    }
    #[derive(Clone, Debug, PartialEq, Eq)] pub enum Parsed { Run(Options), Help, Version }
    #[derive(Clone, Debug, PartialEq, Eq)] pub enum CliError {
        UnknownOption(String), MissingValue(&'static str), BadValue { option: &'static str, value: String },
        LineWithoutFile(String), DirectoryNotFirst(String), NoSuchDirectory(String),
    }

    impl FileArg { pub fn new(path: impl Into<PathBuf>) -> Self { Self { path: path.into(), line: None, column: None } } }

    impl Options {
        pub fn first_file(&self) -> Option<&Path> { self.files.first().map(|f| f.path.as_path()) }
        pub fn is_scripted(&self) -> bool { self.snapshot.is_some() || self.quit_after.is_some() || self.mem_report || self.demo.is_some() || self.apply_as_agent.is_some() || self.build || self.sidebar.is_some() }
        pub fn quits_by_itself(&self) -> bool { self.quit_after.is_some() }

        pub fn parse<I: IntoIterator<Item = OsString>>(args: I) -> Result<Parsed, CliError> {
            let (mut opts, mut args, mut only_files, mut line) = (Options::default(), args.into_iter(), false, None::<(u32, String)>);
            while let Some(arg) = args.next() {
                let text = arg.to_str();
                if only_files || !text.is_some_and(|t| t.starts_with('-') && t != "-") {
                    if !only_files && let Some(n) = text.and_then(|t| t.strip_prefix('+')).and_then(parse_positive_u32) {
                        line = Some((n, arg.to_string_lossy().into_owned()));
                        continue;
                    }
                    let mut file = file_arg(arg);
                    if let Some((n, _)) = line.take() { (file.line, file.column) = (Some(n), None); }
                    let sep = file.path.as_os_str().as_encoded_bytes().last().is_some_and(|b| std::path::is_separator(char::from(*b)));
                    if sep && !file.path.is_dir() { return Err(CliError::NoSuchDirectory(file.path.to_string_lossy().into_owned())); }
                    if !opts.files.is_empty() && file.path.is_dir() { return Err(CliError::DirectoryNotFirst(file.path.to_string_lossy().into_owned())); }
                    opts.files.push(file);
                    continue;
                }
                let text = text.unwrap_or_default();
                let (name, inline) = match text.split_once('=') { Some((n, v)) if n.starts_with("--") => (n, Some(OsString::from(v))), _ => (text, None) };
                let mut val = |opt: &'static str| inline.clone().or_else(|| args.next()).ok_or(CliError::MissingValue(opt));
                match name {
                    "--" => only_files = true,
                    "-h" | "--help" => return Ok(Parsed::Help),
                    "-V" | "--version" => return Ok(Parsed::Version),
                    "--snapshot" => opts.snapshot = Some(val("--snapshot")?.into()),
                    "--apply-as-agent" => opts.apply_as_agent = Some(val("--apply-as-agent")?.into()),
                    "--agent-scenario" => opts.agent_scenario = Some(val("--agent-scenario")?.into()),
                    "--quit-after-ms" => opts.quit_after = Some(Duration::from_millis(parse_val("--quit-after-ms", &val("--quit-after-ms")?, |s| s.parse().ok())?)),
                    "--demo" => opts.demo = Some(parse_val("--demo", &val("--demo")?, Demo::from_name)?),
                    "--sidebar" => opts.sidebar = Some(parse_val("--sidebar", &val("--sidebar")?, SidebarPage::from_name)?),
                    "--mem-report" if inline.is_none() => opts.mem_report = true,
                    "--build" if inline.is_none() => opts.build = true,
                    "--restore-session" if inline.is_none() => opts.restore_session = true,
                    _ => return Err(CliError::UnknownOption(text.into())),
                }
            }
            if let Some((_, text)) = line { return Err(CliError::LineWithoutFile(text)); }
            Ok(Parsed::Run(opts))
        }
    }

    fn parse_val<T>(option: &'static str, v: &OsString, f: impl FnOnce(&str) -> Option<T>) -> Result<T, CliError> {
        v.to_str().and_then(f).ok_or_else(|| CliError::BadValue { option, value: v.to_string_lossy().into_owned() })
    }

    pub(crate) fn parse_positive_u32(s: &str) -> Option<u32> {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse::<u32>().unwrap_or(u32::MAX).max(1))
    }

    fn file_arg(arg: OsString) -> FileArg {
        let place = arg.to_str().filter(|_| !Path::new(&arg).exists()).and_then(|text| {
            let (rest, last) = text.rsplit_once(':')?;
            let last = parse_positive_u32(last)?;
            if let Some((p, l)) = rest.rsplit_once(':') && let Some(l) = parse_positive_u32(l) && !p.is_empty() { return Some((p, l, Some(last))); }
            (!rest.is_empty()).then_some((rest, last, None))
        });
        match place { Some((p, l, c)) => FileArg { path: p.into(), line: Some(l), column: c }, None => FileArg::new(arg) }
    }

    impl fmt::Display for CliError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::UnknownOption(o) => write!(f, "unknown option {o}"),
                Self::MissingValue(o) => write!(f, "{o} needs a value"),
                Self::BadValue { option, value } => write!(f, "invalid value {value:?} for {option}"),
                Self::LineWithoutFile(a) => write!(f, "{a} must come before a FILE"),
                Self::DirectoryNotFirst(a) => write!(f, "only the first FILE can be a directory (the project): {a}"),
                Self::NoSuchDirectory(a) => write!(f, "{a}: no such directory"),
            }
        }
    }

    impl std::error::Error for CliError {}
}

#[cfg(test)]
mod tests {
    use super::*;
    macro_rules! run_all { ($($s:tt)*) => { $($s)* }; }

    fn parse(args: &[&str]) -> Result<Parsed, CliError> {
        Options::parse(args.iter().map(OsString::from))
    }
    fn run(args: &[&str]) -> Options {
        match parse(args) {
            Ok(Parsed::Run(o)) => o,
            other => panic!("{args:?} -> {other:?}"),
        }
    }

    #[test]
    fn cli_parsing() {
        run_all! {
            let o = run(&[]);
            assert_eq!(o, Options::default());
            assert!(!o.is_scripted() && !o.quits_by_itself() && o.first_file().is_none());
            let sc = run(&["--sidebar", "changes"]);
            assert!(sc.is_scripted() && !sc.quits_by_itself());
            let args: Vec<&str> = "main.tex --snapshot out.png --quit-after-ms 1500 --mem-report --demo pdf --apply-as-agent edits.json --build --sidebar problems --agent-scenario basic.json --restore-session".split_whitespace().collect();
            let o = run(&args);
            assert_eq!((&o.files[..], o.snapshot.as_deref(), o.quit_after, o.demo, o.sidebar), (&[FileArg::new("main.tex")][..], Some(Path::new("out.png")), Some(Duration::from_millis(1500)), Some(Demo::Pdf), Some(SidebarPage::Problems)));
            assert!(o.mem_report && o.build && o.restore_session && o.is_scripted() && o.quits_by_itself());
            let o = run(&["--quit-after-ms=10", "--snapshot=a b.png", "x.tex"]);
            assert_eq!((o.quit_after, o.snapshot, o.files), (Some(Duration::from_millis(10)), Some("a b.png".into()), vec![FileArg::new("x.tex")]));
            assert_eq!(run(&["b.tex", "a.tex", "--build", "c.tex"]).first_file(), Some(Path::new("b.tex")));
            assert_eq!((run(&["--", "-odd.tex"]).files, run(&["-"]).files), (vec![FileArg::new("-odd.tex")], vec![FileArg::new("-")]));
            let at = |p: &str, l, c| FileArg { path: p.into(), line: Some(l), column: c };
            for (a, want) in [(&["+12", "a.tex"][..], at("a.tex", 12, None)), (&["+1", "+7", "--build", "a.tex"], at("a.tex", 7, None)), (&["+0", "a.tex"], at("a.tex", 1, None)), (&["+99999999999", "a.tex"], at("a.tex", u32::MAX, None)), (&["+5", "a.tex:7:2"], at("a.tex", 5, None)), (&["missing.tex:12:5"], at("missing.tex", 12, Some(5))), (&["dir/a:b.tex:3"], at("dir/a:b.tex", 3, None))] { assert_eq!(run(a).files, [want], "{a:?}"); };
            for name in ["+notes.tex", "a.tex:", "a.tex:x", "a.tex:1x", ":12", "a.tex:-3", "a.tex:+3"] { assert_eq!(run(&["--", name]).files, [FileArg::new(name)]); };
            assert!(!run(&["--agent-scenario=t/b.json", "m.tex"]).is_scripted() && !run(&["m.tex", "--restore-session"]).is_scripted());
            for &d in Demo::ALL { assert_eq!(run(&["--demo", d.name()]).demo, Some(d)); assert!(USAGE.contains(d.name())); };
            use crate::window::{PAGE_CHANGES, PAGE_FILES, PAGE_OUTLINE, PAGE_PROBLEMS, PAGE_SEARCH};
            for (p, exp) in [(SidebarPage::Files, PAGE_FILES), (SidebarPage::Outline, PAGE_OUTLINE), (SidebarPage::Changes, PAGE_CHANGES), (SidebarPage::Problems, PAGE_PROBLEMS), (SidebarPage::Search, PAGE_SEARCH)] { assert_eq!((p.name(), run(&["--sidebar", p.name()]).sidebar), (exp, Some(p))); };
            assert_eq!((parse(&["--help"]), parse(&["-V"])), (Ok(Parsed::Help), Ok(Parsed::Version)));
            assert!(USAGE.lines().all(|l| l.chars().count() <= 92));
            let bad = |option, v: &str| CliError::BadValue { option, value: v.into() };
            for (a, e) in [(&["--frobnicate"][..], CliError::UnknownOption("--frobnicate".into())), (&["--snapshot"], CliError::MissingValue("--snapshot")), (&["--quit-after-ms", "soon"], bad("--quit-after-ms", "soon")), (&["--demo", "all"], bad("--demo", "all")), (&["--sidebar", "agent"], bad("--sidebar", "agent")), (&["--restore-session=yes"], CliError::UnknownOption("--restore-session=yes".into())), (&["a.tex", "+5"], CliError::LineWithoutFile("+5".into()))] { assert_eq!(parse(a), Err(e), "{a:?}"); };
            assert!(parse(&["--quit-after-ms", "-5"]).is_err() && CliError::MissingValue("--demo").to_string() == "--demo needs a value");
        }
    }

    #[cfg(unix)]
    #[test]
    fn files_on_disk() {
        run_all! {
            let dir = crate::fsutil::private_temp_dir("lemma-cli-").unwrap();
            std::fs::create_dir_all(dir.join("sub")).unwrap();
            let (odd, main, sub) = (dir.join("notes.tex:12"), dir.join("main.tex"), dir.join("sub"));
            std::fs::write(&odd, "x\n").unwrap();
            let (odd, main, sub) = (odd.to_str().unwrap(), main.to_str().unwrap(), sub.to_str().unwrap());
            assert_eq!(run(&[odd]).files, [FileArg::new(odd)]);
            assert_eq!(run(&[sub, main]).first_file(), Some(Path::new(sub)));
            assert_eq!(parse(&[main, sub]), Err(CliError::DirectoryNotFirst(sub.into())));
            assert_eq!(run(&[&format!("{sub}/")]).files, [FileArg::new(format!("{sub}/"))]);
            let missing = format!("{}/newdir/", dir.display());
            assert_eq!(parse(&[&missing]), Err(CliError::NoSuchDirectory(missing)));
            std::fs::write(main, "x\n").unwrap();
            assert!(matches!(parse(&[&format!("{main}/")]), Err(CliError::NoSuchDirectory(_))));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
