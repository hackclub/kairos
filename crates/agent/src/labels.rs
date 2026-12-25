//! Prompt labels, experimental and opt-in. A labeled prompt is kept in labels.jsonl on this computer (with a preview
//! for `kairos labels`), and only its flags go to the server, while the person has labels on.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use kairos_core::account::{self, Account};
use kairos_core::event::{Event, Kind};
use kairos_core::labels::{self, read_rows, try_read_rows, Labels, Row, ROWS_FILE};
use reqwest::blocking::{Client, RequestBuilder};
use reqwest::StatusCode;
use serde_json::{json, Value};

use crate::diag::diag;
use crate::godot;
use crate::http::{self, Fresh};
use crate::{now, remote};

const FIRST: Duration = Duration::from_secs(20);
const EVERY: Duration = Duration::from_secs(5 * 60);
const KEEP: f64 = 30.0 * 86400.0;
const BATCH: usize = 1000;

// The recorder appends while the sync thread rewrites.
static FILE_LOCK: Mutex<()> = Mutex::new(());

enum Fail {
    Retry(String),
    Down(String),
    Rejected,
}

/// Takes the labels off a prompt, so they are never part of what is written to the log and uploaded.
pub fn take(e: &mut Event) -> Option<Labels> {
    match &mut e.kind {
        Kind::Prompt { shape: Some(s), .. } => {
            // Labels from Claude Code's prompt history saw only the typed line, so "ok" + a paste looked like a go-ahead.
            let pasted = s.marked.as_ref().is_some_and(|m| m.pastes > 0);
            s.labels.take().map(|l| Labels { go: l.go && !pasted, ..l })
        }
        _ => None,
    }
}

pub fn keep(dir: &Path, written: &Event, l: Labels) {
    if !labels::on_file(dir).exists() {
        return;
    }
    let row = Row { hash: written.hash.clone(), ts: written.ts, harness: written.harness.clone(), project: written.project.clone(), labels: l, sent: false };
    let _g = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let line = serde_json::to_string(&row).map(|l| l + "\n");
    let written = line.map_err(std::io::Error::from).and_then(|l| OpenOptions::new().create(true).append(true).open(dir.join(ROWS_FILE))?.write_all(l.as_bytes()));
    if let Err(e) = written {
        diag!("kairosd: could not keep a prompt's labels: {e}");
    }
}

fn rewrite(dir: &Path, sent: &HashSet<String>, now: f64) {
    let _g = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // Rewriting after a failed read would empty the file.
    let rows = match try_read_rows(dir) {
        Ok(rows) => rows,
        Err(e) => return diag!("kairosd: could not read {ROWS_FILE}: {e}"),
    };
    let mut text = String::new();
    for mut r in rows {
        r.sent |= sent.contains(&r.hash);
        if r.ts < now - KEEP {
            continue;
        }
        if let Ok(line) = serde_json::to_string(&r) {
            text.push_str(&line);
            text.push('\n');
        }
    }
    let path = dir.join(ROWS_FILE);
    let tmp = path.with_extension("jsonl.tmp");
    if let Err(e) = fs::write(&tmp, text).and_then(|_| fs::rename(&tmp, &path)) {
        diag!("kairosd: could not save {ROWS_FILE}: {e}");
    }
}

fn set(dir: &Path, on: bool) {
    labels::set_on(on);
    store(dir, on);
}

