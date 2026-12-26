//! kairosd restarts with every update, so at any line a tool writes. Whatever the line, a reader that goes on from what
//! was saved there has to report what one that never stopped does.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use rusqlite::Connection;
use serde_json::{json, Value};

use super::antigravity::{self, Antigravity};
use super::claude::Claude;
use super::codex::Codex;
use super::opencode::OpenCode;
use super::t3code::T3Code;
use super::{Found, Source};
use crate::event::Kind;
use crate::parse::timestamp;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Tool {
    Claude,
    Codex,
    Antigravity,
    OpenCode,
}

enum Reader {
    Claude(Claude),
    Codex(Codex),
    Antigravity(Antigravity),
    OpenCode(OpenCode),
}

impl Reader {
    fn new(tool: Tool, home: &Path) -> Reader {
        let t3 = home.join(".t3/userdata/statev2.sqlite");
        match tool {
            Tool::Claude => Reader::Claude(Claude::with_t3(vec![home.join(".claude/projects")], T3Code::new(vec![t3]))),
            Tool::Codex => Reader::Codex(Codex::with_t3(vec![home.join(".codex/sessions")], T3Code::new(vec![t3]))),
            Tool::Antigravity => {
                Reader::Antigravity(Antigravity::new(["antigravity", "antigravity-cli"].iter().map(|r| home.join(".gemini").join(r)).collect()))
            }
            Tool::OpenCode => Reader::OpenCode(OpenCode::named("opencode", "opencode", home.join(OPENCODE))),
        }
    }

    /// A reader started after `saved` was, with nothing else to go on.
    fn from(tool: Tool, home: &Path, saved: &str) -> Reader {
        let mut r = Reader::new(tool, home);
        r.source().restore(&serde_json::from_str(saved).unwrap());
        r
    }

    fn source(&mut self) -> &mut dyn Source {
        match self {
            Reader::Claude(r) => r,
            Reader::Codex(r) => r,
            Reader::Antigravity(r) => r,
            Reader::OpenCode(r) => r,
        }
    }

    fn poll(&mut self, now: f64) -> Vec<Found> {
        super::tail::CLOCK.set(Some(now));
        self.source().poll()
    }

    fn saved(&mut self) -> String {
        self.source().state().to_string()
    }
}

fn open(home: &Path) -> Connection {
    let c = Connection::open(home.join(OPENCODE)).unwrap();
    c.execute_batch("PRAGMA foreign_keys = off; PRAGMA synchronous = off;").unwrap();
    c
}

const OPENCODE: &str = ".local/share/opencode/opencode.db";
const NEW: &str = r#"{"since":0,"cursor":0}"#;

enum Step {
    Line { file: PathBuf, text: Vec<u8> },
    Row { table: String, cols: Vec<String>, vals: Vec<rusqlite::types::Value> },
}

/// What a tool wrote in a session, in the order it did.
pub(super) struct Session {
    tool: Tool,
    home: PathBuf,
    steps: Vec<(f64, Step)>,
}

fn time_of(line: &str) -> Option<f64> {
    let v: Value = serde_json::from_str(line).ok()?;
    let ms = v.get("timestamp").and_then(Value::as_f64).map(|ms| ms / 1000.0);
    ms.or_else(|| timestamp(&v)).or_else(|| antigravity::ts(&v)).or_else(|| v.get("ts")?.as_f64())
}

impl Session {
    /// `files` are paths in the home and the lines each gets.
    pub fn of_lines(tool: Tool, home: &Path, files: &[(PathBuf, Vec<Vec<u8>>)]) -> Session {
        let mut steps = Vec::new();
        for (file, lines) in files {
            let mut at = 0.0f64;
            for text in lines {
                at = at.max(time_of(&String::from_utf8_lossy(text)).unwrap_or(at));
                steps.push((at, Step::Line { file: file.clone(), text: text.clone() }));
            }
        }
        steps.sort_by(|a, b| a.0.total_cmp(&b.0));
        Session { tool, home: home.to_path_buf(), steps }
    }

