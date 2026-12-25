use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use kairos_core::event::{Cursor, Event, Kind, MAX_PATH_LEN};
use kairos_core::exclude::Exclusions;
use kairos_core::project::Project;
use kairos_core::wakatime::{self, editor, from_agent, from_agent_plugin, Released, Upstream};
use reqwest::blocking::Client;
use reqwest::header::{HeaderName, HeaderValue, ACCEPT, AUTHORIZATION, USER_AGENT};
use reqwest::redirect::Policy;
use serde_json::{json, Value};

use crate::diag::diag;
use crate::http::Fresh;
use crate::now;

const RECHECK: Duration = Duration::from_secs(30);
/// Checks in a row the API port has been someone else's before the config is given back: about two minutes, longer than
/// kairosd takes to bind it again after its listener stops.
const PARK_AFTER: u32 = 4;

/// wakatime-cli sends at most a few dozen at once; more than this is a plugin gone wrong.
const MAX_HEARTBEATS: usize = 1000;
const MAX_TEXT: usize = 100;
/// An editor sends its write heartbeat within moments of writing the file.
const SAVED_SECS: f64 = 10.0;

/// Keeps the WakaTime config Kairos holds pointed at Kairos when another setup or a plugin's sign-in changes it, so
/// heartbeats keep coming here and go on with whatever was written. While another program has the API port (`bound` is
/// false) the config is given back instead, and taken again once the port is kairosd's.
pub fn keep(data: PathBuf, bound: Arc<AtomicBool>) {
    let _ = thread::Builder::new().name("wakatime".into()).spawn(move || {
        let mut failed = None;
        let mut busy = 0;
        // The port opens a moment after this starts, and a config given back at Quit shouldn't wait a whole RECHECK for it.
        for _ in 0..50 {
            if bound.load(Ordering::Relaxed) {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        loop {
            if !bound.load(Ordering::Relaxed) {
                busy += 1;
                if busy == PARK_AFTER {
                    match wakatime::park(&data) {
                        Ok(Some(Released::Restored(p))) => {
                            diag!("kairosd: another program has port {}, gave {} back its earlier settings until it is free", kairos_core::paths::API_PORT, p.display())
                        }
                        Ok(_) => {}
                        Err(e) => diag!("kairosd: could not give back the WakaTime config: {e:#}"),
                    }
                }
                thread::sleep(RECHECK);
                continue;
            }
            busy = 0;
            match wakatime::unpark(&data) {
                Ok(Some(p)) => diag!("kairosd: {} sends editor heartbeats to Kairos again", p.display()),
                Ok(None) => {}
                Err(e) => diag!("kairosd: could not take the WakaTime config back: {e:#}"),
            }
            match wakatime::repoint(&data, now()) {
                Ok(Some(s)) => {
                    let hosts = wakatime::hosts(&data).join(" and ");
                    let on = if hosts.is_empty() { hosts } else { format!(", passing heartbeats on to {hosts}") };
                    diag!("kairosd: {} was changed to send editor heartbeats elsewhere, pointed it back at Kairos{on}", s.config.display());
                    failed = None;
                }
                Ok(None) => failed = None,
                Err(e) => {
                    let why = format!("{e:#}");
                    if failed.as_ref() != Some(&why) {
                        diag!("kairosd: could not check the WakaTime config: {why}");
                        failed = Some(why);
                    }
                }
            }
            thread::sleep(RECHECK);
        }
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// From the person's editor plugins and agent hooks, passed on to where they send.
    Relay,
    /// From the person's wakatime-cli run by kairosd with AI sync on (see `shadow`), never sent anywhere.
    Shadow,
}

/// The events for a request's heartbeats (one object or a list of them), and the answer
/// wakatime-cli expects for each, in order. Heartbeats made from agents' logs become `AiHeartbeat`s,
/// filed under the project of the file, else of the folder their session ran in (`session`), and
/// dropped when that folder is excluded. Editor heartbeats only count when relayed. Heartbeats for
/// files in an excluded folder are answered as stored, so wakatime-cli doesn't queue them again, and
/// dropped. A relayed agent heartbeat from an excluded folder still reaches Hackatime, so only its
/// time is kept, for program reads that add Hackatime time to leave it out.
pub fn heartbeats(
    body: &Value,
    user_agent: Option<&str>,
    via: Via,
    project: impl Fn(&Path) -> Option<Project>,
    session: impl Fn(&str) -> Option<PathBuf>,
    ex: &Exclusions,
) -> (Vec<Event>, Vec<Value>) {
    let list = match body {
        Value::Array(list) => list.as_slice(),
        one => std::slice::from_ref(one),
    };
    let mut events = Vec::new();
    let answers = list
        .iter()
        .enumerate()
        .map(|(i, h)| match heartbeat(h, user_agent, via, &project, &session, ex) {
            Ok(_) if i >= MAX_HEARTBEATS => json!([{ "error": "too many heartbeats in one request" }, 400]),
            Ok(e) => {
                events.extend(e);
                json!([{ "data": { "id": format!("{i}"), "time": h["time"] } }, 201])
            }
            Err(message) => json!([{ "error": message }, 400]),
        })
        .collect();
    (events, answers)
}

fn heartbeat(
    h: &Value,
    user_agent: Option<&str>,
    via: Via,
    project: &impl Fn(&Path) -> Option<Project>,
    session: &impl Fn(&str) -> Option<PathBuf>,
    ex: &Exclusions,
) -> Result<Option<Event>, &'static str> {
    let at = h.get("time").and_then(Value::as_f64).filter(|t| t.is_finite() && *t > 0.0).ok_or("missing time")?;
    let user_agent = h.get("user_agent").and_then(Value::as_str).or(user_agent);
    let agent = from_agent(h) || user_agent.is_some_and(from_agent_plugin);
    if !agent && via == Via::Shadow {
        return Ok(None);
    }
    let ran_in = h.get("ai_session").and_then(Value::as_str).filter(|_| agent).and_then(session);
    let excluded = || {
        let kind = Kind::AiHeartbeat { at, sent: true, agent: None, path: None, language: None, write: false, ai_lines: None };
        Ok((agent && via == Via::Relay).then(|| Event::new(now(), None, kind)))
    };
    if ran_in.as_deref().is_some_and(|cwd| ex.covers(cwd)) {
        return excluded();
    }
    let text = |k: &str| {
        let s: String = h.get(k)?.as_str()?.trim().chars().filter(|c| !c.is_control()).take(MAX_TEXT).collect();
        (!s.is_empty()).then_some(s)
    };
    let file = h.get("type").and_then(Value::as_str).is_none_or(|t| t == "file");
    let entity = h.get("entity").and_then(Value::as_str).filter(|_| file).map(Path::new).filter(|p| p.is_absolute());
    if entity.is_some_and(|p| ex.covers(p)) {
        return excluded();
    }
    let found = entity.and_then(|p| Some((project(p)?, p)));
    let path = found
        .as_ref()
        .and_then(|(proj, p)| p.strip_prefix(&proj.root).ok())
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
        .filter(|rel| !rel.is_empty() && rel.len() <= MAX_PATH_LEN);
    let lines = |k: &str| h.get(k).and_then(Value::as_i64);
    let write = h.get("is_write").and_then(Value::as_bool).unwrap_or(false);
    if agent {
        let id = match (found, entity, ran_in) {
            (Some((proj, _)), _, _) => Some(proj.id),
            (None, None, Some(cwd)) => project(&cwd).map(|p| p.id),
            _ => None,
        };
        let kind = Kind::AiHeartbeat {
            at,
            sent: via == Via::Relay,
            agent: user_agent.and_then(wakatime::agent),
            path,
            language: text("language"),
            write,
            ai_lines: lines("ai_line_changes"),
        };
        return Ok(Some(Event::new(now(), id, kind)));
    }
    let spot = |k: &str| h.get(k).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok());
    let cursor = Cursor { line: spot("lineno"), column: spot("cursorpos"), lines: spot("lines") };
    let kind = Kind::Heartbeat {
        at,
        editor: user_agent.and_then(editor),
        language: text("language"),
        category: text("category"),
        path,
        write: write && !unchanged(entity, at),
        ai_lines: lines("ai_line_changes"),
        human_lines: lines("human_line_changes"),
        cursor: (cursor != Cursor::default()).then_some(cursor),
    };
    Ok(Some(Event::new(now(), found.map(|(proj, _)| proj.id), kind)))
}

// VS Code's plugin sends a write heartbeat for the file in front whatever VS Code saved (its settings, another tab), so a
// file last changed on disk more than SAVED_SECS before it wasn't the one saved.
fn unchanged(file: Option<&Path>, at: f64) -> bool {
    let changed = file.and_then(|f| f.metadata().ok()?.modified().ok()?.duration_since(UNIX_EPOCH).ok());
    changed.is_some_and(|c| c.as_secs_f64() < at - SAVED_SECS)
}

/// The folders the editor plugins have open: wakatime-cli counts the slashes in the folder it named the project after.
pub fn editor_folders(body: &Value) -> Vec<PathBuf> {
    let list = match body {
        Value::Array(list) => list.as_slice(),
        one => std::slice::from_ref(one),
    };
    list.iter().take(MAX_HEARTBEATS).filter_map(editor_folder).collect()
}

fn editor_folder(h: &Value) -> Option<PathBuf> {
    if from_agent(h) || h.get("type").and_then(Value::as_str).is_some_and(|t| t != "file") {
        return None;
    }
    let name = h.get("project")?.as_str().filter(|n| !n.is_empty())?;
    let slashes = usize::try_from(h.get("project_root_count")?.as_u64()?).ok()?;
    let entity = h.get("entity")?.as_str().filter(|e| Path::new(e).is_absolute())?;
    let end = entity.char_indices().filter(|&(_, c)| c == '/' || (cfg!(windows) && c == '\\')).nth(slashes.checked_sub(1)?)?.0;
    let folder = PathBuf::from(&entity[..end]);
    (folder.file_name()? == name).then_some(folder)
}

pub fn today(secs: f64) -> Value {
    let secs = secs.max(0.0);
    let whole = secs as u64;
    let (hours, minutes) = (whole / 3600, whole % 3600 / 60);
    let unit = |n: u64, one: &str| format!("{n} {one}{}", if n == 1 { "" } else { "s" });
    let text = match (hours, minutes) {
        (0, m) => unit(m, "min"),
        (h, 0) => unit(h, "hr"),
        (h, m) => format!("{} {}", unit(h, "hr"), unit(m, "min")),
    };
    json!({
        "data": {
            "grand_total": {
                "decimal": format!("{:.2}", secs / 3600.0),
                "digital": format!("{hours}:{minutes:02}"),
                "hours": hours,
                "minutes": minutes,
                "text": text,
                "total_seconds": secs,
            },
            "categories": [],
        }
    })
}

/// Plugins ask about once a minute per editor window.
const TODAY_FOR: Duration = Duration::from_secs(60);
const MAX_TODAY_BODY: u64 = 64 * 1024;

/// The status bar answer from the server the person's WakaTime config used before Kairos, as it gave it, so plugins
/// keep showing what that server shows (Hackatime adds the daily goal there and words it the person's way). Asked at
/// most once a minute, failures included, so a server that hangs can't keep the API's workers busy.
#[derive(Default)]
pub struct Today {
    client: Mutex<Option<Fresh>>,
    last: Mutex<Option<(Instant, Upstream, Option<Value>)>>,
}

impl Today {
    pub fn ask(&self, to: &Upstream, user_agent: Option<&str>, timezone: Option<&str>) -> Option<Value> {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, from, answer)) = last.as_ref() {
            if from == to && at.elapsed() < TODAY_FOR {
                return answer.clone();
            }
        }
        let answer = match self.fetch(to, user_agent, timezone) {
            Ok(answer) => Some(answer),
            Err(why) => {
                if !matches!(last.as_ref(), Some((_, from, None)) if from == to) {
                    diag!("kairosd: status bar: {} {why}", to.host());
                }
                None
            }
        };
        *last = Some((Instant::now(), to.clone(), answer.clone()));
        answer
    }

    fn fetch(&self, to: &Upstream, user_agent: Option<&str>, timezone: Option<&str>) -> Result<Value, String> {
        let mut slot = self.client.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Fresh::new(today_client).ok();
        }
        let fresh = slot.as_mut().ok_or("has no http client")?;
        let mut auth = HeaderValue::from_str(&format!("Basic {}", BASE64.encode(&to.key))).map_err(|_| "the saved api key can't be used")?;
        auth.set_sensitive(true);
        let mut request = fresh
            .get()
            .get(format!("{}/users/current/statusbar/today", to.url))
            .header(AUTHORIZATION, auth)
            .header(ACCEPT, "application/json");
        for (name, value) in [(USER_AGENT, user_agent), (HeaderName::from_static("timezone"), timezone)] {
            if let Some(value) = value.and_then(|v| HeaderValue::from_str(v).ok()) {
                request = request.header(name, value);
            }
        }
        let res = request.send().map_err(|e| {
            if e.is_connect() || e.is_timeout() {
                fresh.mark();
            }
            e.without_url().to_string()
        })?;
        if !res.status().is_success() {
            return Err(format!("answered {}", res.status()));
        }
        let mut body = Vec::new();
        res.take(MAX_TODAY_BODY + 1).read_to_end(&mut body).map_err(|e| e.to_string())?;
        if body.len() as u64 > MAX_TODAY_BODY {
            return Err("answered too much".into());
        }
        serde_json::from_slice::<Value>(&body).ok().filter(Value::is_object).ok_or_else(|| "answered something other than json".into())
    }
}

