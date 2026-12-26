pub mod amp;
pub mod antigravity;
pub mod claude;
mod claude_history;
pub mod cline;
pub mod codex;
pub mod copilot;
pub mod copilot_cli;
pub mod cursor;
pub mod freebuff;
pub mod fx;
pub mod gemini;
pub mod hermes;
pub mod opencode;
pub mod pi;
pub mod qwen;
pub mod t3code;
#[cfg(test)]
mod restart;
mod snapshot;
mod tail;
mod work;
pub mod wsl;

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::Value;

use crate::event::Kind;

pub use tail::{watch_changes, Tail};

/// What a reader went through since it was last asked: lines (messages for a database) and the ones it couldn't read
/// (for a database, reads that failed).
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Health {
    pub read: u64,
    pub unreadable: u64,
    /// Sessions left out as not a person's, by kind.
    #[serde(skip)]
    pub skipped: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub ts: f64,
    pub cwd: Option<PathBuf>,
    pub kind: Kind,
}

pub trait Source: Send {
    fn name(&self) -> &'static str;
    fn harness(&self) -> &'static str {
        self.name()
    }
    /// For a source whose files more than one harness writes.
    fn harness_of(&self, _found: &Found) -> &'static str {
        self.harness()
    }
    /// What T3 Code's store calls `session`, when that isn't its id.
    fn t3_thread(&self, _session: &str) -> Option<String> {
        None
    }
    fn poll(&mut self) -> Vec<Found>;
    /// The counts since the last call.
    fn health(&mut self) -> Health {
        Health::default()
    }
    fn state(&self) -> Value;
    fn restore(&mut self, state: &Value);
    /// For a store kairosd finds after it started, like the home of a WSL distro started later: what was written after
    /// `t` is work to read, only what came before is history. Without it the first poll skips everything there.
    fn start_at(&mut self, _t: f64) {}
}

pub fn all() -> Vec<Box<dyn Source>> {
    vec![
        Box::new(claude::Claude::new(claude::default_roots())),
        Box::new(codex::Codex::new(codex::default_roots())),
        Box::new(opencode::OpenCode::new(opencode::default_db())),
        Box::new(opencode::OpenCode::named("kilo_cli", "kilo", opencode::kilo_db())),
        Box::new(antigravity::Antigravity::new(antigravity::default_roots())),
        Box::new(antigravity::Antigravity::t3code(t3code::antigravity_roots(), t3code::default_dbs())),
        Box::new(copilot::Copilot::new(copilot::default_roots())),
        Box::new(copilot_cli::CopilotCli::new(copilot_cli::default_roots())),
        Box::new(cursor::Cursor::new(cursor::default_roots())),
        Box::new(cline::cline()),
        Box::new(cline::roo()),
        Box::new(cline::kilo()),
        Box::new(gemini::Gemini::new(gemini::default_root())),
        Box::new(qwen::Qwen::new(qwen::default_roots())),
        Box::new(pi::Pi::new(pi::default_roots())),
        Box::new(hermes::Hermes::new(hermes::default_roots())),
        Box::new(amp::Amp::with_plugin(amp::default_dir(), amp::installed_cli())),
        Box::new(freebuff::Freebuff::new(freebuff::default_roots())),
        Box::new(fx::Fx::new(fx::default_roots())),
    ]
}

/// The model each log last named. A prompt carries the one before it, which a restart would otherwise forget.
fn save_models<'a>(state: &mut Value, logs: impl Iterator<Item = (&'a PathBuf, &'a Option<String>)>) {
    state["models"] = logs.filter_map(|(p, m)| Some((p.to_string_lossy().into_owned(), Value::from(m.as_deref()?)))).collect::<serde_json::Map<_, _>>().into();
}

fn saved_models(state: &Value) -> impl Iterator<Item = (PathBuf, Option<String>)> + '_ {
    state.get("models").and_then(Value::as_object).into_iter().flatten().map(|(p, m)| (PathBuf::from(p), m.as_str().map(str::to_string)))
}

const WROTE_STEP: f64 = 10.0;
const WROTE_KEPT: usize = 120;

/// The unix time of each message in a turn and its words, for `ReplyDone::wrote`.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub(crate) struct Written(Vec<(f64, usize)>);

