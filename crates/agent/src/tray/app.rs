//! kairos-app, the windows over what kairosd records. It is its own program, so nothing that goes wrong in a window stops
//! the tracking, and nothing of it runs while no window is open.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use kairos_core::update;

use super::menu::Action;
use super::Controller;
use crate::diag::diag;

/// The panel exits with this when "Sign in" was clicked in it.
const SIGN_IN: i32 = 10;

/// One that fails this soon never showed anything.
const AT_ONCE: Duration = Duration::from_secs(3);

/// An app that didn't start is tried again this much later: the desktop may not have been ready.
const AGAIN: Duration = Duration::from_secs(600);

#[derive(Clone, Copy, PartialEq)]
enum Tried {
    Now,
    Works,
    Failed(Instant),
}

/// How the kairos-app written at that time did here.
static TRIED: Mutex<Option<(SystemTime, Tried)>> = Mutex::new(None);

fn path() -> Option<PathBuf> {
    let me = std::env::current_exe().ok()?;
    // Next to kairosd, also on macOS while developing. Installed there, it is in its bundle.
    let beside = me.with_file_name(if cfg!(windows) { "kairos-app.exe" } else { "kairos-app" });
    [beside, update::app_exe(me.parent()?, update::current_target()?)].into_iter().find(|p| p.is_file())
}

fn written(app: &Path) -> Option<SystemTime> {
    app.metadata().and_then(|m| m.modified()).ok()
}

/// Whether there is a kairos-app that starts. The tray keeps its menu on the icon until then.
pub fn works() -> bool {
    let Some((app, at)) = path().and_then(|p| Some((p.clone(), written(&p)?))) else { return false };
    let mut tried = TRIED.lock().unwrap_or_else(|e| e.into_inner());
    match tried.filter(|t| t.0 == at) {
        Some((_, Tried::Works)) => return true,
        Some((_, Tried::Now)) => return false,
        Some((_, Tried::Failed(when))) if when.elapsed() < AGAIN => return false,
        _ => *tried = Some((at, Tried::Now)),
    }
    drop(tried);
    // On its own thread: the first start of a new program can wait on a virus scan.
    std::thread::spawn(move || {
        let ran = command(&app).arg("check").status();
        if !matches!(&ran, Ok(s) if s.success()) {
            diag!("kairosd: kairos-app doesn't run here: {ran:?}");
        }
        settle(at, ran.is_ok_and(|s| s.success()));
    });
    false
}

fn settle(at: SystemTime, works: bool) {
    let mut tried = TRIED.lock().unwrap_or_else(|e| e.into_inner());
    if tried.is_some_and(|t| t.0 == at) {
        *tried = Some((at, if works { Tried::Works } else { Tried::Failed(Instant::now()) }));
    }
}

/// The panel, next to the icon at `[x, y, width, height]`: in points on macOS, in pixels elsewhere. `clicked` is when.
pub fn panel(ctrl: &Arc<Controller>, at: [i32; 4], clicked: f64) {
    let args = std::iter::once("panel".to_string()).chain(at.iter().map(i32::to_string)).chain([clicked.to_string()]);
    start(ctrl, args.collect());
}

pub fn window(ctrl: &Arc<Controller>) {
    start(ctrl, Vec::new());
}

/// The window on its Frames tab.
pub fn frames(ctrl: &Arc<Controller>) {
    start(ctrl, vec!["frames".into()]);
}

fn start(ctrl: &Arc<Controller>, args: Vec<String>) {
    let Some((app, at)) = path().and_then(|p| Some((p.clone(), written(&p)?))) else { return };
    let mut child = match command(&app).args(args).spawn() {
        Ok(c) => c,
        Err(e) => {
            diag!("kairosd: could not start kairos-app: {e}");
            return settle(at, false);
        }
    };
    let (ctrl, started) = (ctrl.clone(), Instant::now());
    // Waiting also keeps the closed app from lingering as a zombie.
    std::thread::spawn(move || match child.wait() {
        Ok(s) if s.code() == Some(SIGN_IN) => ctrl.act(Action::SignIn),
        Ok(s) if s.success() => {}
        Ok(s) => {
            diag!("kairosd: kairos-app ended with {s}");
            if started.elapsed() < AT_ONCE {
                settle(at, false);
            }
        }
        Err(e) => diag!("kairosd: waiting for kairos-app: {e}"),
    });
}

/// Runs the app outside of what systemd or launchd stops with kairosd, so an update leaves an open window alone.
fn command(app: &Path) -> Command {
    #[cfg(target_os = "linux")]
    let mut cmd = {
        let mut cmd = if crate::update::supervised() == Some("systemd") && scopes() {
            let mut c = Command::new("systemd-run");
            c.args(["--user", "--scope", "--quiet", "--collect", "--"]).arg(app);
            c
        } else {
            Command::new(app)
        };
        cmd.envs(crate::platform::display_env());
        cmd
    };
    #[cfg(not(target_os = "linux"))]
    let mut cmd = Command::new(app);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    cmd.stdin(Stdio::null()).stdout(Stdio::null());
    // Elsewhere why it couldn't start goes to kairosd's log. On Windows kairosd has no such output to pass on.
    #[cfg(windows)]
    cmd.stderr(Stdio::null());
    cmd
}

#[cfg(target_os = "linux")]
fn scopes() -> bool {
    static WORKS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WORKS.get_or_init(|| {
        let mut c = Command::new("systemd-run");
        c.args(["--user", "--scope", "--quiet", "--collect", "--", "true"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        c.status().is_ok_and(|s| s.success())
    })
}
