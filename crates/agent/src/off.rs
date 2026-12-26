//! Prompts can turn up from days in which Kairos wasn't running, and then the time around them is gone. The tray says so
//! once.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, UNIX_EPOCH};

use kairos_core::event::log_files;
use serde::{Deserialize, Serialize};

use crate::{now, recorder};

const FILE: &str = "was-off.json";
const DAY: f64 = 86400.0;
/// Someone can type a prompt just before a shutdown or before kairosd has started at login.
const EDGE: f64 = 600.0;
/// The menu can be drawn again while it's open, and the line must not vanish from under someone reading it.
const LINGER: Duration = Duration::from_secs(60);

type Span = (f64, f64);

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
struct Off {
    /// When Kairos was last off for a day or more. No prompt from then has been found yet.
    looking: Option<Span>,
    /// What the tray says until someone opens it.
    tell: Option<Span>,
}

struct State {
    file: PathBuf,
    off: Off,
    opened: Option<(Instant, Span)>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

impl State {
    fn load(dir: &Path, last: Option<f64>, now: f64) -> State {
        let file = dir.join(FILE);
        let was: Off = fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let mut s = State { file, off: was.clone(), opened: None };
        if let Some(from) = last.filter(|t| now - t >= DAY) {
            s.off.looking = Some((from, now));
        }
        s.off.looking = s.off.looking.filter(|l| recent(*l, now));
        if s.off != was {
            s.save();
        }
        s
    }

    fn save(&self) {
        let _ = fs::write(&self.file, serde_json::to_string(&self.off).unwrap_or_default());
    }

    fn saw(&mut self, ts: f64, now: f64) {
        let Some(l) = self.off.looking.filter(|l| recent(*l, now)) else { return };
        if (l.0 + EDGE..l.1 - EDGE).contains(&ts) {
            self.off = Off { looking: None, tell: Some(l) };
            self.save();
        }
    }

    fn opened(&mut self) {
        if let Some(t) = self.off.tell.take() {
            self.opened = Some((Instant::now(), t));
            self.save();
        }
    }

    fn told(&self) -> Option<Span> {
        self.off.tell.or(self.opened.filter(|o| o.0.elapsed() < LINGER).map(|o| o.1))
    }
}

/// Everything from while Kairos was off is read soon after it starts. What shows up later was copied here.
fn recent(off: Span, now: f64) -> bool {
    now - off.1 < DAY
}

/// kairosd saves how far it read every minute, so this is right within one, also when nothing else happened.
fn last_alive(dir: &Path) -> Option<f64> {
    let logs = log_files(dir);
    logs.first()?;
    let written = |p: PathBuf| fs::metadata(p).ok()?.modified().ok()?.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs_f64());
    logs.into_iter().chain([dir.join("sources.json")]).filter_map(written).reduce(f64::max)
}

/// Before this kairosd writes anything.
pub fn init(dir: &Path) {
    let now = now();
    // The part of it that was paused is what the person asked for.
    let last = last_alive(dir).filter(|t| now - t >= DAY).map(|t| recorder::pause_end(dir, t).unwrap_or(t));
    *STATE.lock().unwrap_or_else(PoisonError::into_inner) = Some(State::load(dir, last, now));
}

fn with<T>(f: impl FnOnce(&mut State) -> T) -> Option<T> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner).as_mut().map(f)
}

/// A prompt typed on this device at `ts` was found.
pub fn saw(ts: f64) {
    with(|s| s.saw(ts, now()));
}

/// The tray's menu was opened.
pub fn opened() {
    with(State::opened);
}

/// From when to when Kairos was off, for as long as the tray should say so.
pub fn told() -> Option<Span> {
    with(|s| s.told()).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: f64 = 30.0 * DAY;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kairos-off-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_prompt_from_while_kairos_was_off_is_told_until_the_menu_was_opened() {
        let dir = tmp("told");
        let mut s = State::load(&dir, Some(2.0 * DAY), START);
        assert_eq!(s.told(), None, "off, and nobody typed anything as far as we know");
        s.saw(DAY, START);
        s.saw(2.0 * DAY + 60.0, START);
        s.saw(START - 60.0, START);
        s.saw(START + 60.0, START + 61.0);
        assert_eq!(s.told(), None, "from before it, around the shutdown and the start, and from after it");
        // An update can start kairosd again before the logs are read.
        let mut s = State::load(&dir, Some(START + 60.0), START + 120.0);
        s.saw(10.0 * DAY, START + 130.0);
        assert_eq!(s.told(), Some((2.0 * DAY, START)));
        let mut s = State::load(&dir, Some(START + 200.0), START + 5.0 * DAY);
        assert_eq!(s.told(), Some((2.0 * DAY, START)), "nobody opened the menu yet");
        s.opened();
        assert_eq!(s.told(), Some((2.0 * DAY, START)), "still there to read");
        s.opened = s.opened.map(|(at, t)| (at.checked_sub(LINGER).unwrap(), t));
        assert_eq!(s.told(), None);
        s.opened();
        assert_eq!(s.told(), None);
        assert_eq!(State::load(&dir, Some(START + 5.0 * DAY), START + 5.0 * DAY + 60.0).told(), None, "once");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn less_than_a_day_says_nothing_and_neither_does_a_chat_copied_here_later() {
        let dir = tmp("short");
        let mut s = State::load(&dir, Some(START - DAY + 60.0), START);
        s.saw(START - 0.5 * DAY, START);
        assert_eq!(s.told(), None);
        let mut s = State::load(&dir, None, START);
        s.saw(START - 5.0 * DAY, START);
        assert_eq!(s.told(), None, "the first start");
        let mut s = State::load(&dir, Some(START - 9.0 * DAY), START);
        s.saw(START - 5.0 * DAY, START + 2.0 * DAY);
        assert_eq!(s.told(), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn kairos_was_last_there_when_it_last_wrote_something() {
        let dir = tmp("alive");
        let write = |name: &str, at: f64| {
            let f = fs::File::create(dir.join(name)).unwrap();
            f.set_modified(UNIX_EPOCH + Duration::from_secs_f64(at)).unwrap();
        };
        write("sources.json", 5000.0);
        assert_eq!(last_alive(&dir), None, "never recorded anything");
        write("events-1970-01-01.jsonl", 4000.0);
        assert_eq!(last_alive(&dir), Some(5000.0));
        write("events-1970-01-02.jsonl", 6000.0);
        assert_eq!(last_alive(&dir), Some(6000.0));
        let _ = fs::remove_dir_all(&dir);
    }
}
