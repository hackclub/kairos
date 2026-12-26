use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use kairos_core::alive;
use kairos_core::event::{load_events_with, log_files, Event, Kind, MAX_PATH_LEN};
use kairos_core::exclude::Exclusions;
use kairos_core::project::{editor_folders_version, loose_project, project_of, save_editor_folders, Project};
use kairos_core::sources::t3code::{self, FromApp};
use kairos_core::sources::{self, Found, Health};
use serde_json::{json, Map, Value};

use crate::diag::diag;
use crate::exclusions::Excluded;
use crate::log::first_ran;
use crate::sessions::Sessions;
use crate::slow;
use crate::shadow::Shadow;
use crate::status::{self, Shared};
use crate::watch::Watch;
use crate::{now, Msg};

const EVERY: Duration = Duration::from_secs(3);
const SAVE_EVERY: Duration = Duration::from_secs(60);
const HEALTH_EVERY: Duration = Duration::from_secs(3600);
const SLOW_PASS_SECS: u64 = 5;
// A folder's project id changes when a remote is added or the repo renamed, so lookups expire.
const PROJECT_TTL: Duration = Duration::from_secs(60);
const MAX_CACHED: usize = 8192;
// The recorder has written what it was sent long before this.
const WRITTEN_WITHIN: Duration = Duration::from_secs(120);
const OUTBOX: &str = "outbox";
// The WSL reader's is kept like its readers' states.
const FROM_APP: [&str; 2] = ["from_app", "from_app@wsl:"];

// With the editor folders' version, as a folder just noted can name a project a lookup missed.
pub(crate) type Lookups = HashMap<PathBuf, (Instant, u64, Option<Project>)>;

#[derive(Default)]
struct Checkpoints {
    state: Map<String, Value>,
    text: String,
    // What was found up to the saved state and may not be in the event log yet. Saved with it, so stopping at any moment
    // loses none of it and a start sends what the log lacks.
    outbox: Vec<(Instant, Event)>,
}

impl Checkpoints {
    fn hand_over(&mut self, path: &Path, updates: Map<String, Value>, events: &[Event]) -> bool {
        self.outbox.extend(events.iter().cloned().map(|mut e| {
            crate::labels::take(&mut e);
            (Instant::now(), e)
        }));
        self.save(path, updates)
    }

    fn save(&mut self, path: &Path, updates: Map<String, Value>) -> bool {
        if updates.is_empty() {
            return true;
        }
        self.state.extend(updates);
        self.outbox.retain(|(at, _)| at.elapsed() < WRITTEN_WITHIN);
        if self.outbox.is_empty() {
            self.state.remove(OUTBOX);
        } else {
            self.state.insert(OUTBOX.into(), self.outbox.iter().map(|(_, e)| json!(e)).collect());
        }
        let text = serde_json::to_string(&self.state).unwrap();
        if self.text == text {
            return true;
        }
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, &text).is_ok() && fs::rename(&tmp, path).is_ok() {
            self.text = text;
            true
        } else {
            false
        }
    }
}

// What of a saved outbox the event log in `dir` doesn't have.
fn unwritten(outbox: Value, dir: &Path) -> Vec<Event> {
    let mut left: Vec<Event> = serde_json::from_value(outbox).unwrap_or_default();
    // Two days, for one that ended in between.
    for file in log_files(dir).iter().rev().take(2) {
        if left.is_empty() {
            break;
        }
        let _ = load_events_with(file, |w| {
            if let Some(i) = left.iter().position(|e| (e.ts, &e.project, &e.harness, &e.kind) == (w.ts, &w.project, &w.harness, &w.kind)) {
                left.remove(i);
            }
        });
    }
    left
}

pub(crate) fn cached_project(cache: &mut Lookups, cwd: &PathBuf) -> Option<Project> {
    crate::blocked::note(cwd);
    let version = editor_folders_version();
    if let Some((_, _, p)) = cache.get(cwd).filter(|(at, v, _)| at.elapsed() < PROJECT_TTL && *v == version) {
        return p.clone();
    }
    if cache.len() >= MAX_CACHED {
        cache.retain(|_, (at, _, _)| at.elapsed() < PROJECT_TTL);
        if cache.len() >= MAX_CACHED {
            let mut times: Vec<Instant> = cache.values().map(|(at, _, _)| *at).collect();
            let mid = times.len() / 2;
            let (_, &mut cutoff, _) = times.select_nth_unstable(mid);
            cache.retain(|_, (at, _, _)| *at > cutoff);
            if cache.len() >= MAX_CACHED {
                let drop_n = cache.len() / 2;
                let keys: Vec<PathBuf> = cache.keys().take(drop_n).cloned().collect();
                for k in keys {
                    cache.remove(&k);
                }
            }
        }
    }
    let p = project_of(cwd);
    cache.insert(cwd.clone(), (Instant::now(), version, p.clone()));
    p
}

// A file path as parts, from text so a Windows path reads the same on every OS: `\` separates
// parts only in drive (`C:\`) and UNC (`\\host\`, `\\?\`) paths, `.` and `..` are resolved.
struct Abs {
    windows: bool,
    parts: Vec<String>,
}

