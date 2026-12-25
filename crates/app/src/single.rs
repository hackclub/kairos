//! One panel and one window at a time.

use std::fs::{File, OpenOptions};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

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

    /// Whether the one before this let go of it, with `touch`, less than `d` ago.
    pub fn touched_within(&self, d: Duration) -> bool {
        self.before.and_then(|t| t.elapsed().ok()).is_some_and(|e| e < d)
    }
}

/// Leaves a note for the kairos-app that holds the lock.
pub fn ask(what: &str) {
    let _ = std::fs::write(path(what), "");
}

/// Whether there was a note, which this takes away.
pub fn asked(what: &str) -> bool {
    std::fs::remove_file(path(what)).is_ok()
}
