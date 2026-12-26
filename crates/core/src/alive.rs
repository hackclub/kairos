//! Tells a worker thread that is slow from one that is stuck: it says when it gets further and when it only waits.

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};

const WAITING: u64 = 1 << 63;

thread_local! {
    static SIGNS: Cell<Option<&'static AtomicU64>> = const { Cell::new(None) };
}

/// From here on this thread's signs go to `signs`. On any other thread the calls below do nothing.
pub fn watch(signs: &'static AtomicU64) {
    SIGNS.set(Some(signs));
    moved();
}

pub fn moved() {
    if let Some(s) = SIGNS.get() {
        s.store((s.load(Ordering::Relaxed) + 1) & !WAITING, Ordering::Relaxed);
    }
}

/// This thread is through with its work, which is a wait without an end.
pub fn ended() {
    if let Some(s) = SIGNS.get() {
        s.fetch_or(WAITING, Ordering::Relaxed);
    }
}

/// Runs `wait`, which ends by itself or may take as long as it likes, like the pause between two rounds.
pub fn rest<T>(wait: impl FnOnce() -> T) -> T {
    ended();
    let got = wait();
    moved();
    got
}

pub fn waiting(signs: u64) -> bool {
    signs & WAITING != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_change_with_every_step_and_say_when_the_thread_waits() {
        moved();
        let signs: &'static AtomicU64 = Box::leak(Box::default());
        let now = || signs.load(Ordering::Relaxed);
        assert_eq!(rest(|| now()), 0, "a thread nobody watches");
        watch(signs);
        let first = now();
        assert!(!waiting(first));
        moved();
        let second = now();
        assert!(second != first && !waiting(second));
        assert!(waiting(rest(now)));
        assert!(now() != second && !waiting(now()));
    }
}