    /// Takes the logs out of a home, which keeps the rest of what's in it.
    fn of_home(tool: Tool, home: &Path) -> Session {
        if tool == Tool::OpenCode {
            return Session::of_rows(home);
        }
        let logs = |p: &Path| match tool {
            Tool::Claude => p.starts_with(home.join(".claude")),
            Tool::Codex => p.starts_with(home.join(".codex")),
            _ => p.starts_with(home.join(".gemini")) && p.file_name().is_some_and(|n| n == "transcript.jsonl" || n == "history.jsonl"),
        };
        let mut files = Vec::new();
        for e in walkdir::WalkDir::new(home).into_iter().map(Result::unwrap).filter(|e| e.file_type().is_file()) {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "jsonl") && logs(p) {
                let bytes = fs::read(p).unwrap();
                files.push((p.strip_prefix(home).unwrap().to_path_buf(), bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()).map(<[u8]>::to_vec).collect()));
                fs::remove_file(p).unwrap();
            }
        }
        files.sort();
        Session::of_lines(tool, home, &files)
    }

    // The database only has each row as it was last written. OpenCode writes a message when it starts and again when it's
    // done, and a tool call the same way, so before its last write a row has no result yet.
    fn of_rows(home: &Path) -> Session {
        let db = home.join(OPENCODE);
        let old = Connection::open(&db).unwrap();
        let tables: Vec<(String, String)> = old
            .prepare("SELECT name, sql FROM sqlite_master WHERE type = 'table' AND name IN ('session', 'message', 'part', 'session_v2', 'session_message', 'session_part')")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let mut steps = Vec::new();
        for (table, _) in &tables {
            let mut st = old.prepare(&format!("SELECT * FROM {table}")).unwrap();
            let cols: Vec<String> = st.column_names().iter().map(|c| c.to_string()).collect();
            let at = |name: &str| cols.iter().position(|c| c == name);
            let (created, updated, data) = (at("time_created").unwrap(), at("time_updated").unwrap(), at("data"));
            let mut rows = st.query([]).unwrap();
            while let Some(r) = rows.next().unwrap() {
                let vals: Vec<rusqlite::types::Value> = (0..cols.len()).map(|i| r.get(i).unwrap()).collect();
                let (from, to): (i64, i64) = (r.get(created).unwrap(), r.get(updated).unwrap());
                let mut row = |ms: i64, vals| steps.push((ms as f64 / 1000.0, Step::Row { table: table.clone(), cols: cols.clone(), vals }));
                if let Some(data) = data {
                    let whole: Value = serde_json::from_str(&r.get::<_, String>(data).unwrap()).unwrap();
                    let mut times: Vec<i64> = whole["content"].as_array().into_iter().flatten().flat_map(|c| [&c["time"]["created"], &c["time"]["completed"]]).filter_map(Value::as_i64).collect();
                    times.push(from);
                    times.extend(whole["state"]["time"]["start"].as_i64());
                    times.sort();
                    times.dedup();
                    for ms in times.into_iter().filter(|ms| *ms < to) {
                        let mut vals = vals.clone();
                        vals[data] = unfinished(&whole, ms).to_string().into();
                        vals[updated] = ms.into();
                        row(ms, vals);
                    }
                }
                row(if data.is_some() { to } else { from }, vals);
            }
        }
        drop(old);
        for suffix in ["", "-wal", "-shm"] {
            let _ = fs::remove_file(home.join(format!("{OPENCODE}{suffix}")));
        }
        let new = Connection::open(&db).unwrap();
        for (_, sql) in &tables {
            new.execute(sql, []).unwrap();
        }
        // Rows of one millisecond in the order they depend on each other.
        let rank = |s: &Step| matches!(s, Step::Row { table, .. } if !table.starts_with("session") || table.contains('_') && table != "session_v2");
        steps.sort_by(|a: &(f64, Step), b| a.0.total_cmp(&b.0).then(rank(&a.1).cmp(&rank(&b.1))));
        Session { tool: Tool::OpenCode, home: home.to_path_buf(), steps }
    }

    fn write(&self, at: f64, step: &Step, half: bool) {
        match step {
            Step::Line { file, text } => {
                let path = self.home.join(file);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                let mut f = OpenOptions::new().create(true).append(true).open(path).unwrap();
                let mid = text.len() / 2;
                if half {
                    f.write_all(&text[..mid]).unwrap();
                    f.set_modified(UNIX_EPOCH + Duration::from_secs_f64(at)).unwrap();
                } else {
                    // The first half is there already.
                    f.write_all(&text[mid..]).unwrap();
                    f.write_all(b"\n").unwrap();
                    f.set_modified(UNIX_EPOCH + Duration::from_secs_f64(at)).unwrap();
                }
            }
            Step::Row { .. } if half => {}
            Step::Row { table, cols, vals } => {
                let c = open(&self.home);
                let marks = vec!["?"; cols.len()].join(", ");
                c.execute(&format!("INSERT OR REPLACE INTO {table} ({}) VALUES ({marks})", cols.join(", ")), rusqlite::params_from_iter(vals)).unwrap();
            }
        }
    }

    fn clear(&self) {
        let (mut files, mut tables) = (BTreeSet::new(), BTreeSet::new());
        for (_, s) in &self.steps {
            match s {
                Step::Line { file, .. } => files.insert(file),
                Step::Row { table, .. } => tables.insert(table),
            };
        }
        files.iter().for_each(|f| fs::remove_file(self.home.join(f)).unwrap());
        for t in tables {
            open(&self.home).execute(&format!("DELETE FROM {t}"), []).unwrap();
        }
    }

    /// What went wrong, one line for each place a restart changed what was reported.
    pub fn problems(&self) -> Vec<String> {
        let mut wrong = Vec::new();
        let end = self.steps.last().map_or(0.0, |s| s.0) + 1000.0;

        // One that never stops, and what it had saved and reported after each line.
        let mut live = Reader::from(self.tool, &self.home, NEW);
        let mut found = Vec::new();
        let mut saves = vec![(live.saved(), 0)];
        for (at, step) in &self.steps {
            self.write(*at, step, true);
            found.extend(live.poll(at + 0.01));
            self.write(*at, step, false);
            found.extend(live.poll(at + 0.02));
            saves.push((live.saved(), found.len()));
        }
        found.extend(live.poll(end));

        // The whole session read at once.
        let once = Reader::from(self.tool, &self.home, NEW).poll(end);
        compare(self.tool, "read in one go", &found, &once, &mut wrong);

        // Stopped after each line, started again once the session was over.
        for (n, (saved, reported)) in saves.iter().enumerate() {
            let mut all = found[..*reported].to_vec();
            all.extend(Reader::from(self.tool, &self.home, saved).poll(end));
            compare(self.tool, &format!("stopped after line {n} of {}", self.steps.len()), &found, &all, &mut wrong);
        }

        // Started again after every line.
        self.clear();
        let mut saved = NEW.to_string();
        let mut all = Vec::new();
        for (at, step) in &self.steps {
            self.write(*at, step, true);
            let mut r = Reader::from(self.tool, &self.home, &saved);
            all.extend(r.poll(at + 0.01));
            self.write(*at, step, false);
            let mut r = Reader::from(self.tool, &self.home, &r.saved());
            all.extend(r.poll(at + 0.02));
            saved = r.saved();
        }
        all.extend(Reader::from(self.tool, &self.home, &saved).poll(end));
        compare(self.tool, "restarted at every line", &found, &all, &mut wrong);
        assert!(!found.is_empty(), "nothing in the session");
        wrong
    }
}

