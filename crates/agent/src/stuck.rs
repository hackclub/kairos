//! A wait without a limit can take a worker with it for good: on one computer the uploader, the readers and the updater
//! were gone for days while focus kept being recorded. A worker that shows no sign for hours in the middle of a round has
//! kairosd start again.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use kairos_core::alive;

use crate::{now, update};

const LOOK: Duration = Duration::from_secs(60);
/// Three hours. Counted in looks and not by a clock, as a computer that sleeps doesn't look. The longest round that's fine
/// is an update over a slow connection, four requests of up to 15 minutes.
const PATIENCE: u32 = 180;
const DAY: f64 = 86400.0;
const LAST: &str = "stuck-restart";
/// In a debug build, a worker that gets stuck right away. The looks are quick then.
const TEST: &str = "KAIROS_TEST_STUCK";

static WORKERS: Mutex<Vec<(&'static str, &'static AtomicU64)>> = Mutex::new(Vec::new());

fn test() -> Option<String> {
    cfg!(debug_assertions).then(|| std::env::var(TEST).ok()).flatten()
}

/// A worker that returns has nothing left to do, like one with no desktop to watch. One that panicked is gone too soon and
/// counts as stuck.
#[must_use]
pub struct Worker(());

impl Drop for Worker {
    fn drop(&mut self) {
        if !thread::panicking() {
            alive::ended();
        }
    }
}

/// Makes this thread one that is looked after for as long as it keeps what this returns. `name` is for the log.
pub fn worker(name: &'static str) -> Worker {
    let signs: &'static AtomicU64 = Box::leak(Box::default());
    alive::watch(signs);
    WORKERS.lock().unwrap_or_else(PoisonError::into_inner).push((name, signs));
    while test().is_some_and(|t| t == name) {
        thread::park();
    }
    Worker(())
}

/// What each worker's signs were at the last look, and in how many looks in a row it had got no further.
#[derive(Default)]
struct Looks(Vec<(u64, u32)>);

impl Looks {
    fn stuck(&mut self, signs: &[u64]) -> Option<usize> {
        self.0.resize(signs.len(), (0, 0));
        for (seen, now) in self.0.iter_mut().zip(signs) {
            let same = seen.0 == *now && !alive::waiting(*now);
            *seen = (*now, if same { seen.1 + 1 } else { 0 });
        }
        self.0.iter().position(|(_, looks)| *looks >= PATIENCE)
    }
}

/// Once a day, however often kairosd starts in between. Not at all when that can't be noted.
fn allowed(dir: &Path, at: f64) -> bool {
    let note = dir.join(LAST);
    let last = fs::read_to_string(&note).ok().and_then(|t| t.parse::<f64>().ok());
    if last.is_some_and(|t| (0.0..DAY).contains(&(at - t))) {
        return false;
    }
    fs::write(&note, at.to_string()).is_ok()
}

pub fn spawn(dir: PathBuf) {
    let every = if test().is_some() { Duration::from_millis(20) } else { LOOK };
    let _ = thread::Builder::new().name("stuck".into()).spawn(move || {
        let mut looks = Looks::default();
        loop {
            thread::sleep(every);
            let workers = WORKERS.lock().unwrap_or_else(PoisonError::into_inner).clone();
            let signs: Vec<u64> = workers.iter().map(|(_, s)| s.load(Ordering::Relaxed)).collect();
            let Some(i) = looks.stuck(&signs) else { continue };
            if allowed(&dir, now()) {
                update::start_over(&dir, &format!("the {} got stuck", workers[i].0));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_worker_that_gets_no_further_in_a_round_for_hours_is_stuck() {
        const WAITING: u64 = 1 << 63;
        let mut looks = Looks::default();
        for look in 1..=u64::from(PATIENCE) * 3 {
            // One that is slow but gets on, and one between two rounds, which can last as long as it likes.
            assert_eq!(looks.stuck(&[look / 100, 7 | WAITING]), None, "look {look}");
        }
        let mut looks = Looks::default();
        for look in 0..PATIENCE {
            assert_eq!(looks.stuck(&[u64::from(look), 7]), None, "look {look}");
        }
        // Another worker that comes along in the meantime changes nothing.
        assert_eq!(looks.stuck(&[1000, 7, 1]), Some(1));
        assert_eq!(looks.stuck(&[1001, 8, 1]), None, "it came back after all");
    }

    #[test]
    fn a_worker_that_is_done_is_not_stuck_and_one_that_panicked_is() {
        let _ = thread::spawn(|| drop(worker("test done"))).join();
        let _ = thread::spawn(|| {
            let _worker = worker("test panicked");
            panic!("on purpose");
        })
        .join();
        let workers = WORKERS.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let waits = |name: &str| alive::waiting(workers.iter().find(|w| w.0 == name).unwrap().1.load(Ordering::Relaxed));
        assert!(waits("test done"));
        assert!(!waits("test panicked"));
    }

    #[test]
    fn once_a_day_over_restarts_and_not_when_that_cannot_be_kept() {
        let dir = std::env::temp_dir().join(format!("kairos-stuck-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert!(!allowed(&dir, 1e9), "no folder to note it in");
        fs::create_dir_all(&dir).unwrap();
        assert!(allowed(&dir, 1e9));
        assert!(!allowed(&dir, 1e9 + 1.0));
        assert!(!allowed(&dir, 1e9 + DAY - 1.0));
        assert!(allowed(&dir, 1e9 + DAY));
        assert!(allowed(&dir, 1e9), "the clock went back");
        assert!(!allowed(&dir, 1e9 + 1.0));
        let _ = fs::remove_dir_all(&dir);
    }
}
