//! kairos-app, the windows over what kairosd records. It is its own program, so nothing that goes wrong in a window stops
//! the tracking, and nothing of it runs while no window is open.

use std::path::PathBuf;
use std::process::{Command, Stdio};

use crate::diag::diag;

pub fn path() -> Option<PathBuf> {
    let name = if cfg!(windows) { "kairos-app.exe" } else { "kairos-app" };
    Some(std::env::current_exe().ok()?.with_file_name(name)).filter(|p| p.is_file())
}

/// The panel, next to the icon at `[x, y, width, height]` in physical pixels.
pub fn panel(at: [i32; 4]) {
    start(std::iter::once("panel".to_string()).chain(at.iter().map(i32::to_string)));
}

pub fn window() {
    start(std::iter::empty());
}

fn start(args: impl Iterator<Item = String>) {
    let Some(app) = path() else { return };
    let mut cmd = Command::new(app);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(target_os = "linux")]
    cmd.envs(crate::platform::display_env());
    match cmd.spawn() {
        // Waiting keeps the closed app from lingering as a zombie.
        Ok(mut child) => {
            std::thread::spawn(move || match child.wait() {
                Ok(s) if !s.success() => diag!("kairosd: kairos-app exited with {s}"),
                Ok(_) => {}
                Err(e) => diag!("kairosd: waiting for kairos-app: {e}"),
            });
        }
        Err(e) => diag!("kairosd: could not start kairos-app: {e}"),
    }
}