fn unfinished(whole: &Value, ms: i64) -> Value {
    let mut v = whole.clone();
    let after = |v: &Value| v.as_i64().is_some_and(|t| t > ms);
    let tool = |v: &mut Value| {
        if v["type"] == "tool" && after(&v["state"]["time"]["start"]) {
            v["state"] = json!({ "status": "pending", "input": {}, "raw": "" });
        } else if v["type"] == "tool" && (after(&v["time"]["completed"]) || after(&v["state"]["time"]["end"])) {
            v["state"] = json!({ "status": "running", "input": v["state"]["input"], "time": { "start": v["state"]["time"]["start"] } });
        }
    };
    if after(&v["time"]["completed"]) {
        v["time"].as_object_mut().unwrap().remove("completed");
        for k in ["finish", "error"] {
            v.as_object_mut().unwrap().remove(k);
        }
    }
    if let Some(content) = v["content"].as_array_mut() {
        content.retain(|c| !after(&c["time"]["created"]));
        content.iter_mut().for_each(tool);
    }
    tool(&mut v);
    v
}

fn compare(tool: Tool, how: &str, want: &[Found], got: &[Found], wrong: &mut Vec<String>) {
    let count = |all: &[Found]| {
        let mut m: BTreeMap<String, i32> = BTreeMap::new();
        for f in all {
            let mut kind = json!(f.kind);
            if tool == Tool::Antigravity {
                kind.as_object_mut().unwrap().remove("wrote");
            }
            // Antigravity stamps its steps to the second, and the reader makes that when it saw the line.
            let line = json!([if tool == Tool::Antigravity { f.ts.floor() * 1000.0 } else { (f.ts * 1000.0).round() }, f.cwd, kind]).to_string();
            *m.entry(line).or_default() += 1;
        }
        m
    };
    let (want, got) = (count(want), count(got));
    let mut diff = Vec::new();
    for (line, n) in &want {
        let g = got.get(line).copied().unwrap_or(0);
        if g < *n {
            diff.push(format!("    missing {line}"));
        }
    }
    for (line, n) in &got {
        let w = want.get(line).copied().unwrap_or(0);
        if w < *n {
            diff.push(format!("    extra   {line}"));
        }
    }
    if !diff.is_empty() {
        wrong.push(format!("  {how}:\n{}", diff.join("\n")));
    }
}

/// The lab's recorded sessions, see `tests/lab_samples.rs`.
fn samples() -> Vec<(Tool, PathBuf)> {
    let lab = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lab");
    let mut out = Vec::new();
    for e in ["samples", "saved"].iter().map(|d| lab.join(d)).filter(|d| d.is_dir()).flat_map(|d| walkdir::WalkDir::new(d).sort_by_file_name()) {
        let e = e.unwrap();
        if e.file_name() != "run.json" {
            continue;
        }
        let run: Value = serde_json::from_slice(&fs::read(e.path()).unwrap()).unwrap();
        let tool = match run["harness"].as_str() {
            Some("claude-code" | "t3code") => Tool::Claude,
            Some("codex" | "t3code-codex") => Tool::Codex,
            Some("antigravity") => Tool::Antigravity,
            Some("opencode") => Tool::OpenCode,
            _ => continue,
        };
        out.push((tool, e.path().parent().unwrap().to_path_buf()));
    }
    out
}

