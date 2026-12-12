use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use kairos_core::event::{Event, Kind, MAX_PATH_LEN};
use kairos_core::exclude::Exclusions;
use kairos_core::project::{editor_folders_version, loose_project, project_of, save_editor_folders, Project};
use kairos_core::sources::{self, Found, Health};
use serde_json::{Map, Value};

use crate::exclusions::Excluded;
use crate::sessions::Sessions;
use crate::shadow::Shadow;
use crate::status::{self, Shared};
use crate::watch::Watch;
use crate::{now, Msg};

const EVERY: Duration = Duration::from_secs(3);
const SAVE_EVERY: Duration = Duration::from_secs(60);
const HEALTH_EVERY: Duration = Duration::from_secs(3600);
// A folder's project id changes when a remote is added or the repo renamed, so lookups expire.
const PROJECT_TTL: Duration = Duration::from_secs(60);
const MAX_CACHED: usize = 1024;

// With the editor folders' version, as a folder just noted can name a project a lookup missed.
pub(crate) type Lookups = HashMap<PathBuf, (Instant, u64, Option<Project>)>;

fn save(path: &PathBuf, text: &str) {
    let tmp = path.with_extension("json.tmp");
    if fs::write(&tmp, text).is_ok() {
        let _ = fs::rename(&tmp, path);
    }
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
            cache.clear();
        }
    }
    let p = project_of(cwd);
    cache.insert(cwd.clone(), (Instant::now(), version, p.clone()));
    p
}