fn drive(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

fn windows_style(s: &str) -> bool {
    drive(s) || s.starts_with("\\\\")
}

fn split(path: &str, windows: bool) -> Vec<String> {
    let path = if windows { path.replace('\\', "/") } else { path.to_string() };
    let path = path.strip_prefix("//?/").unwrap_or(&path);
    let mut parts: Vec<String> = Vec::new();
    for p in path.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|l| !drive(l)) {
                    parts.pop();
                }
            }
            p => parts.push(p.to_string()),
        }
    }
    parts
}

impl Abs {
    fn of(path: &str, cwd: Option<&str>) -> Option<Abs> {
        let rooted = |s: &str| s.starts_with('/') || windows_style(s);
        let full = if rooted(path) {
            path.to_string()
        } else {
            let cwd = cwd.filter(|c| rooted(c))?;
            format!("{}/{path}", cwd.trim_end_matches(['/', '\\']))
        };
        let windows = windows_style(&full);
        let parts = split(&full, windows);
        (!parts.is_empty()).then_some(Abs { windows, parts })
    }

    fn parent(&self) -> Option<PathBuf> {
        let up = &self.parts[..self.parts.len() - 1];
        let head = up.first()?;
        Some(PathBuf::from(if !self.windows {
            format!("/{}", up.join("/"))
        } else if !drive(head) {
            format!("//{}", up.join("/"))
        } else if up.len() == 1 {
            format!("{head}/")
        } else {
            up.join("/")
        }))
    }

    fn under(&self, root: &str) -> Option<String> {
        let root = Abs::of(root, None)?;
        let same = |a: &String, b: &String| if self.windows { a.eq_ignore_ascii_case(b) } else { a == b };
        let inside = root.parts.len() < self.parts.len() && root.parts.iter().zip(&self.parts).all(|(a, b)| same(a, b));
        inside.then(|| self.parts[root.parts.len()..].join("/"))
    }
}

fn locate(
    cwd: Option<&str>,
    path: &str,
    covered: impl Fn(&Path) -> bool,
    mut project: impl FnMut(&Path) -> Option<Project>,
) -> Option<(Project, String)> {
    let file = Abs::of(path, cwd)?;
    let dir = file.parent()?;
    if covered(&dir.join(file.parts.last()?)) {
        return None;
    }
    let project = project(&dir)?;
    let rel = file.under(&project.root.to_string_lossy())?;
    (rel.len() <= MAX_PATH_LEN).then_some((project, rel))
}

// What a harness fact becomes. Nothing from a session in an excluded folder, and no edit of an
// excluded file, even when the session itself is somewhere else.
pub(crate) fn event_of(f: Found, harness: &str, ex: &Exclusions, projects: &mut Lookups, watch: &Sender<Watch>) -> Option<Event> {
    if f.cwd.as_deref().is_some_and(|c| ex.covers(c)) {
        return None;
    }
    let (proj, kind) = match f.kind {
        Kind::AgentEdit { session, path, added, removed } => {
            let cwd = f.cwd.as_deref().and_then(Path::to_str);
            let found = locate(
                cwd,
                &path,
                |file| ex.covers(file),
                |dir| cached_project(projects, &dir.to_path_buf()).or_else(|| loose_project(dir)).filter(|p| !ex.covers(&p.root)),
            );
            let (p, path) = found?;
            let _ = watch.send(Watch::Seen(p.root.clone(), p.id.clone()));
            (Some(p), Kind::AgentEdit { session, path, added, removed })
        }
        kind => {
            let proj = f.cwd.as_ref().and_then(|c| cached_project(projects, c));
            if let Some(p) = &proj {
                let _ = watch.send(Watch::Root(p.root.clone(), p.id.clone()));
            }
            (proj, kind)
        }
    };
    let mut e = Event::new(f.ts, proj.map(|p| p.id), kind);
    e.harness = Some(harness.to_string());
    Some(e)
}

/// The config folder a Claude Code turn's hooks run with, when it isn't the one kairosd's own wakatime-cli would read.
fn claude_dir(harness: &str, kind: &Kind) -> Option<PathBuf> {
    (harness == "claude-code").then(|| kind.session().and_then(sources::claude::other_config_dir)).flatten()
}

struct Logs {
    tx: Sender<Msg>,
    watch: Sender<Watch>,
    state_path: PathBuf,
    excluded: Arc<Excluded>,
    sessions: Arc<Sessions>,
    shadow: Arc<Shadow>,
    status: Shared,
    checkpoints: Mutex<Checkpoints>,
    health: Mutex<BTreeMap<&'static str, Health>>,
    // Seconds, since the last report.
    longest_pass: AtomicU64,
}