#[test]
fn a_restart_at_any_line_of_a_real_session_changes_nothing() {
    let all = samples();
    if all.is_empty() {
        eprintln!("no lab/samples here, nothing checked");
        return;
    }
    let next = std::sync::Mutex::new(all.iter());
    let wrong = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..std::thread::available_parallelism().map_or(2, |n| n.get()) {
            s.spawn(|| loop {
                let Some((tool, sample)) = next.lock().unwrap().next() else { return };
                let dir = tempfile::tempdir().unwrap();
                let tar = Command::new("tar").arg("-xzf").arg(sample.join("store.tar.gz")).arg("-C").arg(dir.path()).status().unwrap();
                assert!(tar.success(), "could not unpack {}", sample.display());
                let started = std::time::Instant::now();
                let session = Session::of_home(*tool, &dir.path().join("store"));
                let problems = session.problems();
                eprintln!("{} lines, {:.1} s, {} wrong: {}", session.steps.len(), started.elapsed().as_secs_f64(), problems.len(), sample.display());
                if !problems.is_empty() {
                    let shown: Vec<String> = problems.iter().take(3).cloned().collect();
                    wrong.lock().unwrap().push(format!("{} ({} places)\n{}", sample.display(), problems.len(), shown.join("\n")));
                }
            });
        }
    });
    let wrong = wrong.into_inner().unwrap();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Each file of a home and its lines. No line may leave the word `xyzzy` in what is saved.
fn check(tool: Tool, files: &[(&str, Vec<Value>)]) -> Vec<Found> {
    let dir = tempfile::tempdir().unwrap();
    let files: Vec<(PathBuf, Vec<Vec<u8>>)> =
        files.iter().map(|(p, lines)| (PathBuf::from(p), lines.iter().map(|l| l.to_string().into_bytes()).collect())).collect();
    let session = Session::of_lines(tool, dir.path(), &files);
    let wrong = session.problems();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let mut r = Reader::from(tool, dir.path(), NEW);
    let end = session.steps.last().unwrap().0;
    let found = r.poll(end + 1000.0);
    session.clear();
    let mut r = Reader::from(tool, dir.path(), NEW);
    for (at, step) in &session.steps {
        session.write(*at, step, true);
        session.write(*at, step, false);
        r.poll(at + 0.02);
        assert!(!r.saved().contains("xyzzy"), "text was saved: {}", r.saved());
    }
    found
}

fn names(found: &[Found]) -> Vec<&'static str> {
    found.iter().map(|f| f.kind.name()).collect()
}

