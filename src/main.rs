//! Windows GUI entry point. The subsystem attribute suppresses the console window.
//!
//! With no arguments this is the existing tray behavior (fatal errors in a
//! message box). With arguments it is the agent CLI: no mutex, no DPI
//! awareness, no message boxes — `cli::dispatch` owns console attach and
//! JSON output (§8.2).

#![windows_subsystem = "windows"]

use std::ffi::OsString;
use std::process::ExitCode;

/// Launch the tray app (no args) or dispatch the CLI (any args).
fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().collect();
    if args.len() == 1 {
        match jiggler::run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                jiggler::platform::show_error(
                    "Jiggler",
                    &format!("Jiggler could not start:\n{error}"),
                );
                ExitCode::from(1)
            }
        }
    } else {
        jiggler::cli::dispatch(args)
    }
}