impl Logs {
    fn poll(
        &self,
        srcs: &mut [Box<dyn sources::Source>],
        mut wsl: Option<&mut crate::wsl::Readers>,
        t3: &mut FromApp,
        projects: &mut Lookups,
        saved_at: &mut Option<Instant>,
        first: f64,
    ) {
        let wsl_reader = wsl.is_some();
        let pass = Instant::now();
        let mut pass_found = 0;
        for s in srcs.iter_mut().chain(wsl.iter_mut().flat_map(|w| w.running())) {
            alive::moved();
            let polled = Instant::now();
            let label = if wsl_reader { s.harness() } else { s.name() };
            let found = s.poll();
            // A WSL reader's state key includes its home path. Only the harness belongs in diagnostics.
            slow::note_n(if wsl_reader { "wsl_poll" } else { "source_poll" }, label, polled, found.len());
            let resolving = Instant::now();
            let count = found.len();
            pass_found += count;
            // Read after the poll: anything it found was written before this, so a folder
            // excluded in the meantime is already on the list.
            let ex = self.excluded.current();
            let (mut events, mut ended) = (Vec::new(), Vec::new());
            for mut f in found {
                alive::moved();
                let thread = f.kind.session().and_then(|id| s.t3_thread(id));
                t3.note(f.ts, &mut f.kind, thread.as_deref());
                if let (Some(session), Some(cwd)) = (f.kind.session(), f.cwd.as_deref()) {
                    self.sessions.note(session, cwd);
                }
                // From before Kairos first ran here, in a chat copied from another device.
                if f.ts < first {
                    continue;
                }
                let harness = s.harness_of(&f);
                let turn_ended = matches!(f.kind, Kind::ReplyDone { .. }).then(|| claude_dir(harness, &f.kind));
                if let Some(e) = event_of(f, harness, &ex, projects, &self.watch) {
                    // One typed on another machine doesn't show that this one was on.
                    if matches!(e.kind, Kind::Prompt { .. }) && !s.name().contains("@ssh:") {
                        crate::off::saw(e.ts);
                    }
                    events.push(e);
                }
                ended.extend(turn_ended);
            }
            // Before the next reader, which can hang on a share.
            if count > 0 {
                let from_app = t3.state().map(|v| (FROM_APP[usize::from(wsl_reader)].to_string(), v));
                let updates = [(s.name().to_string(), s.state())].into_iter().chain(from_app).collect();
                if !self.checkpoints.lock().unwrap_or_else(|e| e.into_inner()).hand_over(&self.state_path, updates, &events) {
                    *saved_at = None;
                }
            }
            for e in events {
                let _ = self.tx.send(Msg::Event(e));
            }
            for claude in ended {
                self.shadow.nudge(claude);
            }
            slow::note_n(if wsl_reader { "wsl_resolve" } else { "source_resolve" }, label, resolving, count);
            let h = s.health();
            if h != Health::default() {
                let harness = s.harness();
                let add = |to: &mut Health| {
                    to.read += h.read;
                    to.unreadable += h.unreadable;
                };
                {
                    let mut all = self.health.lock().unwrap_or_else(|e| e.into_inner());
                    let total = all.entry(harness).or_default();
                    add(total);
                    for (label, n) in &h.skipped {
                        *total.skipped.entry(label.clone()).or_default() += n;
                    }
                }
                status::set(&self.status, |st| add(st.readers.entry(harness).or_default()));
            }
        }
        slow::note_n("source_pass", if wsl_reader { "wsl" } else { "native" }, pass, pass_found);
        self.longest_pass.fetch_max(pass.elapsed().as_secs(), Ordering::Relaxed);
        // A failed save must retry on the next poll, even if nothing more arrived.
        if saved_at.is_none_or(|t| t.elapsed() >= SAVE_EVERY) {
            let saving = Instant::now();
            let updates = srcs.iter().chain(wsl.iter().flat_map(|w| w.all())).map(|s| (s.name().to_string(), s.state())).collect();
            let saved = self.checkpoints.lock().unwrap_or_else(|e| e.into_inner()).save(&self.state_path, updates);
            *saved_at = saved.then(Instant::now);
            slow::note("source_state_save", "sources.json", saving);
        }
    }

    fn report(&self) {
        let totals = std::mem::take(&mut *self.health.lock().unwrap_or_else(|e| e.into_inner()));
        let longest_pass = Some(self.longest_pass.swap(0, Ordering::Relaxed)).filter(|s| *s >= SLOW_PASS_SECS);
        for (harness, h) in totals {
            let kind = Kind::Reader { read: h.read, unreadable: h.unreadable, skipped: h.skipped, longest_pass };
            let mut e = Event::new(now(), None, kind);
            e.harness = Some(harness.to_string());
            let _ = self.tx.send(Msg::Event(e));
        }
    }