fn at(secs: f64) -> String {
    let start = timestamp(&json!({ "timestamp": "2026-11-19T10:00:00Z" })).unwrap();
    chrono::DateTime::from_timestamp_millis(((start + secs) * 1000.0) as i64).unwrap().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

const CLAUDE: &str = ".claude/projects/-w-p/s1.jsonl";

fn claude(ty: &str, secs: f64, content: Value, more: Value) -> Value {
    let mut e = json!({
        "type": ty, "uuid": format!("u{secs}"), "sessionId": "s1", "cwd": "/w/p", "entrypoint": "cli", "timestamp": at(secs),
        "message": { "role": ty, "content": content },
    });
    if ty == "assistant" {
        e["message"]["stop_reason"] = json!(if content_is_text(&e) { "end_turn" } else { "tool_use" });
    }
    e.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    e
}

fn content_is_text(e: &Value) -> bool {
    e["message"]["content"][0]["type"] == "text"
}

fn bash(secs: f64, id: &str, command: &str) -> Value {
    claude("assistant", secs, json!([{ "type": "tool_use", "id": id, "name": "Bash", "input": { "command": command } }]), json!({}))
}

fn ran(secs: f64, id: &str, result: Value) -> Value {
    claude("user", secs, json!([{ "type": "tool_result", "tool_use_id": id, "content": "" }]), json!({ "toolUseResult": result }))
}

fn said(secs: f64) -> Value {
    claude("assistant", secs, json!([{ "type": "text", "text": "All done xyzzy." }]), json!({}))
}

fn commands() -> Vec<Value> {
    let diff = json!({ "files": [{ "filePath": "/w/p/a.rs", "hunks": [{ "lines": ["-new", "+old"] }] }] });
    vec![
        bash(5.0, "t1", "git commit -m xyzzy"),
        ran(6.0, "t1", json!({ "stdout": "[main abc1234] xyzzy" })),
        bash(7.0, "t2", "git checkout -- a.rs # xyzzy"),
        ran(8.0, "t2", json!({ "stdout": "", "bashEditDiff": diff })),
        said(9.0),
    ]
}

#[test]
fn claude_code_remembers_a_command_that_is_still_running() {
    let mut lines = vec![claude("user", 0.0, json!("please commit it xyzzy"), json!({}))];
    lines.extend(commands());
    assert_eq!(names(&check(Tool::Claude, &[(CLAUDE, lines)])), ["prompt", "agent_start", "agent_commit", "reply_done"]);
    let sub = ".claude/projects/-w-p/s1/subagents/agent-1.jsonl";
    assert_eq!(names(&check(Tool::Claude, &[(sub, commands())])), ["agent_commit"], "a subagent has no turn");
}

#[test]
fn claude_code_reads_a_prompt_it_waited_with_again() {
    let sdk = |mut e: Value| {
        e["entrypoint"] = json!("sdk-cli");
        e
    };
    let log = vec![sdk(claude("user", 0.0, json!("fix the parser xyzzy"), json!({}))), sdk(bash(5.0, "t1", "ls")), sdk(said(9.0))];
    let typed = json!({ "display": "fix the parser xyzzy", "pastedContents": {}, "timestamp": 1_795_082_400_040i64, "sessionId": "s1" });
    let history = vec![(CLAUDE, log), (".claude/history.jsonl", vec![typed.clone()])];
    assert_eq!(names(&check(Tool::Claude, &history)), ["prompt", "agent_start", "reply_done"]);

    // The prompt box writes what was pasted just after the prompt.
    let typed = json!({ "display": "fix it [Pasted text #1]", "pastedContents": { "1": { "type": "text" } }, "timestamp": typed["timestamp"], "sessionId": "s1" });
    let log = vec![claude("user", 0.0, json!("fix it xyzzy and more of it"), json!({})), said(9.0)];
    let found = check(Tool::Claude, &[(CLAUDE, log), (".claude/history.jsonl", vec![typed])]);
    let Kind::Prompt { shape: Some(shape), .. } = &found[0].kind else { panic!("{found:?}") };
    assert_eq!(shape.marked.as_ref().map(|m| (m.pastes, m.words)), Some((1, 5)));
}

#[test]
fn claude_code_remembers_a_slash_command_until_its_text_comes() {
    let typed = "<command-message>review</command-message>\n<command-name>/review</command-name>\n<command-args>xyzzy the parser</command-args>";
    let lines = vec![
        claude("user", 0.0, json!(typed), json!({})),
        claude("user", 0.1, json!([{ "type": "text", "text": "Review it xyzzy." }]), json!({ "isMeta": true })),
        said(9.0),
    ];
    assert_eq!(names(&check(Tool::Claude, &[(CLAUDE, lines)])), ["prompt", "reply_done"]);
}

const CODEX: &str = ".codex/sessions/2026/11/19/rollout-2026-11-19T10-00-00-01a2ab54-54b6-7bf2-b541-80303a5924a0.jsonl";

fn codex(secs: f64, ty: &str, payload: Value) -> Value {
    json!({ "timestamp": at(secs), "type": ty, "payload": payload })
}

#[test]
fn codex_remembers_the_task_a_prompt_came_in_and_what_it_is_running() {
    let prompt = |secs: f64, text: &str| codex(secs, "event_msg", json!({ "type": "user_message", "message": text }));
    let item = |secs: f64, text: &str| {
        codex(secs, "event_msg", json!({ "type": "item_completed", "item": { "type": "UserMessage", "content": [{ "type": "text", "text": text }] } }))
    };
    let script = r#"const r = await tools.exec_command({"cmd":"git commit -m xyzzy","workdir":"/w/p"});"#;
    let printed = json!([{ "type": "input_text", "text": "Script completed\n" }, { "type": "input_text", "text": "[main abc1234] xyzzy" }]);
    let asked = r#"{"questions":[{"question":"Which one xyzzy?"}]}"#;
    let lines = vec![
        codex(0.0, "session_meta", json!({ "id": "01a2ab54-54b6-7bf2-b541-80303a5924a0", "cwd": "/w/p", "originator": "codex-tui", "source": "cli", "cli_version": "0.180.0" })),
        codex(1.0, "event_msg", json!({ "type": "task_started" })),
        codex(1.1, "turn_context", json!({ "cwd": "/w/p", "model": "gpt-x" })),
        item(1.2, "fix the parser xyzzy"),
        prompt(1.3, "fix the parser xyzzy"),
        codex(2.0, "response_item", json!({ "type": "custom_tool_call", "name": "exec", "call_id": "c1", "input": script })),
        codex(3.0, "response_item", json!({ "type": "custom_tool_call_output", "call_id": "c1", "output": printed })),
        codex(4.0, "response_item", json!({ "type": "function_call", "name": "request_user_input", "call_id": "c2", "arguments": asked })),
        codex(20.0, "response_item", json!({ "type": "function_call_output", "call_id": "c2", "output": "the first" })),
        item(21.0, "and the tests xyzzy"),
        prompt(21.1, "and the tests xyzzy"),
        codex(22.0, "event_msg", json!({ "type": "task_complete" })),
        codex(30.0, "event_msg", json!({ "type": "task_started" })),
        item(31.0, "thanks xyzzy"),
        prompt(31.1, "thanks xyzzy"),
        codex(32.0, "event_msg", json!({ "type": "task_complete" })),
    ];
    let found = check(Tool::Codex, &[(CODEX, lines)]);
    assert_eq!(names(&found), ["prompt", "agent_start", "agent_commit", "answered", "prompt", "reply_done", "prompt", "reply_done"]);
}

fn agy(step: usize, secs: f64, source: &str, ty: &str, more: Value) -> Value {
    let mut e = json!({ "step_index": step, "source": source, "type": ty, "status": "DONE", "created_at": at(secs) });
    e.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    e
}

#[test]
fn antigravity_remembers_a_command_that_is_still_running() {
    let run = |cmd: &str| json!({ "name": "run_command", "args": { "CommandLine": cmd, "Cwd": "/w/p" } });
    let printed = |out: &str| json!({ "content": format!("Command exited with code 0.\n\nCommand output:\n{out}\n") });
    let work = |first: usize, secs: f64| {
        vec![
            agy(first, secs, "MODEL", "PLANNER_RESPONSE", json!({ "tool_calls": [run("ls xyzzy"), run("git commit -m xyzzy")] })),
            agy(first + 1, secs + 20.0, "MODEL", "GENERIC", printed("a.rs")),
            agy(first + 2, secs + 40.0, "MODEL", "GENERIC", printed("[main abc1234] xyzzy")),
            agy(first + 3, secs + 60.0, "MODEL", "PLANNER_RESPONSE", json!({ "content": "All done xyzzy." })),
        ]
    };
    let log = |id: &str| format!(".gemini/antigravity/brain/{id}/.system_generated/logs/transcript.jsonl");
    let mut lines = vec![agy(0, 0.0, "USER_EXPLICIT", "USER_INPUT", json!({ "content": "<USER_REQUEST>commit it xyzzy</USER_REQUEST>" }))];
    lines.extend(work(1, 5.0));
    let found = check(Tool::Antigravity, &[(&log("c1"), lines)]);
    assert_eq!(names(&found), ["prompt", "agent_start", "agent_commit", "reply_done"]);
    // One with no typed prompt, as a subagent's.
    assert_eq!(names(&check(Tool::Antigravity, &[(&log("c2"), work(1, 5.0))])), ["agent_commit"]);
}

#[test]
fn a_line_of_antigravity_is_done_when_it_was_seen_even_if_it_was_held_over_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let log = PathBuf::from(".gemini/antigravity/brain/c1/.system_generated/logs/transcript.jsonl");
    let lines = [
        agy(0, 0.0, "USER_EXPLICIT", "USER_INPUT", json!({ "content": "<USER_REQUEST>explain it</USER_REQUEST>" })),
        agy(1, 2.0, "MODEL", "PLANNER_RESPONSE", json!({ "content": "It parses." })),
        agy(2, 60.0, "USER_EXPLICIT", "USER_INPUT", json!({ "content": "<USER_REQUEST>and that</USER_REQUEST>" })),
    ];
    let session = Session::of_lines(Tool::Antigravity, dir.path(), &[(log, lines.iter().map(|l| l.to_string().into_bytes()).collect())]);
    let start = session.steps[0].0;
    let write = |n: usize, secs: f64| [true, false].iter().for_each(|half| session.write(start + secs, &session.steps[n].1, *half));
    let done = |found: &[Found]| found.iter().filter(|f| f.kind.name() == "reply_done").map(|f| f.ts - start).collect::<Vec<_>>();
    // The answer began at 2 s and was written at 40 s, while kairosd was down.
    write(0, 0.0);
    let mut r = Reader::from(Tool::Antigravity, dir.path(), NEW);
    r.poll(start + 20.0);
    write(1, 40.0);
    let mut r = Reader::from(Tool::Antigravity, dir.path(), &r.saved());
    assert_eq!(done(&r.poll(start + 50.0)), [40.0]);
}