// A session's folder, or where a file it changed is: a project git and project files give, else the plain folder an agent
// works in, which only the agents' own facts name (true), so it is never watched.
fn session_project(projects: &mut Lookups, dir: &Path) -> Option<(Project, bool)> {
    match cached_project(projects, &dir.to_path_buf()) {
        Some(p) => Some((p, false)),
        None => loose_project(dir).map(|p| (p, true)),
    }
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
fn event_of(f: Found, harness: &str, ex: &Exclusions, projects: &mut Lookups, watch: &Sender<Watch>) -> Option<Event> {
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
                |dir| session_project(projects, dir).map(|(p, _)| p).filter(|p| !ex.covers(&p.root)),
            );
            let (p, path) = found?;
            let _ = watch.send(Watch::Seen(p.root.clone(), p.id.clone()));
            (Some(p), Kind::AgentEdit { session, path, added, removed })
        }
        kind => {
            let proj = f.cwd.as_deref().and_then(|c| session_project(projects, c)).filter(|(p, loose)| !loose || !ex.covers(&p.root));
            if let Some((p, loose)) = &proj {
                let (root, id) = (p.root.clone(), p.id.clone());
                let _ = watch.send(if *loose { Watch::Seen(root, id) } else { Watch::Root(root, id) });
            }
            (proj.map(|(p, _)| p), kind)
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
    thread::spawn(move || {
        let mut srcs = sources::all();
        let saved: Value = fs::read_to_string(&state_path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(Value::Null);
        for s in &mut srcs {
            if let Some(v) = saved.get(s.name()) {
                s.restore(v);
            }
        }
        let mut wsl = crate::wsl::Readers::new(state_path.with_file_name("wsl"));
        let mut projects = Lookups::new();
        let mut saved_text = String::new();
        let mut saved_at = Instant::now() - SAVE_EVERY;
        let mut sessions_saved = Instant::now();
        let (mut health, mut health_at) = (BTreeMap::<&'static str, Health>::new(), Instant::now());
        loop {
            wsl.refresh(&saved);
            let mut reported = false;
            for s in srcs.iter_mut().chain(wsl.running()) {
                let found = s.poll();
                reported |= !found.is_empty();
                // Read after the poll: anything it found was written before this, so a folder
                // excluded in the meantime is already on the list.
                let ex = excluded.current();
                for f in found {
                    if let (Some(session), Some(cwd)) = (f.kind.session(), f.cwd.as_deref()) {
                        sessions.note(session, cwd);
                    }
                    let harness = s.harness_of(&f);
                    let turn_ended = matches!(f.kind, Kind::ReplyDone { .. }).then(|| claude_dir(harness, &f.kind));
                    if let Some(e) = event_of(f, harness, &ex, &mut projects, &watch) {
                        let _ = tx.send(Msg::Event(e));
                    }
                    if let Some(claude) = turn_ended {
                        shadow.nudge(claude);
                    }
                }
                let h = s.health();
                if h != Health::default() {
                    let harness = s.harness();
                    let add = |to: &mut Health| {
                        to.read += h.read;
                        to.unreadable += h.unreadable;
                    };
                    add(health.entry(harness).or_default());
                    status::set(&status, |st| add(st.readers.entry(harness).or_default()));
                }
            }
            if health_at.elapsed() >= HEALTH_EVERY {
                for (harness, h) in std::mem::take(&mut health) {
                    let mut e = Event::new(now(), None, Kind::Reader { read: h.read, unreadable: h.unreadable });
                    e.harness = Some(harness.to_string());
                    let _ = tx.send(Msg::Event(e));
                }
                health_at = Instant::now();
            }
            // What was just reported is saved as read right away, or a restart within the minute would report it again.
            if reported || saved_at.elapsed() >= SAVE_EVERY {
                // A reader for a distro that hasn't run since kairosd started keeps where it was.
                let mut state: Map<String, Value> =
                    saved.as_object().into_iter().flatten().filter(|(k, _)| k.contains("@wsl:")).map(|(k, v)| (k.clone(), v.clone())).collect();
                state.extend(srcs.iter().chain(wsl.all()).map(|s| (s.name().to_string(), s.state())));
                let text = Value::Object(state).to_string();
                if text != saved_text {
                    save(&state_path, &text);
                    saved_text = text;
                }
                saved_at = Instant::now();
            }
            if sessions_saved.elapsed() >= SAVE_EVERY {
                sessions.save();
                sessions_saved = Instant::now();
            }
            // Writes only when a folder was added or seen again, and the hook reads the file for each prompt.
            save_editor_folders();
            thread::sleep(EVERY);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn a_session_in_an_excluded_folder_records_nothing() {
        let (base, a, ab) = repos("excluded");
        kairos_core::exclude::add(&base, &a).unwrap();
        let ex = kairos_core::exclude::load(&base).unwrap();
        let (watch, roots) = std::sync::mpsc::channel();
        let mut cache = Lookups::new();
        let session = || "s1".to_string();
        let kinds = |file: &Path| {
            vec![
                Kind::Prompt { words: 12, pasted: false, model: None, session: session(), shape: None, version: None, via: None, permissions: None, text_hash: None, sent: None },
                Kind::AgentStart { session: session() },
                Kind::ReplyDone { session: session(), reply_words: 40, tools: 2, files_changed: 1, model: None },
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

    // A visible folder in the real home, where the plain-folder rule looks. Removed when dropped.
    struct Home(PathBuf);

    impl Home {
        fn new(tag: &str, dirs: &[&str]) -> Home {
            let home = dirs::home_dir().unwrap().join(format!("kairos-plain-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&home);
            for dir in dirs {
                fs::create_dir_all(home.join(dir)).unwrap();
            }
            Home(home)
        }

        fn id(&self) -> String {
            self.0.file_name().unwrap().to_string_lossy().into_owned()
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn prompt_kind() -> Kind {
        Kind::Prompt { words: 12, pasted: false, model: None, session: "s".into(), shape: None, version: None, via: None, permissions: None, text_hash: None, sent: None }
    }

    fn found(cwd: &Path, kind: Kind) -> Found {
        Found { ts: 1.0, cwd: Some(cwd.to_path_buf()), kind }
    }

    #[test]
    fn a_session_in_a_plain_folder_is_that_folder_and_it_is_noted_not_watched() {
        let home = Home::new("session", &["a/b"]);
        let elsewhere = Home::new("elsewhere", &["x"]);
        let ex = Exclusions::default();
        let (watch, roots) = std::sync::mpsc::channel();
        let mut cache = Lookups::new();
        let edit = Kind::AgentEdit { session: "s".into(), path: elsewhere.0.join("x/y.txt").to_string_lossy().into_owned(), added: 1, removed: 0 };
        let reply = Kind::ReplyDone { session: "s".into(), reply_words: 4, tools: 0, files_changed: 0, model: None };
        let start = Kind::AgentStart { session: "s".into() };
        for (kind, id) in [(prompt_kind(), home.id()), (reply, home.id()), (start, home.id()), (edit, elsewhere.id())] {
            let e = event_of(found(&home.0.join("a/b"), kind), "claude-code", &ex, &mut cache, &watch).unwrap();
            assert_eq!(e.project.as_deref(), Some(id.as_str()));
            assert!(matches!(roots.try_recv(), Ok(Watch::Seen(..))), "a plain folder is never watched");
        }
        assert!(roots.try_recv().is_err());
        let again = event_of(found(&home.0.join("a"), prompt_kind()), "codex", &ex, &mut Lookups::new(), &watch).unwrap();
        assert_eq!(again.project, Some(home.id()), "the same name after a restart, and from another folder in it");
    }

    #[test]
    fn a_session_prompt_and_its_edits_in_one_plain_folder_share_one_id() {
        let home = Home::new("same", &["deep/er"]);
        let ex = Exclusions::default();
        let (watch, _roots) = std::sync::mpsc::channel();
        let mut cache = Lookups::new();
        let file = home.0.join("deep/notes.txt").to_string_lossy().into_owned();
        let edit = Kind::AgentEdit { session: "s".into(), path: file, added: 1, removed: 0 };
        let prompt = event_of(found(&home.0.join("deep/er"), prompt_kind()), "claude-code", &ex, &mut cache, &watch).unwrap();
        let edited = event_of(found(&home.0, edit), "claude-code", &ex, &mut cache, &watch).unwrap();
        assert_eq!(prompt.project, Some(home.id()));
        assert_eq!(prompt.project, edited.project);
    }

    #[test]
    fn code_folders_and_holders_are_no_session_project() {
        let ex = Exclusions::default();
        let (watch, roots) = std::sync::mpsc::channel();
        let home = dirs::home_dir().unwrap();
        let mut cache = Lookups::new();
        for dir in [home.clone(), home.join("Projects"), home.join("Documents"), home.join("code")] {
            let e = event_of(found(&dir, prompt_kind()), "claude-code", &ex, &mut cache, &watch).unwrap();
            assert_eq!(e.project, None, "{dir:?}");
        }
        assert!(roots.try_recv().is_err());
    }

    fn save_event(ts: f64) -> Event {
        let kind = Kind::Heartbeat { at: ts, editor: Some("vscode".into()), language: None, category: None, path: Some("a.rs".into()), write: true, ai_lines: None, human_lines: None, cursor: None };
        Event::new(ts, Some("o/r".into()), kind)
    }

    // o/r open in the editor and scrolled for ten minutes while an agent works from t = 30 to 600 in `cwd`.
    fn editing_in_o_r(cwd: &Path, with_save: bool) -> (Option<String>, f64) {
        use kairos_core::credit::{credit_v13, CreditClass};
        let ex = Exclusions::default();
        let (watch, _roots) = std::sync::mpsc::channel();
        let mut cache = Lookups::new();
        let mut events = vec![Event::new(0.0, Some("o/r".into()), Kind::Focus { class: kairos_core::event::Class::Editor, app: None, testing: None })];
        for m in 1..=10 {
            events.push(Event::new(60.0 * f64::from(m), None, Kind::Present { input: Some("f".repeat(15)), keys: None, injected: None }));
        }
        let at = |ts: f64, kind: Kind| Found { ts, cwd: Some(cwd.to_path_buf()), kind };
        let reply = Kind::ReplyDone { session: "s".into(), reply_words: 0, tools: 0, files_changed: 0, model: None };
        let turn: Vec<Event> = [at(30.0, prompt_kind()), at(600.0, reply)].into_iter().filter_map(|f| event_of(f, "claude-code", &ex, &mut cache, &watch)).collect();
        let project = turn[0].project.clone();
        events.extend(turn);
        events.extend(with_save.then(|| save_event(200.0)));
        let credits = credit_v13(&events);
        let secs = credits.iter().filter(|c| c.class == CreditClass::Editing).map(|c| (c.end.min(600.0) - c.start.max(30.0)).max(0.0)).sum();
        (project, secs)
    }

    #[test]
    fn an_agent_in_a_folder_holding_the_open_project_still_gates_its_editor_time() {
        let work = Home::new("parent", &["o/.git", "notes"]);
        let play = Home::new("plain", &["x"]);
        let (project, editing) = editing_in_o_r(&work.0.join("notes"), false);
        assert_eq!((project, editing), (None, 0.0), "scrolling while it works is watching");
        let (project, _) = editing_in_o_r(&play.0.join("x"), false);
        assert_eq!(project, Some(play.id()), "a plain folder with nothing inside is named");
        let (_, saved) = editing_in_o_r(&work.0.join("notes"), true);
        assert_eq!(saved, 240.0, "a save of their own still vouches for two minutes either side");
    }
}