    fn run(&self, mut srcs: Vec<Box<dyn sources::Source>>, mut wsl: Option<crate::wsl::Readers>, saved: Value, mut first: f64) {
        let mut t3 = FromApp::new(t3code::default_dbs());
        FROM_APP.iter().filter_map(|k| saved.get(*k)).for_each(|v| t3.restore(v));
        let mut projects = Lookups::new();
        let mut saved_at = None;
        let mut sessions_saved = Instant::now();
        let mut health_at = Instant::now();
        loop {
            if let Some(wsl) = &mut wsl {
                let started = Instant::now();
                wsl.refresh(&saved);
                slow::note("source_refresh", "wsl", started);
            }
            if wsl.is_none() {
                srcs.extend(crate::remote::found());
            }
            // The clock can have been ahead when Kairos first ran.
            first = first.min(now());
            self.poll(&mut srcs, wsl.as_mut(), &mut t3, &mut projects, &mut saved_at, first);
            if wsl.is_none() {
                if health_at.elapsed() >= HEALTH_EVERY {
                    self.report();
                    health_at = Instant::now();
                }
                if sessions_saved.elapsed() >= SAVE_EVERY {
                    let saving = Instant::now();
                    self.sessions.save();
                    slow::note("source_state_save", "sessions", saving);
                    sessions_saved = Instant::now();
                }
                let saving = Instant::now();
                save_editor_folders();
                slow::note("source_state_save", "editor_folders", saving);
            }
            alive::rest(|| thread::sleep(EVERY));
        }
    }
}

fn reader(name: &'static str, run: impl FnOnce() + Send + 'static) {
    let result = thread::Builder::new().name(name.into()).spawn(move || {
        if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)) {
            diag!("kairosd: {name} stopped after a panic");
            std::panic::resume_unwind(panic);
        }
    });
    if let Err(e) = result {
        diag!("kairosd: could not start {name}: {e}");
    }
}

