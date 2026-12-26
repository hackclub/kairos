use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

pub struct Instance(File);

const INSTANCE: &str = "kairosd.lock";
const WATCHDOG: &str = "kairosd-watchdog.lock";

fn lock(dir: &Path, name: &str) -> Result<Option<File>> {
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(name);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e).with_context(|| format!("locking {}", path.display())),
    }
}

pub fn acquire(dir: &Path) -> Result<Option<Instance>> {
    Ok(lock(dir, INSTANCE)?.map(|file| {
        let _ = fs::write(dir.join("kairosd.pid"), std::process::id().to_string());
        Instance(file)
    }))
}

fn within(wait: Duration, mut try_once: impl FnMut() -> Result<Option<Instance>>) -> Result<Option<Instance>> {
    let deadline = Instant::now() + wait;
    loop {
        if let Some(i) = try_once()? {
            return Ok(Some(i));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(200));
    }
}

pub fn acquire_within(dir: &Path, wait: Duration) -> Result<Option<Instance>> {
    within(wait, || acquire(dir))
}

static HELD: Mutex<Option<Instance>> = Mutex::new(None);

/// For as long as this process runs, or until `let_go`.
pub fn hold(instance: Instance) {
    *HELD.lock().unwrap_or_else(PoisonError::into_inner) = Some(instance);
}

/// A process with a thread that a driver holds stays around after it exits, and so would its lock.
pub fn let_go() {
    if let Some(Instance(file)) = HELD.lock().unwrap_or_else(PoisonError::into_inner).take() {
        let _ = file.unlock();
    }
}

/// The watchdog's own lock, so one runs per user.
pub fn acquire_watchdog(dir: &Path, wait: Duration) -> Result<Option<Instance>> {
    within(wait, || Ok(lock(dir, WATCHDOG)?.map(Instance)))
}

/// Looks without taking the lock for good, and without writing the pid file the way `acquire` does.
fn held(dir: &Path, name: &str) -> Result<bool> {
    Ok(lock(dir, name)?.is_none())
}

pub fn running(dir: &Path) -> Result<bool> {
    held(dir, INSTANCE)
}

pub fn watchdog_running(dir: &Path) -> Result<bool> {
    held(dir, WATCHDOG)
}

#[cfg(test)]
mod tests {
    #[test]
    fn second_holder_is_refused_until_the_first_drops() {
        let dir = std::env::temp_dir().join(format!("kairos-instance-{}", std::process::id()));
        let first = super::acquire(&dir).unwrap();
        assert!(first.is_some());
        assert!(super::acquire(&dir).unwrap().is_none());
        drop(first);
        // A child that another test spawns in this process can hold a copy of the descriptor until it execs.
        assert!(super::acquire_within(&dir, std::time::Duration::from_secs(5)).unwrap().is_some());
        assert_eq!(std::fs::read_to_string(dir.join("kairosd.pid")).unwrap(), std::process::id().to_string());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A child that another test spawns in this process can hold a copy of a descriptor until it execs.
    fn eventually_free(held: impl Fn() -> bool) -> bool {
        for _ in 0..50 {
            if !held() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        false
    }

    #[test]
    fn looking_never_takes_the_lock_or_the_pid_file() {
        let dir = std::env::temp_dir().join(format!("kairos-instance-look-{}", std::process::id()));
        assert!(!super::running(&dir).unwrap());
        assert!(!dir.join("kairosd.pid").exists());
        let first = super::acquire_within(&dir, std::time::Duration::from_secs(5)).unwrap();
        assert!(super::running(&dir).unwrap());
        drop(first);
        assert!(eventually_free(|| super::running(&dir).unwrap()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_watchdog_lock_is_separate_from_kairosds() {
        let dir = std::env::temp_dir().join(format!("kairos-instance-dog-{}", std::process::id()));
        let wait = std::time::Duration::from_millis(0);
        let kairosd = super::acquire(&dir).unwrap();
        let dog = super::acquire_watchdog(&dir, wait).unwrap();
        assert!(kairosd.is_some() && dog.is_some());
        assert!(super::acquire_watchdog(&dir, wait).unwrap().is_none());
        assert!(super::watchdog_running(&dir).unwrap());
        drop(dog);
        assert!(eventually_free(|| super::watchdog_running(&dir).unwrap()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod wait_tests {
    use std::time::Duration;

    #[test]
    fn waits_for_the_holder_to_let_go() {
        let dir = std::env::temp_dir().join(format!("kairos-instance-wait-{}", std::process::id()));
        let first = super::acquire(&dir).unwrap();
        assert!(super::acquire_within(&dir, Duration::from_millis(300)).unwrap().is_none());
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(first);
        });
        assert!(super::acquire_within(&dir, Duration::from_secs(5)).unwrap().is_some());
        t.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