#[test]
fn an_opencode_tool_that_waits_before_it_runs_starts_the_agent_once() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    fs::create_dir_all(home.join(OPENCODE).parent().unwrap()).unwrap();
    let c = open(home);
    c.execute_batch(
        "CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT, time_created INTEGER, time_updated INTEGER);
         CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
         CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
         INSERT INTO session VALUES ('s1', NULL, '/w/p', 1000000, 1000000);",
    )
    .unwrap();
    let message = |id: &str, from: i64, to: i64, data: Value| {
        c.execute("INSERT INTO message VALUES (?1, 's1', ?2, ?3, ?4)", rusqlite::params![id, from, to, data.to_string()]).unwrap();
    };
    let part = |msg: &str, id: &str, from: i64, to: i64, data: Value| {
        c.execute("INSERT INTO part VALUES (?1, ?2, 's1', ?3, ?4, ?5)", rusqlite::params![id, msg, from, to, data.to_string()]).unwrap();
    };
    let ask = |id: &str, at: i64| {
        message(id, at, at, json!({ "role": "user", "time": { "created": at } }));
        part(id, &format!("{id}-t"), at, at, json!({ "type": "text", "text": "fix the parser" }));
    };
    let answer = |id: &str, from: i64, to: i64, finish: &str| {
        message(id, from, to, json!({ "role": "assistant", "time": { "created": from, "completed": to }, "finish": finish }));
    };
    let ran = |from: i64, to: i64| json!({ "type": "tool", "tool": "bash", "state": { "status": "completed", "input": {}, "time": { "start": from, "end": to } } });
    ask("m1", 1_001_000);
    answer("m2", 1_002_000, 1_070_000, "tool-calls");
    part("m2", "m2-a", 1_003_000, 1_061_000, ran(1_059_000, 1_061_000));
    part("m2", "m2-b", 1_004_000, 1_069_000, ran(1_060_000, 1_069_000));
    answer("m3", 1_071_000, 1_080_000, "stop");
    ask("m4", 1_100_000);
    answer("m5", 1_101_000, 1_120_000, "stop");
    part("m5", "m5-a", 1_102_000, 1_102_000, json!({ "type": "tool", "tool": "bash", "state": { "status": "pending", "input": {}, "raw": "" } }));
    drop(c);

    let session = Session::of_home(Tool::OpenCode, home);
    let wrong = session.problems();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let found = Reader::from(Tool::OpenCode, home, NEW).poll(3000.0);
    let at: Vec<(&str, f64)> = found.iter().map(|f| (f.kind.name(), f.ts)).collect();
    assert_eq!(
        at,
        [("prompt", 1001.0), ("agent_start", 1059.0), ("reply_done", 1080.0), ("prompt", 1100.0), ("agent_start", 1101.0), ("reply_done", 1120.0)]
    );
}

