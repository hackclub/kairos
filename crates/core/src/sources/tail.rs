use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::time::{SystemTime, UNIX_EPOCH};

use notify::event::ModifyKind;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::de::IgnoredAny;
use serde_json::{json, Map, Value};
use walkdir::WalkDir;

use super::Health;

const MAX_READ: u64 = 64 * 1024 * 1024;
// While the OS reports changes, every root is still listed this often, for anything it didn't report.
const WALK_EVERY: f64 = 60.0;
// A file that grew this recently is looked at every poll: Windows can hold back the report of a write while the writer
// keeps the file open.
const HOT_FOR: f64 = 900.0;
// A root the OS wouldn't watch (on Linux, often the inotify limit) is listed every poll and tried again this much later.
const RETRY_WATCH: f64 = 600.0;

static WATCH: AtomicBool = AtomicBool::new(false);

/// For kairosd: tails made after this read only the files the OS says changed, and list every root once a minute. A
/// one-off read lists everything each poll.
pub fn watch_changes() {
    WATCH.store(true, Ordering::Relaxed);
}

type Wants = Box<dyn Fn(&Path, &Path) -> bool + Send>;

// A network share like \\wsl$ can take a watch and never report a change.
fn on_share(roots: &[PathBuf]) -> bool {
    roots.iter().any(|r| r.to_string_lossy().starts_with(r"\\"))
}

// Before the first poll (and with no restored state) existing content is skipped, so installing the app never imports old history.
// Every store read this way holds one JSON value per line.
pub struct Tail {
    roots: Vec<PathBuf>,
    list: Box<dyn Fn(&Path, &mut Vec<PathBuf>) + Send>,
    // Whether a path under a root is one `list` would give.
    wants: Wants,
    // Roots added by `join`.
    joined: Vec<PathBuf>,
    offsets: HashMap<PathBuf, u64>,
    // Files that showed up already old, so nothing in them was read.
    skipped: Vec<PathBuf>,
    // When every root was last listed. A file not known by then and older than that was already there.
    since: Option<f64>,
    // When the last poll began. A file the OS reports is judged by this, like a listing every poll would.
    polled: Option<f64>,
    walked: bool,
    watching: bool,
    watch: Option<Watch>,
    hot: HashMap<PathBuf, f64>,
    health: Health,
}

struct Watch {
    watcher: RecommendedWatcher,
    events: Receiver<notify::Result<Event>>,
    // Each watched root, and where the OS may report it from (macOS reports resolved paths).
    roots: Vec<(PathBuf, PathBuf)>,
    failed: HashMap<PathBuf, f64>,
}

#[derive(Default)]
struct Changes {
    // Created or renamed into place: a file here can be new, and a folder here can hold files nobody reported.
    fresh: BTreeSet<PathBuf>,
    written: BTreeSet<PathBuf>,
    lost: bool,
}

impl Watch {
    fn new() -> Option<Watch> {
        let (tx, events) = channel();
        // Like the listing, which doesn't follow links: a linked folder would give the same file under a second name.
        let watcher = RecommendedWatcher::new(tx, notify::Config::default().with_follow_symlinks(false)).ok()?;
        Some(Watch { watcher, events, roots: Vec::new(), failed: HashMap::new() })
    }

    /// Watches the roots that exist and aren't watched yet. Says whether one was added (its files may be unknown) and
    /// whether every root that exists is watched.
    fn cover(&mut self, roots: &[PathBuf], now: f64) -> (bool, bool) {
        // Windows never reports a watched folder itself going away, so it would count as watched once it's back.
        let gone: Vec<PathBuf> = self.roots.iter().filter(|(r, _)| !r.is_dir()).map(|(r, _)| r.clone()).collect();
        for root in gone {
            let _ = self.watcher.unwatch(&root);
            self.roots.retain(|(r, _)| *r != root);
        }
        let (mut added, mut covered) = (false, true);
        for root in roots {
            if self.roots.iter().any(|(r, _)| r == root) || !root.is_dir() {
                continue;
            }
            if self.failed.get(root).is_some_and(|t| now - t < RETRY_WATCH) {
                covered = false;
                continue;
            }
            match self.watcher.watch(root, RecursiveMode::Recursive) {
                Ok(()) => {
                    let real = root.canonicalize().unwrap_or_else(|_| root.clone());
                    self.roots.push((root.clone(), real));
                    self.failed.remove(root);
                    added = true;
                }
                Err(_) => {
                    let _ = self.watcher.unwatch(root);
                    self.failed.insert(root.clone(), now);
                    covered = false;
                }
            }
        }
        (added, covered)
    }

