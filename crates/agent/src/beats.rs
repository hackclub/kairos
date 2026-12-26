//! Which agent heartbeats the log already has. An agent's WakaTime plugin can send its whole history again on every run,
//! and all of it would be stored each time.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};

use kairos_core::event::{Event, Kind};

const FILE: &str = "agent-heartbeats.seen";
/// Months of them. Past it the older half goes, and one of those would be recorded once more.
const MAX: usize = 200_000;

pub struct Beats {
    path: PathBuf,
    file: Option<File>,
    order: Vec<u64>,
    seen: HashSet<u64>,
    max: usize,
}

/// Everything it says besides when it got here, so one that says anything new is another one.
fn mark(e: &Event) -> Option<u64> {
    if !matches!(e.kind, Kind::AiHeartbeat { .. }) {
        return None;
    }
    let mut h = DefaultHasher::new();
    serde_json::to_string(&(&e.project, &e.kind)).ok()?.hash(&mut h);
    Some(h.finish())
}

impl Beats {
    pub fn load(dir: &Path) -> Beats {
        Beats::with_max(dir, MAX)
    }

    fn with_max(dir: &Path, max: usize) -> Beats {
        let path = dir.join(FILE);
        let bytes = fs::read(&path).unwrap_or_default();
        let (whole, torn) = bytes.as_chunks::<8>();
        let order: Vec<u64> = whole.iter().map(|b| u64::from_le_bytes(*b)).collect();
        let mut beats = Beats { path, file: None, seen: order.iter().copied().collect(), order, max };
        if !torn.is_empty() {
            beats.rewrite();
        }
        beats
    }

    pub fn has(&self, e: &Event) -> bool {
        mark(e).is_some_and(|m| self.seen.contains(&m))
    }

    /// `e` is in the log.
    pub fn add(&mut self, e: &Event) {
        let Some(m) = mark(e).filter(|m| self.seen.insert(*m)) else { return };
        self.order.push(m);
        if self.order.len() > self.max {
            self.order.drain(..self.order.len() / 2);
            self.seen = self.order.iter().copied().collect();
            return self.rewrite();
        }
        if self.file.is_none() {
            self.file = OpenOptions::new().create(true).append(true).open(&self.path).ok();
        }
        if self.file.as_mut().is_some_and(|f| f.write_all(&m.to_le_bytes()).is_err()) {
            self.file = None;
        }
    }

    fn rewrite(&mut self) {
        self.file = None;
        let bytes: Vec<u8> = self.order.iter().flat_map(|m| m.to_le_bytes()).collect();
        let tmp = self.path.with_extension("seen.tmp");
        let _ = fs::write(&tmp, bytes).and_then(|_| fs::rename(&tmp, &self.path));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn beat(at: f64) -> Event {
        let kind = Kind::AiHeartbeat { at, sent: true, agent: Some("claude-code".into()), path: Some("src/a.rs".into()), language: None, write: false, ai_lines: None };
        Event::new(1.0, Some("ada/game".into()), kind)
    }

    #[test]
    fn only_one_that_says_the_very_same_is_known_and_still_is_after_a_restart() {
        let dir = std::env::temp_dir().join(format!("kairos-beats-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut beats = Beats::load(&dir);
        assert!(!beats.has(&beat(5.0)));
        beats.add(&beat(5.0));
        let beats = Beats::load(&dir);
        assert!(beats.has(&Event { ts: 9.0, ..beat(5.0) }), "it only got here later");

        let with = |change: fn(&mut Event)| {
            let mut e = beat(5.0);
            change(&mut e);
            e
        };
        for new in [
            beat(5.5),
            with(|e| e.project = None),
            with(|e| e.project = Some("ada/other".into())),
            with(|e| if let Kind::AiHeartbeat { sent, .. } = &mut e.kind { *sent = false }),
            with(|e| if let Kind::AiHeartbeat { agent, .. } = &mut e.kind { *agent = None }),
            with(|e| if let Kind::AiHeartbeat { path, .. } = &mut e.kind { *path = None }),
            with(|e| if let Kind::AiHeartbeat { language, .. } = &mut e.kind { *language = Some("Rust".into()) }),
            with(|e| if let Kind::AiHeartbeat { write, .. } = &mut e.kind { *write = true }),
            with(|e| if let Kind::AiHeartbeat { ai_lines, .. } = &mut e.kind { *ai_lines = Some(3) }),
        ] {
            assert!(!beats.has(&new), "{new:?}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_oldest_go_first_and_a_torn_file_is_read_up_to_the_tear() {
        let dir = std::env::temp_dir().join(format!("kairos-beats-max-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut beats = Beats::with_max(&dir, 10);
        for i in 0..11 {
            beats.add(&beat(f64::from(i)));
        }
        beats.add(&beat(11.0));
        let known = |b: &Beats| (0..12).filter(|i| b.has(&beat(f64::from(*i)))).collect::<Vec<i32>>();
        assert_eq!(known(&beats), [5, 6, 7, 8, 9, 10, 11]);
        assert_eq!(known(&Beats::with_max(&dir, 10)), [5, 6, 7, 8, 9, 10, 11]);

        OpenOptions::new().append(true).open(dir.join(FILE)).unwrap().write_all(&[1, 2, 3]).unwrap();
        Beats::with_max(&dir, 10).add(&beat(20.0));
        let beats = Beats::with_max(&dir, 10);
        assert_eq!(known(&beats), [5, 6, 7, 8, 9, 10, 11]);
        assert!(beats.has(&beat(20.0)));
        let _ = fs::remove_dir_all(&dir);
    }
}
