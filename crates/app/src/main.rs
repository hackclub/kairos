#![cfg_attr(windows, windows_subsystem = "windows")]
//! The screens over what kairosd records: the small panel a click on the tray icon opens, and the full window. It runs only
//! while one of them is open and only reads, apart from asking kairosd to pause, to delete and move frames, and
//! what is changed in Settings.

mod api;
mod data;
mod draw;
mod frames;
#[cfg(target_os = "macos")]
mod mac;
mod panel;
mod pictures;
mod settings;
mod single;
mod tools;
mod view;
mod window;

use std::process::{Command, ExitCode};
use std::time::{SystemTime, UNIX_EPOCH};

use kairos_core::{paths, update};

slint::include_modules!();

/// Tells kairosd, which started this, to sign in.
const SIGN_IN: u8 = 10;

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// Opens the installed Kairos. After an update this may still be the version before, from a file that is gone.
fn open() {
    let installed = || Some(update::app_exe(&paths::install_dir()?, update::current_target()?)).filter(|p| p.is_file());
    let Some(app) = installed().or_else(|| std::env::current_exe().ok()) else { return };
    if let Ok(mut child) = Command::new(app).spawn() {
        std::thread::spawn(move || child.wait());
    }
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
        what => window::run(what == Some("frames")),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("kairos-app: {e:#}");
            ExitCode::FAILURE
        }
    }
}