    // An event's path as `list` would spell it.
    fn local(&self, p: &Path) -> Option<(PathBuf, PathBuf)> {
        self.roots.iter().find_map(|(root, real)| {
            let rest = p.strip_prefix(root).or_else(|_| p.strip_prefix(real)).ok()?;
            Some((root.clone(), root.join(rest)))
        })
    }

    fn drain(&mut self) -> Changes {
        let mut ch = Changes::default();
        let mut gone = Vec::new();
        for res in self.events.try_iter() {
            let Ok(ev) = res else {
                ch.lost = true;
                continue;
            };
            ch.lost |= ev.need_rescan();
            let fresh = match ev.kind {
                EventKind::Access(_) => continue,
                EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(_)) => true,
                _ => false,
            };
            for p in &ev.paths {
                let Some((root, p)) = self.local(p) else { continue };
                if p == root {
                    // The root itself was removed or moved: watch it again once it's back.
                    if matches!(ev.kind, EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))) {
                        gone.push(root);
                    }
                } else if fresh {
                    ch.fresh.insert(p);
                } else {
                    ch.written.insert(p);
                }
            }
        }
        for root in gone {
            let _ = self.watcher.unwatch(&root);
            self.roots.retain(|(r, _)| *r != root);
            ch.lost = true;
        }
        ch
    }
}

// Where `p` really is. One that isn't there yet goes by its folder.
pub(crate) fn real(p: &Path) -> PathBuf {
    p.canonicalize().ok().or_else(|| Some(p.parent()?.canonicalize().ok()?.join(p.file_name()?))).unwrap_or_else(|| p.to_path_buf())
}

fn mtime(p: &Path) -> f64 {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0.0, |d| d.as_secs_f64())
}

pub(super) fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

impl Tail {
    pub fn new(roots: Vec<PathBuf>, ext: &'static str, skip: fn(&Path) -> bool) -> Tail {
        let wants = move |p: &Path| p.extension().and_then(|e| e.to_str()) == Some(ext) && !skip(p);
        Tail::with(
            roots,
            move |root, files| {
                for entry in WalkDir::new(root).into_iter().filter_map(Result::ok) {
                    if entry.file_type().is_file() && wants(entry.path()) {
                        files.push(entry.into_path());
                    }
                }
            },
            move |_, p| wants(p),
        )
    }

    // For stores where walking every root each poll would be too slow. `wants` says whether a file under a root is one
    // `list` would give.
    pub fn with(
        roots: Vec<PathBuf>,
        list: impl Fn(&Path, &mut Vec<PathBuf>) + Send + 'static,
        wants: impl Fn(&Path, &Path) -> bool + Send + 'static,
    ) -> Tail {
        let watching = WATCH.load(Ordering::Relaxed) && !on_share(&roots);
        Tail {
            roots,
            list: Box::new(list),
            wants: Box::new(wants),
            joined: Vec::new(),
            offsets: HashMap::new(),
            skipped: Vec::new(),
            since: None,
            polled: None,
            walked: false,
            watching,
            watch: None,
            hot: HashMap::new(),
            health: Health::default(),
        }
    }

    /// For a tail read every few minutes, where each poll lists everything anyway.
    pub(crate) fn unwatched(mut self) -> Tail {
        self.watching = false;
        self
    }

    /// Adds a root found after the start and says whether it's new. What it holds by now is history, so it's skipped.
    pub fn join(&mut self, root: PathBuf) -> bool {
        if !self.add(root.clone()) {
            return false;
        }
        let mut files = Vec::new();
        (self.list)(&root, &mut files);
        for f in files {
            if let Ok(m) = std::fs::metadata(&f) {
                self.offsets.entry(f).or_insert(m.len());
            }
        }
        true
    }