impl Written {
    pub fn add(&mut self, at: f64, words: usize) {
        if words > 0 {
            self.0.push((at, words));
        }
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// Without the first `words`, which an earlier reply of the same turn counted.
    pub fn after(&self, mut words: usize) -> Written {
        let left = |&(at, n): &(f64, usize)| {
            let taken = n.min(words);
            words -= taken;
            (n > taken).then(|| (at, n - taken))
        };
        Written(self.0.iter().filter_map(left).collect())
    }

    /// Empty too when the times don't account for all of `reply_words`, as after loading a state saved without them.
    pub fn list(&self, end: f64, reply_words: usize) -> Vec<(u32, u32)> {
        if self.0.iter().map(|w| w.1).sum::<usize>() != reply_words {
            return Vec::new();
        }
        let mut step = WROTE_STEP;
        loop {
            let mut steps: BTreeMap<u32, u32> = BTreeMap::new();
            for &(at, n) in &self.0 {
                let before = (((end - at).max(0.0) / step).floor() * step) as u32;
                let sum = steps.entry(before).or_default();
                *sum = sum.saturating_add(u32::try_from(n).unwrap_or(u32::MAX));
            }
            if steps.len() <= WROTE_KEPT {
                if steps.keys().all(|&before| before == 0) {
                    return Vec::new();
                }
                return steps.into_iter().rev().collect();
            }
            step *= 2.0;
        }
    }
}

pub(crate) fn words(s: &str) -> usize {
    s.split_whitespace().count()
}

// The words of every string value in `v` (keys are not counted), up to `cap`.
pub(crate) fn string_words(v: &Value, cap: usize) -> usize {
    fn add(v: &Value, cap: usize, n: &mut usize) {
        match v {
            Value::String(s) => *n += s.split_whitespace().take(cap - *n).count(),
            Value::Array(a) => a.iter().for_each(|x| add(x, cap, n)),
            Value::Object(m) => m.values().for_each(|x| add(x, cap, n)),
            _ => {}
        }
    }
    let mut n = 0;
    add(v, cap, &mut n);
    n
}

// `file:///home/u/p`, `file:///c%3A/Users/u/p` or a bare `/c:/Users/u/p` to a local path.
pub(crate) fn uri_path(s: &str) -> Option<PathBuf> {
    let s = match s.strip_prefix("file://") {
        Some(rest) => rest.strip_prefix("localhost").unwrap_or(rest),
        None if s.contains("://") => return None,
        None => s,
    };
    let b = s.as_bytes();
    let mut raw = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%')
            .then(|| b.get(i + 1..i + 3))
            .flatten()
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match hex {
            Some(x) => {
                raw.push(x);
                i += 3;
            }
            None => {
                raw.push(b[i]);
                i += 1;
            }
        }
    }
    let path = String::from_utf8(raw).ok()?;
    let p = path.as_bytes();
    let path = if p.len() >= 3 && p[0] == b'/' && p[1].is_ascii_alphabetic() && p[2] == b':' { &path[1..] } else { &path };
    (!path.is_empty()).then(|| PathBuf::from(path))
}

#[cfg(test)]
mod tests {
    use super::Written;

    fn written(of: &[(f64, usize)]) -> Written {
        let mut w = Written::default();
        of.iter().for_each(|&(at, n)| w.add(at, n));
        w
    }

    #[test]
    fn words_are_listed_by_how_long_before_the_end_they_came() {
        let w = written(&[(1005.0, 2), (940.0, 3), (949.0, 4), (1000.0, 0), (999.0, 1)]);
        assert_eq!(w.list(1000.0, 10), [(60, 3), (50, 4), (0, 3)], "oldest first, later than the end is at it");
        assert!(w.list(1000.0, 11).is_empty(), "words with no time");
        assert!(written(&[(995.0, 2), (1003.0, 5)]).list(1000.0, 7).is_empty(), "all at the end");
        assert!(written(&[]).list(1000.0, 0).is_empty());
    }

    #[test]
    fn a_long_turn_gets_wider_steps() {
        let of: Vec<(f64, usize)> = (0..1000).map(|i| (i as f64 * 10.0, 2)).collect();
        let list = written(&of).list(10_000.0, 2000);
        assert!(list.len() <= 120 && list.len() > 60, "{}", list.len());
        assert_eq!(list.iter().map(|w| w.1).sum::<u32>(), 2000);
        assert!(list.windows(2).all(|p| p[0].0 > p[1].0 && p[0].0 % 160 == 0), "{list:?}");
    }

    #[test]
    fn the_words_an_earlier_reply_counted_are_left_out() {
        let w = written(&[(900.0, 3), (950.0, 4), (980.0, 2)]);
        assert_eq!(w.after(5).list(1000.0, 4), [(50, 2), (20, 2)]);
        assert!(w.after(9).list(1000.0, 0).is_empty());
    }

    use super::*;

    #[test]
    fn file_uris_become_paths() {
        assert_eq!(uri_path("file:///home/u/my%20proj"), Some(PathBuf::from("/home/u/my proj")));
        assert_eq!(uri_path("file:///c%3A/Users/u/p"), Some(PathBuf::from("c:/Users/u/p")));
        assert_eq!(uri_path("/c:/Users/u/p"), Some(PathBuf::from("c:/Users/u/p")));
        assert_eq!(uri_path("/w/p"), Some(PathBuf::from("/w/p")));
        assert_eq!(uri_path("vscode-remote://wsl+Ubuntu/home/u/p"), None);
        assert_eq!(uri_path("file:///bad%zz"), Some(PathBuf::from("/bad%zz")));
    }
}
