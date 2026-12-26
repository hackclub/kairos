#![cfg_attr(windows, windows_subsystem = "windows")]
//! The screens over what kairosd records: the small panel a click on the tray icon opens, and the full window. It runs only
//! while one of them is open and only reads, apart from asking kairosd to pause and
//! what is changed in Settings.

mod api;
mod data;
mod draw;
mod panel;
mod settings;
mod single;
mod tools;
mod view;
mod window;

use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

slint::include_modules!();

/// Tells kairosd, which started this, to sign in.
const SIGN_IN: u8 = 10;

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let done = match args.first().map(String::as_str) {
        Some("--version") => {
            println!("kairos-app {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        // Whether windows can open here at all. On Linux that takes libraries a desktop may not have. They always can on
        // macOS, where trying would put Kairos in the Dock, and whoever opened it just then would get nothing.
        Some("check") => if cfg!(target_os = "macos") { Ok(()) } else { panel::select_backend() },
        Some("panel") => match panel::run(&args[1..]) {
            Ok(panel::Left::ToSignIn) => return ExitCode::from(SIGN_IN),
            Ok(panel::Left::Closed) => Ok(()),
            Err(e) => Err(e),
        },
        _ => window::run(),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("kairos-app: {e:#}");
            ExitCode::FAILURE
        }
    }
}