    /// The roots `join` added, in this run or one before it.
    pub fn joined(&self) -> &[PathBuf] {
        &self.joined
    }

    fn add(&mut self, root: PathBuf) -> bool {
        if self.roots.iter().any(|r| real(r) == real(&root)) {
            return false;
        }
        self.watching &= !on_share(std::slice::from_ref(&root));
        self.joined.push(root.clone());
        self.roots.push(root);
        true
    }

    pub fn walked(&self) -> bool {
        self.walked
    }

    pub fn poll(&mut self, mut each: impl FnMut(&Path, &str)) {
        self.poll_lines(|path, line, _| each(path, line));
    }

    // The files to look at when the OS has reported every change since the last listing, or None to list every root.
    fn changed(&mut self, started: f64) -> Option<Vec<PathBuf>> {
        if !self.watching {
            return None;
        }
        if self.watch.is_none() {
            // A watcher costs a thread, so a harness that isn't installed gets none (listing a missing root costs nothing).
            if !self.roots.iter().any(|r| r.is_dir()) {
                return None;
            }
            self.watch = Watch::new();
        }
        let w = self.watch.as_mut()?;
        let ch = w.drain();
        let (added, covered) = w.cover(&self.roots, started);
        let due = self.since.is_none_or(|t| !(t..t + WALK_EVERY).contains(&started));
        if ch.lost || added || !covered || due {
            return None;
        }
        let root_of = |p: &Path| self.roots.iter().find(|r| p.starts_with(r));
        let mut files = BTreeSet::new();
        for p in ch.fresh {
            let Some(root) = root_of(&p) else { continue };
            match std::fs::symlink_metadata(&p) {
                Ok(m) if m.is_dir() => {
                    // Files can land in a new folder before the OS watches it.
                    for e in WalkDir::new(&p).into_iter().filter_map(Result::ok) {
                        if e.file_type().is_file() && (self.wants)(root, e.path()) {
                            files.insert(e.into_path());
                        }
                    }
                }
                Ok(m) if m.is_file() && (self.wants)(root, &p) => {
                    files.insert(p);
                }
                _ => {}
            }
        }
        // A file only written to is read when it's known; one never reported as created waits for the next listing.
        files.extend(ch.written.into_iter().filter(|p| self.offsets.contains_key(p)));
        self.hot.retain(|_, t| started - *t < HOT_FOR);
        files.extend(self.hot.keys().cloned());
        Some(files.into_iter().collect())
    }

    /// Also says whether the read began at the file's start: a new file, or one rewritten or put back since the last
    /// poll, which can hold lines already read before the rewrite or under another name.
    pub fn poll_lines(&mut self, mut each: impl FnMut(&Path, &str, bool)) {
        self.poll_lines_at(|path, line, _, from_start| each(path, line, from_start));
    }

