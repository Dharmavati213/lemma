//! The `lemma` binary: process-wide set-up, then [`lemma_app::app::run`].
#![cfg_attr(windows, windows_subsystem = "windows")]

use lemma_app::cli::{Options, Parsed, USAGE};
use std::process::ExitCode;

macro_rules! run_all { ($($s:tt)*) => { $($s)* }; }

fn main() -> ExitCode {
    let started = std::time::Instant::now();
    lemma_app::heap::tune();
    #[cfg(target_os = "macos")]
    lemma_app::macos::prepare_environment();
    #[cfg(windows)]
    lemma_app::windows::prepare_environment();
    run_all! {
        let filter = tracing_subscriber::EnvFilter::try_from_env("LEMMA_LOG").unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
        tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).init();
        glib::log_set_writer_func(|level, fields| {
            let get = |k| fields.iter().find(|f| f.key() == k).and_then(glib::LogField::value_str);
            let (dom, msg) = (get("GLIB_DOMAIN"), get("MESSAGE").unwrap_or_default());
            if (dom == Some("libenchant") && msg.contains("Error loading plugin")) || (cfg!(windows) && dom == Some("GLib-GIO") && msg.contains("session dbus binary not found")) { return glib::LogWriterOutput::Handled; }
            glib::log_writer_default(level, fields)
        });
        match Options::parse(std::env::args_os().skip(1)) {
            Ok(Parsed::Run(opts)) => lemma_app::app::run(opts, started),
            Ok(Parsed::Help) => { print!("{USAGE}"); ExitCode::SUCCESS }
            Ok(Parsed::Version) => { println!("lemma {}", env!("CARGO_PKG_VERSION")); ExitCode::SUCCESS }
            Err(e) => { eprintln!("lemma: {e}\n\n{USAGE}"); ExitCode::from(2) }
        }
    }
}