fn put(path: &Path, lines: &[&Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, lines.iter().map(|l| l.to_string() + "\n").collect::<String>()).unwrap();
}

#[test]
fn a_claude_code_log_written_again_reports_only_what_is_new() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join(CLAUDE);
    let went = || claude("user", 20.0, json!("continue"), json!({}));
    let first = [claude("user", 0.0, json!("continue"), json!({})), said(9.0), went(), said(29.0)];
    put(&log, &first.iter().collect::<Vec<_>>());
    let mut r = Reader::from(Tool::Claude, dir.path(), NEW);
    let start = timestamp(&first[0]).unwrap();
    let now = |secs: f64| start + secs;
    assert_eq!(names(&r.poll(now(30.0))), ["prompt", "reply_done", "prompt", "reply_done"], "two that are alike");

    // The same lines under new names and the next ones, longer than it was, shorter, and in another folder.
    let anew: Vec<Value> = first.iter().map(|l| { let mut l = l.clone(); l["uuid"] = json!(format!("new{}", l["uuid"])); l }).collect();
    let prompt = |secs: f64| claude("user", secs, json!("continue"), json!({}));
    put(&log, &anew.iter().chain([&prompt(40.0), &said(49.0)]).collect::<Vec<_>>());
    assert_eq!(names(&r.poll(now(50.0))), ["prompt", "reply_done"]);
    put(&log, &[&anew[2], &anew[3], &prompt(60.0)]);
    assert_eq!(names(&r.poll(now(61.0))), ["prompt"]);
    let mut r = Reader::from(Tool::Claude, dir.path(), &r.saved());
    let moved = dir.path().join(CLAUDE.replace("-w-p", "-w-q"));
    put(&moved, &[&anew[0], &anew[1], &prompt(60.0), &said(69.0), &prompt(70.0)]);
    assert_eq!(names(&r.poll(now(71.0))), ["reply_done", "prompt"]);

    // Copied somewhere else a piece at a time.
    let copied = dir.path().join(CLAUDE.replace("-w-p", "-w-r"));
    put(&copied, &[&anew[0]]);
    assert!(r.poll(now(71.2)).is_empty());
    put(&copied, &[&anew[0], &anew[1], &anew[2], &anew[3]]);
    assert!(r.poll(now(71.4)).is_empty());

    // A subagent has the session's name too, and starts with lines older than the newest of the session's.
    let sub = dir.path().join(".claude/projects/-w-q/s1/subagents/agent-1.jsonl");
    put(&sub, &[&bash(65.0, "t9", "git commit -m x"), &ran(66.0, "t9", json!({ "stdout": "[main abc1234] x" }))]);
    assert_eq!(names(&r.poll(now(72.0))), ["agent_commit"]);
}