    pub(crate) fn poll_lines_at(&mut self, mut each: impl FnMut(&Path, &str, u64, bool)) {
        let started = now();
        let changed = self.changed(started);
        self.walked = changed.is_none();
        let files = changed.unwrap_or_else(|| {
            let mut files = Vec::new();
            for root in &self.roots {
                (self.list)(root, &mut files);
            }
            files
        });
        let listed: HashSet<PathBuf> = if self.walked { files.iter().cloned().collect() } else { HashSet::new() };
        let since = if self.walked { self.since } else { self.polled };
        for path in files {
            // Never a size from a folder listing: on Windows it lags while the writer keeps the file open, and a size
            // below the offset reads as a rewrite, so the whole file would be read again.
            let Ok(len) = std::fs::metadata(&path).map(|m| m.len()) else {
                if !self.walked && !path.exists() {
                    self.offsets.remove(&path);
                    self.hot.remove(&path);
                }
                continue;
            };
            let off = match (self.offsets.get(&path), since) {
                (Some(&o), _) => o,
                (None, None) => {
                    self.offsets.insert(path, len);
                    continue;
                }
                (None, Some(since)) if mtime(&path) < since - 5.0 => {
                    self.skipped.push(path.clone());
                    self.offsets.insert(path, len);
                    continue;
                }
                (None, Some(_)) => 0,
            };
            let off = if len < off { 0 } else { off };
            if len == off {
                self.offsets.insert(path, off);
                continue;
            }
            if self.watching {
                self.hot.insert(path.clone(), started);
            }
            let Ok(mut f) = File::open(&path) else { continue };
            if f.seek(SeekFrom::Start(off)).is_err() {
                continue;
            }
            let mut buf = Vec::new();
            if f.take((len - off).min(MAX_READ)).read_to_end(&mut buf).is_err() {
                continue;
            }
            let Some(end) = buf.iter().rposition(|&b| b == b'\n') else {
                self.offsets.insert(path, off);
                continue;
            };
            let mut pos = 0;
            for raw in buf[..=end].split_inclusive(|&b| b == b'\n') {
                let at = off + pos as u64;
                pos += raw.len();
                let text = String::from_utf8_lossy(raw);
                let line = text.strip_suffix('\n').unwrap_or(&text);
                let line = line.strip_suffix('\r').unwrap_or(line);
                if !line.trim().is_empty() {
                    self.health.read += 1;
                    if serde_json::from_str::<IgnoredAny>(line).is_err() {
                        self.health.unreadable += 1;
                    }
                    each(&path, line, at, off == 0);
                }
            }
            self.offsets.insert(path, off + end as u64 + 1);
        }
        self.polled = Some(started);
        if self.walked {
            self.offsets.retain(|p, _| listed.contains(p) || p.exists());
            self.since = Some(started);
        }
    }

