//! The build pipeline: root-document and engine detection, the rsT (`rstex`) and `latexmk`
//! runners, the build queue, `.log`/`.blg` parsing, `chktex` linting, and error explanations.
//!
//! Everything here is GUI-free. [`Build::wait`] blocks, so the app runs each build on its own
//! thread and sends the [`BuildOutcome`] back to the main thread.

mod blg;
pub mod chktex;
mod detect;
pub mod explain;
mod paths;
mod pdf_copy;
pub mod preamble;
mod process;
mod queue;
mod request;
pub mod rstex;
mod runaway;
mod texlog;

pub use blg::parse_blg;
pub use detect::{
    Engine, RootGuess, RootSource, detect_engine, detect_engine_from_source, detect_root,
};
pub use pdf_copy::copy_pdf_beside_root;
pub use process::{Build, BuildOutcome, BuildStatus, Canceller, PdfStamp};
pub use queue::BuildQueue;
pub use request::{BuildRequest, Compiler, LOG_ENV, clean_command_line, command_line};
pub use rstex::{command_line as rstex_command_line, resolve_rstex};
pub use runaway::{locate_runaway, locate_runaways};
pub use texlog::{LogReport, parse_log};