#[test]
fn history_from_before_kairos_stays_unread_when_its_log_is_written_again() {
    let dir = tempfile::tempdir().unwrap();
    let ask = |secs: f64| claude("user", secs, json!("fix the parser"), json!({}));
    let agy_log = dir.path().join(".gemini/antigravity/brain/c1/.system_generated/logs/transcript.jsonl");
    let input = |step: usize, secs: f64| agy(step, secs, "USER_EXPLICIT", "USER_INPUT", json!({ "content": "<USER_REQUEST>fix it</USER_REQUEST>" }));
    let start = timestamp(&ask(0.0)).unwrap();
    for (tool, log, old, new) in [
        (Tool::Claude, dir.path().join(CLAUDE), [ask(0.0), said(9.0), ask(10.0)], ask(200.0)),
        (Tool::Antigravity, agy_log, [input(0, 0.0), agy(1, 9.0, "MODEL", "PLANNER_RESPONSE", json!({ "content": "Done." })), input(2, 10.0)], input(3, 200.0)),
    ] {
        put(&log, &old.iter().collect::<Vec<_>>());
        let mut r = Reader::new(tool, dir.path());
        assert!(r.poll(start + 100.0).is_empty());
        assert!(r.poll(start + 110.0).is_empty());
        put(&log, &[&old[0], &old[2]]);
        assert!(r.poll(start + 120.0).is_empty(), "{tool:?}: shorter");
        put(&log, &[&old[0], &old[1], &old[2], &new]);
        assert_eq!(names(&r.poll(start + 220.0)), ["prompt"], "{tool:?}: longer");
        // Emptied first, as `fs.writeFile` does.
        fs::write(&log, "").unwrap();
        assert!(r.poll(start + 221.0).is_empty());
        put(&log, &[&old[0], &old[1], &old[2], &new]);
        assert!(r.poll(start + 230.0).is_empty(), "{tool:?}: after it was empty");
    }
}

#[test]
fn what_antigravity_left_out_of_its_transcript_is_read_from_the_whole_one() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join(".gemini/antigravity/brain/c1/.system_generated/logs/transcript.jsonl");
    let words = |n: usize| vec!["word"; n].join(" ");
    let steps = |ask: &str, cmd: Value, say: &str| {
        vec![
            agy(0, 0.0, "USER_EXPLICIT", "USER_INPUT", json!({ "content": format!("<USER_REQUEST>{ask}</USER_REQUEST>") })),
            agy(1, 5.0, "MODEL", "PLANNER_RESPONSE", json!({ "tool_calls": [{ "name": "run_command", "args": { "CommandLine": cmd } }] })),
            agy(2, 50.0, "MODEL", "GENERIC", json!({ "content": "Command exited with code 0.\n\nCommand output:\n[main abc1234] x\n" })),
            agy(3, 60.0, "MODEL", "PLANNER_RESPONSE", json!({ "content": say })),
        ]
    };
    let cut = steps(
        &format!("{}\n<truncated 1000 bytes>\n{}", words(100), words(100)),
        json!("\"cat > a.rs\\n<truncated 5000 bytes>\\nEOF\""),
        &format!("{}\n<truncated 500 bytes>\n{}", words(50), words(50)),
    );
    let whole = steps(&words(400), json!("cat > a.rs <<EOF\nfn a() {}\nEOF\ngit commit -am x"), &words(200));
    put(&log, &cut.iter().collect::<Vec<_>>());
    put(&log.with_file_name("transcript_full.jsonl"), &whole.iter().collect::<Vec<_>>());
    let start = timestamp(&json!({ "timestamp": at(0.0) })).unwrap();
    let counts = |found: &[Found]| {
        found
            .iter()
            .map(|f| match &f.kind {
                Kind::Prompt { words, .. } => ("prompt", *words),
                Kind::ReplyDone { reply_words, .. } => ("reply_done", *reply_words),
                k => (k.name(), 0),
            })
            .collect::<Vec<_>>()
    };
    let read = |now: f64, saved: &str| {
        let mut r = Reader::from(Tool::Antigravity, dir.path(), saved);
        (r.poll(start + now), r.saved())
    };
    assert_eq!(counts(&read(100.0, NEW).0), [("prompt", 400), ("agent_start", 0), ("agent_commit", 0), ("reply_done", 200)]);
    // Stopped while the command ran.
    put(&log, &cut[..2].iter().collect::<Vec<_>>());
    let (_, saved) = read(20.0, NEW);
    put(&log, &cut.iter().collect::<Vec<_>>());
    assert_eq!(counts(&read(100.0, &saved).0), [("agent_commit", 0), ("reply_done", 200)]);
    // No whole one: what's there is what counts.
    fs::remove_file(log.with_file_name("transcript_full.jsonl")).unwrap();
    assert_eq!(counts(&read(100.0, NEW).0)[0], ("prompt", 203));
}
