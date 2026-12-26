//! Nothing restarts a kairosd that ends on Windows (the Run key only starts it at login), so `kairosd --watchdog` runs
//! beside it and starts it again. Install, update, uninstall
//! and Quit in the tray stop kairosd on purpose through the quit marker.

use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use kairos_core::{paths, update as release};

use crate::diag::diag;
use crate::{instance, update};

const EVERY: Duration = Duration::from_secs(30);
const HOUR: Duration = Duration::from_secs(60 * 60);
const MAX_STARTS: usize = 5;

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Wait,
    Start,
    Quit,
    GiveUp,
}

/// A free lock on two checks in a row, so an update that hands over from one kairosd to the next never gets a third.
fn decide(quit: bool, free: bool, was_free: bool, starts_last_hour: usize) -> Step {
    if quit {
        Step::Quit
    } else if !(free && was_free) {
        Step::Wait
    } else if starts_last_hour >= MAX_STARTS {
        Step::GiveUp
    } else {
        Step::Start
    }
}

fn installed_daemon() -> Option<PathBuf> {
    Some(paths::install_dir()?.join(&release::binaries(release::current_target()?)[1]))
}

fn stamp(exe: &Path) -> Option<(u64, Option<SystemTime>)> {
    let m = fs::metadata(exe).ok()?;
    Some((m.len(), m.modified().ok()))
}

pub fn clear_quit(dir: &Path) {
    let _ = fs::remove_file(dir.join(paths::QUIT_MARKER));
}

/// Called by a starting kairosd. Only a kairosd that runs from the install folder gets one.
pub fn spawn(dir: &Path) {
    if !cfg!(windows) || release::running_installed().is_none() || instance::watchdog_running(dir).unwrap_or(true) {
        return;
    }
    let Some(exe) = installed_daemon() else { return };
    if let Err(e) = update::start(dir, &exe, &["--watchdog".to_string()]) {
        diag!("kairosd: could not start the watchdog: {e}");
    }
}

/// launchd starts kairosd again only after an exit that failed, so the one it started waits here while another runs, and
/// returns what to exit with. It doesn't take over itself: an update may have put a newer kairosd in its place by then.
pub fn stand_by(dir: &Path) -> i32 {
    let mut free = 0;
    while free < 5 {
        thread::sleep(Duration::from_secs(1));
        if dir.join(paths::QUIT_MARKER).exists() {
            return 0;
        }
        free = if instance::running(dir).unwrap_or(true) { 0 } else { free + 1 };
    }
    diag!("kairosd: the other one ended, exiting so launchd starts it again");
    update::RESTART
}

pub fn run() {
    let dir = paths::data_dir();
    crate::diag::init(&dir);
    let Some(exe) = installed_daemon() else { return };
    // The wait covers a watchdog an update just replaced, which is letting go of the lock.
    let Ok(Some(_lock)) = instance::acquire_watchdog(&dir, EVERY) else { return };
    if dir.is_absolute() {
        let _ = std::env::set_current_dir(&dir);
    }
    let mut seen = stamp(&exe);
    let mut was_free = false;
    let mut starts: Vec<Instant> = Vec::new();
    loop {
        thread::sleep(EVERY);
        // An update has the file aside for a moment while it swaps the new one in.
        let now = stamp(&exe).or_else(|| {
            thread::sleep(Duration::from_secs(5));
            stamp(&exe)
        });
        if now.is_none() {
            diag!("kairosd: watchdog: kairosd is not installed any more, exiting");
            return;
        }
        if now != seen {
            // This watchdog is the old binary, and an update would leave it running (and its file in use) for good.
            match update::start(&dir, &exe, &["--watchdog".to_string()]) {
                Ok(()) => return,
                Err(e) => diag!("kairosd: watchdog: could not hand over to the new version: {e}"),
            }
            seen = now;
        }
        starts.retain(|t| t.elapsed() < HOUR);
        let free = !instance::running(&dir).unwrap_or(true);
        match decide(dir.join(paths::QUIT_MARKER).exists(), free, was_free, starts.len()) {
            Step::Wait => was_free = free,
            Step::Quit => {
                diag!("kairosd: watchdog: kairosd was quit, exiting until it starts again");
                return;
            }
            Step::GiveUp => {
                diag!("kairosd: watchdog: kairosd stopped {MAX_STARTS} times in an hour, exiting until the next login");
                return;
            }
            Step::Start => {
                diag!("kairosd: watchdog: kairosd was not running, starting it");
                if let Err(e) = update::start(&dir, &exe, &[]) {
                    diag!("kairosd: watchdog: could not start kairosd: {e}");
                }
                starts.push(Instant::now());
                was_free = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_only_after_two_free_checks() {
        assert_eq!(decide(false, true, true, 0), Step::Start);
        assert_eq!(decide(false, true, false, 0), Step::Wait);
        assert_eq!(decide(false, false, true, 0), Step::Wait);
        assert_eq!(decide(false, false, false, 0), Step::Wait);
    }

    #[test]
    fn a_quit_marker_wins_over_everything() {
        assert_eq!(decide(true, true, true, 0), Step::Quit);
        assert_eq!(decide(true, false, false, 9), Step::Quit);
    }

    #[test]
    fn gives_up_after_five_starts_in_an_hour() {
        assert_eq!(decide(false, true, true, MAX_STARTS - 1), Step::Start);
        assert_eq!(decide(false, true, true, MAX_STARTS), Step::GiveUp);
        assert_eq!(decide(false, false, true, MAX_STARTS), Step::Wait);
    }

    #[test]
    fn kairosd_clears_the_marker_when_it_starts() {
        let dir = std::env::temp_dir().join(format!("kairos-watchdog-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(paths::QUIT_MARKER), "").unwrap();
        clear_quit(&dir);
        assert!(!dir.join(paths::QUIT_MARKER).exists());
        clear_quit(&dir);
        let _ = fs::remove_dir_all(&dir);
    }
}