// Turned off: nothing stays on this computer either.
fn store(dir: &Path, on: bool) {
    let flag = labels::on_file(dir);
    if on {
        if !flag.exists() {
            let _ = fs::write(&flag, "");
        }
        return;
    }
    let _ = fs::remove_file(flag);
    let _g = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _ = fs::remove_file(dir.join(ROWS_FILE));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Flags {
    labels: bool,
    godot_addon: bool,
    /// None from a server that doesn't know the setting yet.
    remote: Option<bool>,
}

fn answer(req: RequestBuilder) -> Result<Flags, Fail> {
    let res = req.send().map_err(|e| if e.is_connect() || e.is_timeout() { Fail::Down(e.to_string()) } else { Fail::Retry(e.to_string()) })?;
    match res.status() {
        StatusCode::OK => {
            let v: Value = res.json().map_err(|e| Fail::Retry(format!("unreadable answer: {e}")))?;
            let labels = v["on"].as_bool().ok_or_else(|| Fail::Retry("the answer has no \"on\"".into()))?;
            let godot_addon = v["godot_addon_on"].as_bool().unwrap_or(true);
            Ok(Flags { labels, godot_addon, remote: v["remote_on"].as_bool() })
        }
        StatusCode::UNAUTHORIZED => Err(Fail::Rejected),
        s => Err(Fail::Retry(format!("server answered {s}"))),
    }
}

/// Sends the flags of the prompts not sent yet, or just asks when there are none. The answer says what is on in settings.
fn sync(dir: &Path, acct: &Account, client: &Client, now: f64) -> Result<Flags, Fail> {
    let url = format!("{}/api/v1/labels", acct.server.trim_end_matches('/'));
    let rows: Vec<Row> = read_rows(dir).into_iter().filter(|r| !r.sent).collect();
    if rows.is_empty() {
        return answer(client.get(&url).bearer_auth(&acct.token));
    }
    let mut flags = Flags { labels: true, godot_addon: true, remote: None };
    for batch in rows.chunks(BATCH) {
        let out: Vec<Value> = batch
            .iter()
            .map(|r| json!({ "hash": r.hash, "ts": r.ts, "harness": r.harness, "project": r.project, "v": r.labels.v, "go": r.labels.go, "question": r.labels.question }))
            .collect();
        let body = json!({ "labels": out }).to_string();
        flags = answer(client.post(&url).bearer_auth(&acct.token).header("Content-Type", "application/json").body(body))?;
        rewrite(dir, &batch.iter().map(|r| r.hash.clone()).collect(), now);
        if !flags.labels {
            break;
        }
    }
    Ok(flags)
}

/// Picks up whether labels were on when kairosd last ran, before any prompt is read.
pub fn init(dir: &Path) {
    labels::load_on(dir);
}

pub fn spawn(dir: PathBuf, godot: godot::Handle) {
    thread::spawn(move || {
        let mut client = match Fresh::new(http::client) {
            Ok(c) => c,
            Err(e) => return diag!("kairosd: prompt labels disabled: {e}"),
        };
        let mut halted: Option<Account> = None;
        let mut told: Option<String> = None;
        let mut wait = FIRST;
        loop {
            thread::sleep(wait);
            wait = EVERY;
            // Signed out, nothing would ever send what piles up.
            let Some(acct) = account::load(&dir) else {
                set(&dir, false);
                continue;
            };
            if halted.as_ref() == Some(&acct) {
                continue;
            }
            if !round(&dir, &acct, &mut client, &mut told, &godot) {
                halted = Some(acct);
            }
        }
    });
}

/// One sync. False when the server rejected the token: it isn't tried again until the account changes.
fn round(dir: &Path, acct: &Account, client: &mut Fresh, told: &mut Option<String>, godot: &godot::Handle) -> bool {
    let result = sync(dir, acct, client.get(), now());
    if matches!(result, Err(Fail::Down(_))) {
        client.mark();
    }
    match result {
        Ok(flags) => {
            set(dir, flags.labels);
            godot.set_enabled(flags.godot_addon);
            *told = None;
            if let Some(on) = flags.remote {
                remote::follow(dir, on);
            }
        }
        Err(Fail::Retry(e) | Fail::Down(e)) => {
            if told.as_ref() != Some(&e) {
                diag!("kairosd: prompt labels failed: {e}, trying again in {}s", EVERY.as_secs());
            }
            *told = Some(e);
        }
        Err(Fail::Rejected) => {
            diag!("kairosd: prompt labels stopped: the server rejected the token");
            // Nothing labeled from here on could ever be sent.
            set(dir, false);
            remote::follow(dir, false);
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read};
    use std::net::TcpListener;
    use std::sync::Arc;

    use kairos_core::shape::{Marked, Shape};

    use super::*;
    use crate::log::Log;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kairos-labels-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn prompt(ts: f64, text: &str) -> Event {
        let shape = Shape { labels: labels::label(text), ..Shape::default() };
        let kind = Kind::Prompt { words: 1, pasted: false, model: None, session: "s".into(), shape: Some(shape), version: None, via: None, permissions: None, text_hash: None, sent: None, sent_from: None };
        let mut e = Event::new(ts, Some("p1".into()), kind);
        e.harness = Some("claude".into());
        e
    }

    #[test]
    fn labels_never_reach_the_log_and_are_kept_only_while_on() {
        let dir = tmp("keep");
        let mut log = Log::open(&dir).unwrap();
        log.append(prompt(1.0, "yes do it")).unwrap();
        assert!(read_rows(&dir).is_empty());
        store(&dir, true);
        let written = log.append(prompt(2.0, "why does the build fail?")).unwrap();
        let logged: String = fs::read_dir(&dir).unwrap().flatten().filter(|f| f.file_name().to_string_lossy().starts_with("events-")).map(|f| fs::read_to_string(f.path()).unwrap()).collect();
        assert!(!logged.contains("labels") && !logged.contains("build fail"));
        let rows = read_rows(&dir);
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].hash.as_str(), rows[0].labels.question, rows[0].labels.preview.as_str()), (written.hash.as_str(), true, "why does the build fail?"));
        assert_eq!((rows[0].project.as_deref(), rows[0].harness.as_deref(), rows[0].sent), (Some("p1"), Some("claude"), false));
    }

    #[test]
    fn a_go_ahead_with_a_paste_is_not_one() {
        for (pastes, go) in [(0, true), (1, false)] {
            let mut e = prompt(1.0, "ok");
            let Kind::Prompt { shape: Some(s), .. } = &mut e.kind else { unreachable!() };
            s.marked = Some(Marked { pastes, words: pastes * 300 });
            assert_eq!(take(&mut e).map(|l| l.go), Some(go), "{pastes} pastes");
        }
    }

    fn stub(on: bool, bodies: Arc<Mutex<Vec<String>>>) -> String {
        stub_reply(200, format!("{{\"on\":{on}}}"), bodies)
    }

    fn stub_reply(status: u16, reply: String, bodies: Arc<Mutex<Vec<String>>>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut len = 0;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; len];
                let _ = r.read_exact(&mut body);
                bodies.lock().unwrap().push(String::from_utf8_lossy(&body).into_owned());
                let _ = write!(s, "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len());
            }
        });
        url
    }

    fn acct(server: String) -> Account {
        Account { server, username: "u".into(), token: "t".into() }
    }

    #[test]
    fn sync_sends_flags_without_the_preview_once_and_off_wipes_everything() {
        let dir = tmp("sync");
        let mut log = Log::open(&dir).unwrap();
        store(&dir, true);
        log.append(prompt(100.0, "continue")).unwrap();
        log.append(prompt(101.0, "how do the tests run?")).unwrap();
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let client = Client::new();
        let on = acct(stub(true, bodies.clone()));
        assert!(matches!(sync(&dir, &on, &client, 200.0), Ok(Flags { labels: true, godot_addon: true, remote: None })));
        assert!(matches!(sync(&dir, &on, &client, 200.0), Ok(Flags { labels: true, godot_addon: true, remote: None })));
        let sent = bodies.lock().unwrap().clone();
        assert_eq!(sent.len(), 2);
        let first: Value = serde_json::from_str(&sent[0]).unwrap();
        assert_eq!(first["labels"].as_array().unwrap().len(), 2);
        assert_eq!((first["labels"][0]["go"].as_bool(), first["labels"][1]["question"].as_bool()), (Some(true), Some(true)));
        assert!(!sent[0].contains("preview") && !sent[0].contains("tests run"));
        assert_eq!(sent[1], "", "nothing new: the second sync only asks");
        assert!(read_rows(&dir).iter().all(|r| r.sent));

        let off = acct(stub(false, Arc::new(Mutex::new(Vec::new()))));
        assert!(matches!(sync(&dir, &off, &client, 200.0), Ok(Flags { labels: false, godot_addon: true, remote: None })));
        store(&dir, false);
        assert!(!labels::on_file(&dir).exists() && !dir.join(ROWS_FILE).exists());
    }

    #[test]
    fn a_rejected_token_turns_labels_off() {
        let dir = tmp("rejected");
        let mut log = Log::open(&dir).unwrap();
        store(&dir, true);
        log.append(prompt(100.0, "continue")).unwrap();
        let removed = acct(stub_reply(401, "{\"on\":false}".into(), Arc::new(Mutex::new(Vec::new()))));
        let godot = godot::spawn(dir.clone());
        assert!(!round(&dir, &removed, &mut Fresh::new(|| Client::builder().build()).unwrap(), &mut None, &godot));
        godot.flush();
        assert!(!labels::on_file(&dir).exists() && !dir.join(ROWS_FILE).exists());
        assert!(kairos_core::godot::enabled(&dir), "rejected token does not force godot addon off");
    }

    #[test]
    fn a_server_that_doesnt_know_a_setting_leaves_it_alone() {
        let dir = tmp("remote");
        let says = |reply: &str| {
            let a = acct(stub_reply(200, reply.into(), Arc::new(Mutex::new(Vec::new()))));
            sync(&dir, &a, &Client::new(), 200.0).ok().map(|f| f.remote)
        };
        assert_eq!(says("{\"on\":false}"), Some(None));
        assert_eq!(says("{\"on\":false,\"remote_on\":true}"), Some(Some(true)));
        assert_eq!(says("{\"on\":false,\"remote_on\":false}"), Some(Some(false)));
    }

    #[test]
    fn poll_applies_godot_addon_flag() {
        let dir = tmp("godot-poll");
        let proj = dir.join("game");
        fs::create_dir_all(&proj).unwrap();
        let cfg = "config_version=5\n\n[application]\n\nconfig/name=\"Game\"\nconfig/features=PackedStringArray(\"4.5\")\n";
        fs::write(proj.join("project.godot"), cfg).unwrap();
        assert_eq!(kairos_core::godot::ensure_addon(&dir, &proj).unwrap(), kairos_core::godot::Outcome::Added);

        let godot = godot::spawn(dir.clone());
        let mut client = Fresh::new(|| Client::builder().build()).unwrap();
        let off = acct(stub_reply(200, "{\"on\":false,\"godot_addon_on\":false}".into(), Arc::new(Mutex::new(Vec::new()))));
        assert!(round(&dir, &off, &mut client, &mut None, &godot));
        godot.flush();
        assert!(!kairos_core::godot::enabled(&dir));
        assert!(!proj.join("addons").exists());
        assert_eq!(fs::read_to_string(proj.join("project.godot")).unwrap(), cfg);

        let on = acct(stub_reply(200, "{\"on\":false,\"godot_addon_on\":true}".into(), Arc::new(Mutex::new(Vec::new()))));
        assert!(round(&dir, &on, &mut client, &mut None, &godot));
        godot.flush();
        assert!(kairos_core::godot::enabled(&dir));
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_read_leaves_the_rows() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp("unreadable");
        let mut log = Log::open(&dir).unwrap();
        store(&dir, true);
        log.append(prompt(10.0, "ok")).unwrap();
        let path = dir.join(ROWS_FILE);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        rewrite(&dir, &HashSet::new(), 20.0);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_rows(&dir).len(), 1);
    }

    #[test]
    fn rows_older_than_a_month_go_and_the_rest_stay() {
        let dir = tmp("prune");
        let mut log = Log::open(&dir).unwrap();
        store(&dir, true);
        let a = log.append(prompt(10.0, "ok")).unwrap();
        log.append(prompt(20.0, "what is this?")).unwrap();
        log.append(prompt(30.0, "what is that?")).unwrap();
        rewrite(&dir, &HashSet::from([a.hash.clone()]), 15.0 + KEEP);
        let rows = read_rows(&dir);
        assert_eq!(rows.iter().map(|r| (r.ts, r.sent)).collect::<Vec<_>>(), vec![(20.0, false), (30.0, false)]);
    }
}