fn today_client() -> reqwest::Result<Client> {
    Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(Policy::none())
        .user_agent(concat!("kairosd/", env!("CARGO_PKG_VERSION")))
        .build()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn abs(path: &str) -> String {
        format!("{}{path}", if cfg!(windows) { "C:" } else { "" })
    }

    fn project(p: &Path) -> Option<Project> {
        let root = PathBuf::from(abs("/w/kairos"));
        p.starts_with(&root).then(|| Project { id: "ObayM/kairos".into(), root })
    }

    fn kinds(events: &[Event]) -> Vec<(Option<&str>, &Kind)> {
        events.iter().map(|e| (e.project.as_deref(), &e.kind)).collect()
    }

    #[test]
    fn the_status_bar_reads_the_proxy_setting_again_after_a_dead_one() {
        use std::io::Write;
        use std::net::TcpListener;

        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut stream in server.incoming().flatten() {
                let _ = stream.read(&mut [0; 4096]);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}");
            }
        });
        let dead = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        // The system proxy as it is each time a client is built: left on with nothing behind it, then turned off.
        let on = AtomicBool::new(true);
        let fresh = Fresh::new(move || {
            let direct = Client::builder().no_proxy();
            match on.swap(false, Ordering::Relaxed) {
                true => direct.proxy(reqwest::Proxy::all(format!("http://{dead}"))?).build(),
                false => direct.build(),
            }
        });
        let today = Today { client: Mutex::new(fresh.ok()), ..Today::default() };
        let to = Upstream { url, key: "k".into() };
        assert_eq!(today.ask(&to, None, None), None);
        // A minute later.
        *today.last.lock().unwrap() = None;
        assert_eq!(today.ask(&to, None, None), Some(json!({})));
    }

    #[test]
    fn heartbeats_become_events_with_paths_from_the_project() {
        let body = json!([
            {
                "entity": abs("/w/kairos/src/main.rs"), "type": "file", "time": 1_700_000_000.5, "category": "coding",
                "language": "Rust", "is_write": true, "project": "kairos", "branch": "main", "lineno": 4,
                "cursorpos": 17, "lines": 120, "human_line_changes": 3, "ai_line_changes": 12,
                "user_agent": "wakatime/v1.102.1 (linux-6.8.0-x86_64) go1.22.5 vscode/1.95.0 vscode-wakatime/24.6.2"
            },
            { "entity": abs("/home/a/notes.txt"), "type": "file", "time": 1_700_000_001.0 },
            { "entity": "github.com", "type": "domain", "time": 1_700_000_002.0, "category": "browsing" },
            { "entity": abs("/w/kairos/a.rs") },
            { "entity": abs("/w/kairos/b.rs"), "type": "file", "category": "ai coding", "time": 1_700_000_004.0 },
            {
                "entity": "Claude 0505d47f", "type": "app", "category": "ai coding", "time": 1_700_000_003.0, "project": "kairos",
                "ai_session": "0505d47f", "ai_input_tokens": 648, "ai_output_tokens": 456,
                "user_agent": "wakatime/v2.28.4 (linux-7.2.4-x86_64) go1.27.3 opus/5-5 claude-code/2.1.317"
            },
            {
                "entity": abs("/w/kairos/src/lib.rs"), "type": "file", "category": "ai coding", "time": 1_700_000_005.0,
                "ai_session": "0505d47f", "ai_line_changes": 40,
                "user_agent": "wakatime/v2.28.4 (linux-7.2.4-x86_64) go1.27.3 opus/5-5 claude-code/2.1.317"
            },
        ]);
        let (events, answers) = heartbeats(&body, Some("wakatime/v1 (x) go1 zed/1 zed-wakatime/1"), Via::Relay, project, |_| None, &Exclusions::default());
        let beat = |at, category: Option<&str>| Kind::Heartbeat {
            at,
            editor: Some("zed".into()),
            language: None,
            category: category.map(String::from),
            path: None,
            write: false,
            ai_lines: None,
            human_lines: None,
            cursor: None,
        };
        let first = Kind::Heartbeat {
            at: 1_700_000_000.5,
            editor: Some("vscode".into()),
            language: Some("Rust".into()),
            category: Some("coding".into()),
            path: Some("src/main.rs".into()),
            write: true,
            ai_lines: Some(12),
            human_lines: Some(3),
            cursor: Some(Cursor { line: Some(4), column: Some(17), lines: Some(120) }),
        };
        let beside = Kind::Heartbeat {
            at: 1_700_000_004.0,
            editor: Some("zed".into()),
            language: None,
            category: Some("ai coding".into()),
            path: Some("b.rs".into()),
            write: false,
            ai_lines: None,
            human_lines: None,
            cursor: None,
        };
        let app = Kind::AiHeartbeat { at: 1_700_000_003.0, sent: true, agent: Some("claude-code".into()), path: None, language: None, write: false, ai_lines: None };
        let edit = Kind::AiHeartbeat {
            at: 1_700_000_005.0,
            sent: true,
            agent: Some("claude-code".into()),
            path: Some("src/lib.rs".into()),
            language: None,
            write: false,
            ai_lines: Some(40),
        };
        assert_eq!(
            kinds(&events),
            [
                (Some("ObayM/kairos"), &first),
                (None, &beat(1_700_000_001.0, None)),
                (None, &beat(1_700_000_002.0, Some("browsing"))),
                (Some("ObayM/kairos"), &beside),
                (None, &app),
                (Some("ObayM/kairos"), &edit),
            ],
            "files outside projects and other entities keep no path, editor heartbeats stay whatever their category, \
             and agents' are kept apart, under no project while their session is unknown"
        );
        assert_eq!(answers[0], json!([{ "data": { "id": "0", "time": 1_700_000_000.5 } }, 201]));
        assert_eq!(answers[3], json!([{ "error": "missing time" }, 400]));
        assert_eq!(answers[5], json!([{ "data": { "id": "5", "time": 1_700_000_003.0 } }, 201]));
        assert_eq!(answers[6][1], 201);
        let line = serde_json::to_string(&events[1]).unwrap();
        assert!(!line.contains("notes") && !line.contains("/home"), "{line}");
    }

    #[test]
    fn what_wakatime_cli_would_have_sent_is_kept_apart_from_what_it_sent() {
        let ua = "wakatime/v2.28.4 (linux-7.2.4-x86_64) go1.27.3 opus/5-5 claude-code/2.1.317";
        let body = json!([
            { "entity": abs("/w/kairos/src/a.rs"), "type": "file", "time": 1.0, "is_write": true, "language": "Rust" },
            { "entity": "Claude s1", "type": "app", "category": "ai coding", "time": 2.0, "ai_session": "s1", "user_agent": ua },
            { "entity": abs("/w/kairos/src/b.rs"), "type": "file", "time": 3.0, "ai_session": "s1", "is_write": true, "ai_line_changes": 7, "user_agent": ua },
            { "entity": "Claude s2", "type": "app", "time": 4.0, "ai_session": "s2", "user_agent": ua },
            { "entity": abs("/w/kairos/src/c.rs"), "type": "file", "time": 5.0, "ai_session": "s2", "user_agent": ua },
            { "entity": "Claude s3", "type": "app", "time": 6.0, "ai_session": "s3", "user_agent": ua },
        ]);
        let ran_in = |s: &str| match s {
            "s1" => Some(PathBuf::from(abs("/w/kairos/src"))),
            "s2" => Some(PathBuf::from(abs("/w/kairos/secret/tool"))),
            _ => None,
        };
        let ex = Exclusions { roots: vec![PathBuf::from(abs("/w/kairos/secret"))] };
        let (events, answers) = heartbeats(&body, None, Via::Shadow, project, ran_in, &ex);
        assert!(answers.iter().all(|a| a[1] == 201));
        let ai = |at, path: Option<&str>, write, ai_lines| Kind::AiHeartbeat {
            at,
            sent: false,
            agent: Some("claude-code".into()),
            path: path.map(String::from),
            language: None,
            write,
            ai_lines,
        };
        assert_eq!(
            kinds(&events),
            [
                (Some("ObayM/kairos"), &ai(2.0, None, false, None)),
                (Some("ObayM/kairos"), &ai(3.0, Some("src/b.rs"), true, Some(7))),
                (None, &ai(6.0, None, false, None)),
            ],
            "an editor's heartbeat never comes this way, a session's own goes to its folder's project, and nothing from a session in an excluded folder"
        );

        let (relayed, _) = heartbeats(&body, None, Via::Relay, project, ran_in, &ex);
        assert!(matches!(relayed[0].kind, Kind::Heartbeat { write: true, .. }));
        assert!(relayed[1..].iter().all(|e| matches!(e.kind, Kind::AiHeartbeat { sent: true, .. })));
        let bare = |at| Kind::AiHeartbeat { at, sent: true, agent: None, path: None, language: None, write: false, ai_lines: None };
        assert_eq!(
            kinds(&relayed)[3..5],
            [(None, &bare(4.0)), (None, &bare(5.0))],
            "Hackatime still gets a session's heartbeats from an excluded folder, so their times alone are kept"
        );
        assert_eq!(relayed.len(), 6);
    }

    #[test]
    fn one_heartbeat_or_too_many() {
        let (events, answers) = heartbeats(&json!({ "entity": abs("/w/kairos/x"), "time": 5.0 }), None, Via::Relay, project, |_| None, &Exclusions::default());
        assert_eq!((events.len(), answers.len()), (1, 1));
        assert!(matches!(&events[0].kind, Kind::Heartbeat { editor: None, path: Some(p), .. } if p == "x"));
        let many: Vec<Value> = (0..MAX_HEARTBEATS + 2).map(|i| json!({ "time": 1.0 + i as f64 })).collect();
        let (events, answers) = heartbeats(&Value::Array(many), None, Via::Relay, project, |_| None, &Exclusions::default());
        assert_eq!(events.len(), MAX_HEARTBEATS);
        assert_eq!(answers.iter().filter(|a| a[1] == 400).count(), 2);
    }

    #[test]
    fn an_agents_own_wakatime_plugin_is_not_the_person() {
        let beat = |ua: &str| {
            let body = json!([{ "entity": abs("/w/kairos/bun.lock"), "type": "file", "category": "coding", "time": 1.0, "is_write": true, "user_agent": ua }]);
            heartbeats(&body, None, Via::Relay, project, |_| None, &Exclusions::default()).0.remove(0)
        };
        let agent = beat("wakatime/v1.118.0 (linux-6.8.0) go1.24.4 claude-code/2.1.319 claude-code-wakatime/3.1.6");
        let kind = Kind::AiHeartbeat { at: 1.0, sent: true, agent: Some("claude-code".into()), path: Some("bun.lock".into()), language: None, write: true, ai_lines: None };
        assert_eq!((agent.project.as_deref(), agent.kind), (Some("ObayM/kairos"), kind));
        for ua in ["wakatime/v1 (x) go1 vscode/1.95.0 vscode-wakatime/24.6.2", "wakatime/v1 (x) go1 cursor/1.0 cursor-wakatime/24.6.2"] {
            assert_eq!(beat(ua).kind.name(), "heartbeat", "{ua}");
        }
    }

    #[test]
    fn a_write_heartbeat_for_a_file_unchanged_on_disk_is_no_save() {
        let dir = std::env::temp_dir().join(format!("kairos-waka-save-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("notes.md");
        std::fs::write(&file, "# notes\n").unwrap();
        let changed = 1_700_000_000.0;
        std::fs::File::options().write(true).open(&file).unwrap().set_modified(UNIX_EPOCH + Duration::from_secs_f64(changed)).unwrap();
        let saved = |entity: &Path, at: f64| {
            let body = json!({ "entity": entity.to_string_lossy(), "type": "file", "time": at, "is_write": true });
            let (events, _) = heartbeats(&body, None, Via::Relay, |_| None, |_| None, &Exclusions::default());
            matches!(events[0].kind, Kind::Heartbeat { write: true, .. })
        };
        assert!(saved(&file, changed + 1.0));
        assert!(!saved(&file, changed + 80.0), "VS Code saved its settings with notes.md in front");
        assert!(saved(&dir.join("gone.md"), changed + 80.0), "nothing on disk says otherwise");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn editor_folders_come_from_the_slashes_wakatime_cli_counted() {
        let file = abs("/home/ada/Documents/mygame/src/main.py");
        let beat = |project: &str, count: u64| json!({ "entity": file, "type": "file", "project": project, "project_root_count": count, "time": 1.0 });
        let body = json!([
            beat("mygame", 5),
            beat("src", 5),
            beat("", 5),
            beat("mygame", 0),
            beat("mygame", 40),
            { "entity": file, "type": "file", "project": "mygame", "time": 1.0 },
            { "entity": "main.py", "type": "file", "project": "mygame", "project_root_count": 1, "time": 1.0 },
            { "entity": file, "type": "file", "project": "mygame", "project_root_count": 5, "ai_session": "s1", "time": 1.0 },
            { "entity": abs("/home/ada/site"), "type": "app", "project": "site", "project_root_count": 3, "time": 1.0 },
        ]);
        assert_eq!(editor_folders(&body), vec![PathBuf::from(abs("/home/ada/Documents/mygame"))]);
        #[cfg(windows)]
        assert_eq!(
            editor_folders(&json!({ "entity": r"C:\Users\Ada\Documents\mygame\main.py", "project": "mygame", "project_root_count": 5, "time": 1.0 })),
            vec![PathBuf::from(r"C:\Users\Ada\Documents\mygame")]
        );
    }

    #[test]
    fn heartbeats_for_files_in_an_excluded_folder_are_answered_and_dropped() {
        let ex = Exclusions { roots: vec![PathBuf::from(abs("/w/kairos/secret"))] };
        let body = json!([
            { "entity": abs("/w/kairos/secret/keys.rs"), "type": "file", "time": 1.0 },
            { "entity": abs("/w/kairos/secret"), "type": "file", "time": 2.0 },
            { "entity": abs("/w/kairos/secrets/a.rs"), "type": "file", "time": 3.0 },
            { "entity": abs("/w/kairos/src/a.rs"), "type": "file", "time": 4.0 },
        ]);
        let (events, answers) = heartbeats(&body, None, Via::Relay, project, |_| None, &ex);
        let at: Vec<f64> = events.iter().filter_map(|e| match &e.kind {
            Kind::Heartbeat { at, .. } => Some(*at),
            _ => None,
        }).collect();
        assert_eq!(at, [3.0, 4.0]);
        assert!(answers.iter().all(|a| a[1] == 201));
        assert_eq!(answers[0], json!([{ "data": { "id": "0", "time": 1.0 } }, 201]));
        let all = serde_json::to_string(&events).unwrap();
        assert!(!all.contains("keys.rs"), "{all}");

        let ua = "wakatime/v1.0 (linux) claude-code/2.1.0";
        let agent = json!([{ "entity": abs("/w/kairos/secret/keys.rs"), "type": "file", "time": 7.0, "ai_session": "s1", "user_agent": ua, "language": "Rust" }]);
        let (shadow, _) = heartbeats(&agent, None, Via::Shadow, project, |_| None, &ex);
        assert!(shadow.is_empty(), "a shadow heartbeat never reaches Hackatime");
        let (relayed, _) = heartbeats(&agent, None, Via::Relay, project, |_| None, &ex);
        let all = serde_json::to_string(&relayed).unwrap();
        assert!(!all.contains("keys.rs") && !all.contains("Rust") && !all.contains("claude"), "{all}");
        assert!(matches!(&relayed[..], [Event { project: None, kind: Kind::AiHeartbeat { at, sent: true, .. }, .. }] if *at == 7.0));
    }

    #[test]
    fn today_reads_like_wakatime() {
        let text = |s: f64| today(s)["data"]["grand_total"]["text"].as_str().unwrap().to_string();
        assert_eq!([text(0.0), text(59.0), text(60.0), text(3600.0), text(3660.0), text(9000.0)], [
            "0 mins", "0 mins", "1 min", "1 hr", "1 hr 1 min", "2 hrs 30 mins"
        ]);
        assert_eq!(today(9000.0)["data"]["grand_total"]["digital"], "2:30");
    }
}