/// Also notes the folder each session runs in, and sets off the shadow when an agent finishes a turn, the moment an agent's
/// WakaTime hook runs wakatime-cli.
pub fn spawn(
    tx: Sender<Msg>,
    watch: Sender<Watch>,
    state_path: PathBuf,
    excluded: Arc<Excluded>,
    sessions: Arc<Sessions>,
    shadow: Arc<Shadow>,
    status: Shared,
) {
    let first = state_path.parent().and_then(first_ran).unwrap_or_else(now);
    reader("logs", move || {
        let _worker = crate::stuck::worker("agent reader");
        let mut srcs = sources::all();
        srcs.extend(crate::remote::readers());
        let mut state: Map<String, Value> = fs::read_to_string(&state_path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        for s in &mut srcs {
            if let Some(v) = state.get(s.name()) {
                s.restore(v);
            }
        }
        let sent = state.remove(OUTBOX).map(|o| unwritten(o, state_path.parent().unwrap_or(Path::new("."))));
        let outbox: Vec<(Instant, Event)> = sent.into_iter().flatten().map(|e| (Instant::now(), e)).collect();
        for (_, e) in &outbox {
            let _ = tx.send(Msg::Event(e.clone()));
        }
        let from_app = json!({ FROM_APP[0]: state.get(FROM_APP[0]) });
        // Either worker can save first. Keep the other's offsets, even for distros that haven't started yet.
        state.retain(|k, _| k.contains("@wsl:") || k == FROM_APP[0] || srcs.iter().any(|s| s.name() == k));
        let saved = Value::Object(state.iter().filter(|(k, _)| k.contains("@wsl:")).map(|(k, v)| (k.clone(), v.clone())).collect());
        let logs = Arc::new(Logs {
            tx, watch, state_path, excluded, sessions, shadow, status,
            checkpoints: Mutex::new(Checkpoints { state, outbox, ..Checkpoints::default() }),
            health: Mutex::default(),
            longest_pass: AtomicU64::new(0),
        });
        // Discovery, file walks and project lookups cross a share which can hang indefinitely.
        if cfg!(windows) {
            let logs = logs.clone();
            reader("logs-wsl", move || {
                let _worker = crate::stuck::worker("WSL reader");
                logs.run(Vec::new(), Some(crate::wsl::Readers::new(logs.state_path.with_file_name("wsl"))), saved, first);
            });
        }
        logs.run(srcs, None, from_app, first);
    });
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{channel, Receiver};

    use super::*;

    #[test]
    fn a_reader_report_carries_skipped_kinds_and_a_slow_pass() {
        struct Slow(Duration);
        impl sources::Source for Slow {
            fn name(&self) -> &'static str { "codex" }
            fn poll(&mut self) -> Vec<Found> {
                std::thread::sleep(self.0);
                Vec::new()
            }
            fn health(&mut self) -> Health {
                Health { read: 1, unreadable: 0, skipped: BTreeMap::from([("source:exec".to_string(), 1)]) }
            }
            fn state(&self) -> Value { Value::Null }
            fn restore(&mut self, _: &Value) {}
        }

        let base = std::env::temp_dir().join(format!("kairos-logs-slow-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        let (tx, rx) = channel();
        let (watch, _roots) = channel();
        let logs = Logs {
            tx, watch, state_path: base.join("sources.json"), excluded: Arc::new(Excluded::new(base.clone())),
            sessions: Arc::new(Sessions::in_memory()), shadow: Arc::new(Shadow::with_key(String::new())), status: status::shared(),
            checkpoints: Mutex::default(), health: Mutex::default(),
            longest_pass: AtomicU64::new(0),
        };
        let poll = |wait: Duration| {
            let mut srcs: Vec<Box<dyn sources::Source>> = vec![Box::new(Slow(wait))];
            logs.poll(&mut srcs, None, &mut FromApp::new(Vec::new()), &mut Lookups::new(), &mut None, 0.0);
        };
        let reported = || {
            logs.report();
            let Ok(Msg::Event(Event { kind: Kind::Reader { read, skipped, longest_pass, .. }, .. })) = rx.try_recv() else { panic!("no report") };
            (read, skipped.get("source:exec").copied(), longest_pass)
        };
        poll(Duration::from_millis(5100));
        poll(Duration::ZERO);
        assert_eq!(reported(), (2, Some(2), Some(5)));
        poll(Duration::ZERO);
        assert_eq!(reported(), (1, Some(1), None), "the hour after");
        fs::remove_dir_all(base).unwrap();
    }

    fn project(id: &str, root: &str) -> Project {
        Project { id: id.into(), root: PathBuf::from(root) }
    }

    fn lookup(dir: &Path) -> Option<Project> {
        let d = dir.to_string_lossy().replace('\\', "/");
        let roots = [("p", "/w/p"), ("win", "C:\\Users\\u\\proj"), ("unc", "\\\\host\\share\\repo")];
        roots.iter().find_map(|(id, root)| {
            let r = root.replace('\\', "/");
            (d == r || d.starts_with(&format!("{r}/")) || d.eq_ignore_ascii_case(&r) || d.to_ascii_lowercase().starts_with(&format!("{}/", r.to_ascii_lowercase())))
                .then(|| project(id, root))
        })
    }

    fn at(cwd: Option<&str>, path: &str) -> Option<(String, String)> {
        locate(cwd, path, |_| false, lookup).map(|(p, rel)| (p.id, rel))
    }

    #[test]
    fn an_edit_belongs_to_the_project_of_the_file_with_a_path_from_its_root() {
        assert_eq!(at(Some("/w/p"), "/w/p/src/a.rs"), Some(("p".into(), "src/a.rs".into())));
        assert_eq!(at(Some("/w/p/src"), "../b/c.rs"), Some(("p".into(), "b/c.rs".into())));
        assert_eq!(at(Some("/w/p"), "./x/./y/../z.rs"), Some(("p".into(), "x/z.rs".into())));
        assert_eq!(at(Some("/w/p"), "top.rs"), Some(("p".into(), "top.rs".into())));
        assert_eq!(at(None, "/w/p/a.rs"), Some(("p".into(), "a.rs".into())));
        assert_eq!(at(Some("/w/elsewhere"), "/w/p/a.rs"), Some(("p".into(), "a.rs".into())));
    }

    #[test]
    fn files_outside_any_project_or_without_a_folder_are_dropped() {
        assert_eq!(at(Some("/w/p"), "/tmp/scratch.rs"), None);
        assert_eq!(at(Some("/w/p"), "../outside.rs"), None);
        assert_eq!(at(None, "relative.rs"), None);
        assert_eq!(at(Some("relative/dir"), "a.rs"), None);
        assert_eq!(at(Some("/w/p"), "/"), None);
        let long = format!("/w/p/{}.rs", "d/".repeat(MAX_PATH_LEN));
        assert_eq!(at(Some("/w/p"), &long), None);
    }

    #[test]
    fn windows_paths_work_on_every_os() {
        let expected = Some(("win".to_string(), "src/a.rs".to_string()));
        assert_eq!(at(Some("C:\\Users\\u\\proj"), "C:\\Users\\u\\proj\\src\\a.rs"), expected);
        assert_eq!(at(Some("C:\\Users\\u\\proj"), "src\\a.rs"), expected);
        assert_eq!(at(Some("C:\\Users\\u\\proj"), "src/a.rs"), expected);
        assert_eq!(at(Some("C:\\Users\\u\\proj\\src"), "..\\src\\a.rs"), expected);
        assert_eq!(at(None, "c:/users/U/Proj/src/a.rs"), expected);
        assert_eq!(at(None, "\\\\?\\C:\\Users\\u\\proj\\src\\a.rs"), expected);
        assert_eq!(at(None, "\\\\host\\share\\repo\\src\\a.rs"), Some(("unc".into(), "src/a.rs".into())));
        assert_eq!(at(None, "D:\\other\\a.rs"), None);
        assert_eq!(at(Some("C:\\Users\\u\\proj"), "..\\..\\..\\..\\..\\a.rs"), None);
    }

    #[test]
    fn unix_paths_keep_backslashes_and_case() {
        assert_eq!(at(Some("/w/p"), "/w/p/we\\ird.rs"), Some(("p".into(), "we\\ird.rs".into())));
        assert_eq!(at(None, "/W/P/a.rs"), None);
    }

    #[test]
    fn parents_are_the_folder_a_project_is_looked_up_from() {
        let parent = |p: &str| Abs::of(p, None).and_then(|a| a.parent());
        assert_eq!(parent("/w/p/a.rs"), Some(PathBuf::from("/w/p")));
        assert_eq!(parent("C:\\a.rs"), Some(PathBuf::from("C:/")));
        assert_eq!(parent("C:\\x\\a.rs"), Some(PathBuf::from("C:/x")));
        assert_eq!(parent("\\\\host\\share\\a.rs"), Some(PathBuf::from("//host/share")));
        assert_eq!(parent("/a.rs"), None);
    }

    fn repos(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("kairos-logs-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        for name in ["a", "ab"] {
            fs::create_dir_all(base.join("w").join(name).join(".git")).unwrap();
        }
        let base = base.canonicalize().unwrap();
        (base.clone(), base.join("w").join("a"), base.join("w").join("ab"))
    }

    #[test]
    fn interleaved_saves_keep_both_readers_and_stopped_distros() {
        let (base, _, _) = repos("checkpoints");
        let path = base.join("sources.json");
        let updates = |name: &str, offset| Map::from_iter([(name.to_string(), json!(offset))]);
        let mut saved = Checkpoints { state: updates("codex@wsl:stopped", 5), ..Checkpoints::default() };
        assert!(saved.save(&path, updates("codex", 1)));
        assert!(saved.save(&path, updates("codex@wsl:running", 2)));
        fs::create_dir(path.with_extension("json.tmp")).unwrap();
        assert!(!saved.save(&path, updates("codex", 3)));
        fs::remove_dir(path.with_extension("json.tmp")).unwrap();
        assert!(saved.save(&path, updates("codex", 3)));
        let disk: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(disk, json!({"codex":3,"codex@wsl:running":2,"codex@wsl:stopped":5}));
        fs::remove_dir_all(base).unwrap();
    }

    struct One {
        name: &'static str,
        cwd: Option<PathBuf>,
        block: Option<(Sender<()>, Receiver<()>)>,
        health: Health,
    }
    impl sources::Source for One {
        fn name(&self) -> &'static str { self.name }
        fn harness(&self) -> &'static str { "codex" }
        fn poll(&mut self) -> Vec<Found> {
            if let Some((started, release)) = self.block.take() {
                started.send(()).unwrap();
                release.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            let Some(cwd) = self.cwd.take() else { return Vec::new() };
            self.health.read += 1;
            vec![Found { ts: now(), cwd: Some(cwd), kind: Kind::AgentStart { session: self.name.into() } }]
        }
        fn health(&mut self) -> Health { std::mem::take(&mut self.health) }
        fn state(&self) -> Value { json!(self.cwd.is_none()) }
        fn restore(&mut self, _: &Value) {}
    }

    fn logs(base: &Path) -> (Arc<Logs>, Receiver<Msg>) {
        let (tx, rx) = channel();
        let logs = Logs {
            tx, watch: channel().0, state_path: base.join("sources.json"), excluded: Arc::new(Excluded::new(base.to_path_buf())),
            sessions: Arc::new(Sessions::in_memory()), shadow: Arc::new(Shadow::with_key(String::new())), status: status::shared(),
            checkpoints: Mutex::default(), health: Mutex::default(), longest_pass: AtomicU64::new(0),
        };
        (Arc::new(logs), rx)
    }

    #[test]
    fn stopping_at_any_moment_loses_and_doubles_nothing() {
        let (base, a, ab) = repos("outbox");
        let (logs, rx) = logs(&base);
        // As in one share after another: the second hangs, and kairosd is stopped there.
        let (started, ready) = channel();
        let (unblock, release) = channel();
        let other = logs.clone();
        let reading = thread::spawn(move || {
            let mut srcs: [Box<dyn sources::Source>; 2] = [
                Box::new(One { name: "codex", cwd: Some(a), block: None, health: Health::default() }),
                Box::new(One { name: "pi", cwd: Some(ab), block: Some((started, release)), health: Health::default() }),
            ];
            other.poll(&mut srcs, None, &mut FromApp::new(Vec::new()), &mut Lookups::new(), &mut None, 0.0);
        });
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut saved: Map<String, Value> = serde_json::from_slice(&fs::read(&logs.state_path).unwrap()).unwrap();
        assert_eq!(saved["codex"], json!(true), "the first reader starts after what it found");
        let outbox = saved.remove(OUTBOX).unwrap();
        let Ok(Msg::Event(sent)) = rx.try_recv() else { panic!("nothing sent") };

        // Stopped before the recorder wrote it: a start sends it. Stopped after: it doesn't.
        assert_eq!(unwritten(outbox.clone(), &base), [sent.clone()]);
        let mut log = crate::log::Log::open(&base).unwrap();
        log.append(sent).unwrap();
        assert!(unwritten(outbox.clone(), &base).is_empty());
        let twice = json!([outbox[0], outbox[0]]);
        assert_eq!(unwritten(twice, &base).len(), 1, "two that are alike are two");

        unblock.send(()).unwrap();
        reading.join().unwrap();
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn what_waits_to_be_written_has_no_words_of_the_person() {
        let (base, _, _) = repos("outbox-words");
        let path = base.join("sources.json");
        let labels = Some(kairos_core::labels::Labels { preview: "xyzzy".into(), ..Default::default() });
        let kind = Kind::Prompt {
            words: 1, pasted: false, model: None, session: "s1".into(), shape: Some(kairos_core::shape::Shape { labels, ..Default::default() }),
            version: None, via: None, permissions: None, text_hash: None, sent: None, sent_from: None,
        };
        let e = Event::new(now(), None, kind);
        let mut saved = Checkpoints::default();
        assert!(saved.hand_over(&path, Map::from_iter([("codex".into(), json!(1))]), std::slice::from_ref(&e)));
        let disk = fs::read_to_string(&path).unwrap();
        assert!(!disk.contains("xyzzy"), "{disk}");
        crate::log::Log::open(&base).unwrap().append(e).unwrap();
        let outbox = serde_json::from_str::<Value>(&disk).unwrap()[OUTBOX].take();
        assert!(unwritten(outbox, &base).is_empty());
        saved.outbox[0].0 = Instant::now().checked_sub(WRITTEN_WITHIN).unwrap();
        assert!(saved.save(&path, Map::from_iter([("codex".into(), json!(2))])));
        assert_eq!(serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(), json!({"codex":2}));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn native_logs_report_and_retry_a_failed_save_while_a_share_is_stuck() {
        let (base, a, ab) = repos("blocked-reader");
        let (logs, rx) = logs(&base);
        let (started, ready) = channel();
        let (unblock, release) = channel();
        let other = logs.clone();
        let wsl = thread::spawn(move || {
            let source = One { name: "codex@wsl:running", cwd: Some(ab), block: Some((started, release)), health: Health::default() };
            let mut wsl = crate::wsl::Readers::new(other.state_path.with_file_name("wsl"));
            other.poll(&mut [Box::new(source)], Some(&mut wsl), &mut FromApp::new(Vec::new()), &mut Lookups::new(), &mut None, 0.0);
        });
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut native: [Box<dyn sources::Source>; 1] = [Box::new(One {
            name: "codex", cwd: Some(a.clone()), block: None, health: Health::default(),
        })];
        let mut saved = Some(Instant::now());
        let tmp = logs.state_path.with_extension("json.tmp");
        fs::create_dir(&tmp).unwrap();
        logs.poll(&mut native, None, &mut FromApp::new(Vec::new()), &mut Lookups::new(), &mut saved, 0.0);
        assert!(saved.is_none());
        assert!(matches!(rx.try_recv(), Ok(Msg::Event(e)) if e.kind.session() == Some("codex")));
        assert_eq!(logs.sessions.cwd("codex"), Some(a));
        assert_eq!(logs.status.read().unwrap().readers["codex"].read, 1);
        fs::remove_dir(tmp).unwrap();
        logs.poll(&mut native, None, &mut FromApp::new(Vec::new()), &mut Lookups::new(), &mut saved, 0.0);
        let disk = || {
            let mut saved: Map<String, Value> = serde_json::from_slice(&fs::read(&logs.state_path).unwrap()).unwrap();
            saved.remove(OUTBOX);
            Value::Object(saved)
        };
        assert_eq!(disk(), json!({"codex":true}));
        unblock.send(()).unwrap();
        wsl.join().unwrap();
        assert_eq!(disk(), json!({"codex":true,"codex@wsl:running":true}));
        assert!(matches!(rx.try_recv(), Ok(Msg::Event(e)) if e.kind.session() == Some("codex@wsl:running")));
        logs.report();
        assert!(matches!(rx.try_recv(), Ok(Msg::Event(Event { kind: Kind::Reader { read: 2, unreadable: 0, .. }, .. }))));
        logs.report();
        assert!(rx.try_recv().is_err());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_chat_copied_from_another_device_starts_when_kairos_did() {
        let (base, a, _) = repos("copied");
        let (logs, rx) = logs(&base);
        let chats = base.join("projects");
        fs::create_dir_all(chats.join("p")).unwrap();
        let mut srcs: [Box<dyn sources::Source>; 1] = [Box::new(sources::claude::Claude::without_t3(vec![chats.clone()]))];
        let time = |m: u32| chrono::DateTime::parse_from_rfc3339(&format!("2026-12-24T01:{m:02}:00Z")).unwrap().timestamp() as f64;
        let mut poll = || logs.poll(&mut srcs, None, &mut FromApp::new(Vec::new()), &mut Lookups::new(), &mut None, time(20));
        poll();
        let lines = [10, 19, 21, 30].map(|m| {
            json!({"type": "user", "message": {"role": "user", "content": "please fix the failing parser test now"}, "timestamp": format!("2026-12-24T01:{m}:00Z"),
                "origin": {"kind": "human"}, "promptSource": "queued", "entrypoint": "cli", "cwd": a, "sessionId": "s1"}).to_string() + "\n"
        });
        fs::write(chats.join("p").join("s1.jsonl"), lines.concat()).unwrap();
        poll();
        let sent: Vec<f64> = rx.try_iter().filter_map(|m| match m {
            Msg::Event(e) if matches!(e.kind, Kind::Prompt { .. }) => Some(e.ts),
            _ => None,
        }).collect();
        assert_eq!(sent, [time(21), time(30)]);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_session_in_an_excluded_folder_records_nothing() {
        let (base, a, ab) = repos("excluded");
        kairos_core::exclude::add(&base, &a).unwrap();
        let ex = kairos_core::exclude::load(&base).unwrap();
        let (watch, roots) = std::sync::mpsc::channel();
        let mut cache = Lookups::new();
        let session = || "s1".to_string();
        let kinds = |file: &Path| {
            vec![
                Kind::Prompt { words: 12, pasted: false, model: None, session: session(), shape: None, version: None, via: None, permissions: None, text_hash: None, sent: None, sent_from: None },
                Kind::AgentStart { session: session() },
                Kind::ReplyDone { session: session(), reply_words: 40, tools: 2, files_changed: 1, model: None, wrote: Vec::new() },
                Kind::AgentEdit { session: session(), path: file.to_string_lossy().into_owned(), added: 3, removed: 1 },
                Kind::AgentCommit { session: session(), sha: Some("abc1234".into()) },
            ]
        };
        let mut run = |cwd: &Path, file: &Path| {
            let found = |kind| Found { ts: 1.0, cwd: Some(cwd.to_path_buf()), kind };
            kinds(file).into_iter().filter_map(|k| event_of(found(k), "claude-code", &ex, &mut cache, &watch)).collect::<Vec<_>>()
        };

        assert!(run(&a, &a.join("src/x.rs")).is_empty(), "every kind of event from the session is dropped");
        assert!(run(&a.join("sub"), &a.join("sub/x.rs")).is_empty(), "also from a folder inside it");
        assert!(roots.try_recv().is_err(), "and its project is never passed on to be watched");

        let sibling = run(&ab, &ab.join("src/x.rs"));
        assert_eq!(sibling.len(), 5);
        assert!(sibling.iter().all(|e| e.project.as_deref() == Some("ab") && e.harness.as_deref() == Some("claude-code")));
        assert!(matches!(&sibling[3].kind, Kind::AgentEdit { path, .. } if path == "src/x.rs"));
        assert!(roots.try_recv().is_ok());

        let elsewhere = run(&ab, &a.join("src/x.rs"));
        assert_eq!(elsewhere.len(), 4, "an excluded file is not recorded even when the session is somewhere else");
        assert!(elsewhere.iter().all(|e| !matches!(e.kind, Kind::AgentEdit { .. })));
        let inward = run(&a, &ab.join("src/x.rs"));
        assert!(inward.is_empty());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_project_only_an_agent_edit_names_is_passed_on_as_seen() {
        let (base, _, ab) = repos("seen");
        let ex = kairos_core::exclude::load(&base).unwrap();
        let (watch, roots) = std::sync::mpsc::channel();
        let mut cache = Lookups::new();
        let kind = Kind::AgentEdit { session: "s".into(), path: ab.join("src/x.rs").to_string_lossy().into_owned(), added: 1, removed: 0 };
        let e = event_of(Found { ts: 1.0, cwd: Some(base.clone()), kind }, "codex", &ex, &mut cache, &watch).unwrap();
        assert_eq!(e.project.as_deref(), Some("ab"));
        let Ok(Watch::Seen(root, id)) = roots.try_recv() else { panic!("the edit's project isn't passed on") };
        assert_eq!((root.file_name(), id.as_str()), (ab.file_name(), "ab"));
        assert!(roots.try_recv().is_err(), "not watched");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_folder_an_editor_just_opened_names_a_lookup_that_missed() {
        let dir = std::env::temp_dir().join(format!("kairos-logs-opened-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let game = dir.join("mygame");
        fs::create_dir_all(&game).unwrap();
        let mut cache = Lookups::new();
        assert_eq!(cached_project(&mut cache, &game), None);
        let list = dir.join("editor-folders.json");
        fs::write(&list, serde_json::to_string(&[(&game, crate::now())]).unwrap()).unwrap();
        kairos_core::project::load_editor_folders(list);
        assert_eq!(cached_project(&mut cache, &game).map(|p| p.id), Some("mygame".into()), "not the minute-old miss");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_single_excluded_file_is_not_an_edit() {
        let (base, _, ab) = repos("file");
        let secret = ab.join("secret.txt");
        fs::write(&secret, "x").unwrap();
        kairos_core::exclude::add(&base, &secret).unwrap();
        let ex = kairos_core::exclude::load(&base).unwrap();
        let (watch, _roots) = std::sync::mpsc::channel();
        let mut cache = Lookups::new();
        let mut edit = |file: &str| {
            let kind = Kind::AgentEdit { session: "s".into(), path: ab.join(file).to_string_lossy().into_owned(), added: 1, removed: 0 };
            event_of(Found { ts: 1.0, cwd: Some(ab.clone()), kind }, "codex", &ex, &mut cache, &watch)
        };
        assert!(edit("secret.txt").is_none());
        assert!(edit("secret.txt.bak").is_some());
        let _ = fs::remove_dir_all(&base);
    }
}