    pub(crate) fn take_skipped(&mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.skipped)
    }

    pub fn health(&mut self) -> Health {
        std::mem::take(&mut self.health)
    }

    pub fn state(&self) -> Value {
        let files: Map<String, Value> =
            self.offsets.iter().map(|(p, o)| (p.to_string_lossy().into_owned(), json!(o))).collect();
        json!({ "since": self.since, "files": files, "joined": self.joined.iter().map(|r| r.to_string_lossy()).collect::<Vec<_>>() })
    }

    /// Files changed after `t` are read from their start on the first poll, the rest are skipped.
    pub fn start_at(&mut self, t: f64) {
        self.since = Some(t);
    }

    pub fn restore(&mut self, state: &Value) {
        for root in state.get("joined").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            self.add(PathBuf::from(root));
        }
        if let Some(files) = state.get("files").and_then(Value::as_object) {
            for (p, o) in files {
                if let Some(o) = o.as_u64() {
                    self.offsets.insert(PathBuf::from(p), o);
                }
            }
        }
        if let Some(s) = state.get("since").and_then(Value::as_f64) {
            self.since = Some(s);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn health_counts_the_lines_read_and_the_ones_that_are_not_json() {
        let dir = std::env::temp_dir().join(format!("kairos-tail-health-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("s.jsonl");
        std::fs::write(&file, "{\"old\":1}\n").unwrap();
        let mut tail = Tail::new(vec![dir.clone()], "jsonl", |_| false);
        tail.poll(|_, _| {});
        assert_eq!(tail.health(), Health::default(), "what was there before isn't read");
        let mut f = std::fs::OpenOptions::new().append(true).open(&file).unwrap();
        f.write_all(b"{\"a\":1}\n{\"b\":\nnot json\n\n{\"c\":[1,2]}\n{\"half\":").unwrap();
        let mut lines = 0;
        tail.poll(|_, _| lines += 1);
        assert_eq!((lines, tail.health()), (4, Health { read: 4, unreadable: 2, ..Health::default() }), "a line still being written waits");
        assert_eq!(tail.health(), Health::default(), "taken once");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn fresh(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kairos-tail-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn append(p: &Path, text: &str) {
        std::fs::OpenOptions::new().append(true).open(p).unwrap().write_all(text.as_bytes()).unwrap();
    }

    #[test]
    fn a_tail_on_a_share_lists_every_poll() {
        assert!(on_share(&[PathBuf::from(r"\\wsl$\Ubuntu\home\ada\.claude\projects")]));
        assert!(!on_share(&[PathBuf::from(r"C:\Users\Ada\.claude\projects"), PathBuf::from("/home/ada/.codex/sessions")]));
    }

    fn watched(roots: Vec<PathBuf>) -> Tail {
        let mut tail = Tail::new(roots, "jsonl", |_| false);
        tail.watching = true;
        tail
    }

    // The OS reports changes a moment after they happen.
    fn poll_until(tail: &mut Tail, got: &mut Vec<String>, n: usize) {
        for _ in 0..100 {
            tail.poll(|_, l| got.push(l.to_string()));
            if got.len() >= n {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    fn walk_now(tail: &mut Tail, got: &mut Vec<String>) {
        tail.since = tail.since.map(|s| s - WALK_EVERY);
        tail.poll(|_, l| got.push(l.to_string()));
        assert!(tail.walked());
    }

    #[test]
    fn watching_reads_what_the_os_reports_once() {
        let dir = fresh("watch");
        let root = dir.join("projects");
        std::fs::create_dir_all(root.join("a")).unwrap();
        let old = root.join("a/s1.jsonl");
        std::fs::write(&old, "{\"old\":1}\n").unwrap();
        let mut tail = watched(vec![root.clone()]);
        let mut got = Vec::new();
        tail.poll(|_, l| got.push(l.to_string()));
        assert!(got.is_empty() && tail.walked(), "the first poll lists everything and skips what was there");

        append(&old, "{\"a\":1}\n");
        std::fs::create_dir_all(root.join("b/sub")).unwrap();
        std::fs::write(root.join("b/sub/s2.jsonl"), "{\"b\":1}\n").unwrap();
        std::fs::write(root.join("a/s3.jsonl"), "{\"c\":1}\n").unwrap();
        std::fs::write(root.join("a/notes.txt"), "{\"x\":1}\n").unwrap();
        poll_until(&mut tail, &mut got, 3);
        assert!(!tail.walked(), "read from what the OS reported");
        got.sort();
        assert_eq!(got, ["{\"a\":1}", "{\"b\":1}", "{\"c\":1}"]);

        walk_now(&mut tail, &mut got);
        assert_eq!(got.len(), 3, "a full listing finds nothing it hasn't read");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_change_the_os_never_reported_is_read_at_the_next_listing() {
        let dir = fresh("missed");
        let mut tail = watched(vec![dir.clone()]);
        let mut got = Vec::new();
        tail.poll(|_, l| got.push(l.to_string()));
        std::fs::write(dir.join("s.jsonl"), "{\"a\":1}\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(500));
        tail.watch.as_mut().unwrap().drain();
        tail.poll(|_, l| got.push(l.to_string()));
        walk_now(&mut tail, &mut got);
        assert_eq!(got, ["{\"a\":1}"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_root_made_later_is_listed_then_watched() {
        let dir = fresh("later");
        let root = dir.join("sessions");
        let mut tail = watched(vec![root.clone()]);
        let mut got = Vec::new();
        tail.poll(|_, l| got.push(l.to_string()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("s.jsonl");
        std::fs::write(&file, "{\"a\":1}\n").unwrap();
        tail.poll(|_, l| got.push(l.to_string()));
        assert!(tail.walked(), "a root just watched is listed");
        assert_eq!(got, ["{\"a\":1}"]);
        append(&file, "{\"b\":1}\n");
        poll_until(&mut tail, &mut got, 2);
        assert!(!tail.walked());
        assert_eq!(got, ["{\"a\":1}", "{\"b\":1}"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_that_just_grew_is_read_even_when_the_os_says_nothing() {
        let dir = fresh("hot");
        let file = dir.join("s.jsonl");
        std::fs::write(&file, "").unwrap();
        let mut tail = watched(vec![dir.clone()]);
        let mut got = Vec::new();
        tail.poll(|_, l| got.push(l.to_string()));
        append(&file, "{\"a\":1}\n");
        poll_until(&mut tail, &mut got, 1);
        // From here the OS reports nothing, like Windows while the writer keeps the file open.
        let (_, quiet) = channel();
        tail.watch.as_mut().unwrap().events = quiet;
        append(&file, "{\"b\":1}\n");
        tail.poll(|_, l| got.push(l.to_string()));
        assert!(!tail.walked());
        assert_eq!(got, ["{\"a\":1}", "{\"b\":1}"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_folder_does_not_read_a_file_twice() {
        let dir = fresh("link");
        std::fs::create_dir_all(dir.join("real")).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();
        let mut tail = watched(vec![dir.clone()]);
        let mut got = Vec::new();
        tail.poll(|_, l| got.push(l.to_string()));
        std::fs::write(dir.join("real/s.jsonl"), "{\"a\":1}\n").unwrap();
        poll_until(&mut tail, &mut got, 1);
        walk_now(&mut tail, &mut got);
        assert_eq!(got, ["{\"a\":1}"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_moved_in_is_judged_by_the_last_poll_like_a_listing() {
        let dir = fresh("moved");
        let root = dir.join("root");
        std::fs::create_dir_all(&root).unwrap();
        let mut tail = watched(vec![root.clone()]);
        let mut got = Vec::new();
        tail.poll(|_, l| got.push(l.to_string()));
        // The last listing was a while ago, the last poll just now.
        tail.since = tail.since.map(|s| s - 40.0);
        let outside = dir.join("s.jsonl");
        std::fs::write(&outside, "{\"old\":1}\n").unwrap();
        let f = std::fs::File::options().write(true).open(&outside).unwrap();
        f.set_modified(SystemTime::now() - std::time::Duration::from_secs(30)).unwrap();
        drop(f);
        let moved = root.join("s.jsonl");
        std::fs::rename(&outside, &moved).unwrap();
        for _ in 0..100 {
            tail.poll(|_, l| got.push(l.to_string()));
            if tail.offsets.contains_key(&moved) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        append(&moved, "{\"new\":1}\n");
        poll_until(&mut tail, &mut got, 1);
        assert!(!tail.walked());
        assert_eq!(got, ["{\"new\":1}"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_root_joined_later_skips_what_it_holds_and_is_kept_over_a_restart() {
        let (first, second) = (fresh("join-a"), fresh("join-b"));
        std::fs::write(second.join("old.jsonl"), "{\"old\":1}\n").unwrap();
        let new = || Tail::new(vec![first.clone()], "jsonl", |_| false);
        let read = |tail: &mut Tail| {
            let mut got = Vec::new();
            tail.poll(|_, l| got.push(l.to_string()));
            got
        };
        let mut tail = new();
        assert!(read(&mut tail).is_empty());
        assert!(tail.join(second.clone()));
        assert!(!tail.join(second.clone()));
        assert!(!tail.join(first.join("../").join(first.file_name().unwrap())), "the first root under another name");
        assert!(read(&mut tail).is_empty(), "history");
        append(&second.join("old.jsonl"), "{\"a\":1}\n");
        std::fs::write(second.join("new.jsonl"), "{\"b\":1}\n").unwrap();
        let mut got = read(&mut tail);
        got.sort();
        assert_eq!(got, ["{\"a\":1}", "{\"b\":1}"]);

        let state = tail.state();
        append(&second.join("old.jsonl"), "{\"c\":1}\n");
        let mut again = new();
        again.restore(&state);
        assert_eq!(again.joined(), [second.clone()]);
        assert!(!again.join(second.clone()), "still known");
        assert_eq!(read(&mut again), ["{\"c\":1}"], "written while kairosd was off");

        let later = first.with_extension("later");
        assert!(again.join(later.clone()), "not there yet");
        std::fs::create_dir_all(&later).unwrap();
        std::fs::write(later.join("s.jsonl"), "{\"d\":1}\n").unwrap();
        assert_eq!(read(&mut again), ["{\"d\":1}"]);
        for d in [first, second, later] {
            std::fs::remove_dir_all(d).unwrap();
        }
    }
}
