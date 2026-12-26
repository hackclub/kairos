//! One panel and one window at a time.

use std::fs::{File, OpenOptions};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use kairos_core::paths;

pub struct Lock {
    file: File,
    before: Option<SystemTime>,
}

fn path(name: &str) -> PathBuf {
    paths::data_dir().join(name)
}

/// None while another kairos-app holds it.
pub fn lock(name: &str) -> anyhow::Result<Option<Lock>> {
    paths::make_private(&paths::data_dir())?;
    // Read first: making the file sets it too.
    let before = std::fs::metadata(path(name)).and_then(|m| m.modified()).ok();
    let file = OpenOptions::new().create(true).truncate(false).write(true).open(path(name))?;
    Ok(match file.try_lock() {
        Ok(()) => Some(Lock { file, before }),
        Err(std::fs::TryLockError::WouldBlock) => None,
        Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
    })
}

impl Lock {
    pub fn touch(&self) {
        let _ = self.file.set_modified(SystemTime::now());
    }

    /// Whether the one before this let go of it, with `touch`, after `t`.
    pub fn touched_since(&self, t: SystemTime) -> bool {
        self.before.is_some_and(|b| b > t)
    }
}

/// Leaves a note for the kairos-app that holds the lock.
pub fn ask(what: &str, note: &str) {
    let _ = std::fs::write(path(what), note);
}

/// The note, if there is one. It stays there.
pub fn read(what: &str) -> Option<String> {
    std::fs::read_to_string(path(what)).ok()
}

/// Whether there was a note, which this takes away.
pub fn asked(what: &str) -> bool {
    std::fs::remove_file(path(what)).is_ok()
}

/// Waits for the kairos-app that holds the lock to take the note away.
pub fn taken(what: &str, within: Duration) -> bool {
    let start = Instant::now();
    while path(what).exists() {
        if start.elapsed() > within {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}
