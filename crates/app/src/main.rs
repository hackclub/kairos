#![cfg_attr(windows, windows_subsystem = "windows")]
//! The screens over what kairosd records: the small panel a click on the tray icon opens, and the full window. It runs only
//! while one of them is open and only reads, apart from asking kairosd to pause.

mod api;
mod data;
mod draw;
mod panel;
mod single;
mod tools;
mod view;
mod window;

use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

slint::include_modules!();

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
        Some("panel") => panel::run(panel::Anchor::parse(&args[1..])),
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
