//! Made-up events and harness logs, shared by the benchmarks in kairos-core and kairos-agent (which includes this file by path).
#![allow(dead_code)]

use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use kairos_core::event::{input_bits, Class, Event, Kind};
use kairos_core::sources::{self, Source};

static CWD_BASE: Mutex<Option<String>> = Mutex::new(None);

/// Where the logs say their sessions ran. Defaults to /w, which doesn't exist; a benchmark that needs real folders sets it first.
pub fn set_cwd_base(base: &str) {
    *CWD_BASE.lock().unwrap() = Some(base.to_string());
}

pub fn cwd(f: usize) -> String {
    format!("{}/p{f}", CWD_BASE.lock().unwrap().as_deref().unwrap_or("/w"))
}

pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

pub fn ev(ts: f64, project: &Option<String>, kind: Kind) -> Event {
    Event::new(ts, project.clone(), kind)
}

/// A few weeks of someone's day: AI turns in a terminal, editor blocks with heartbeats, terminal and test blocks, idle gaps.
pub fn synth(n: usize, projects: usize, seed: u64) -> Vec<Event> {
    let mut rng = Rng(seed | 1);
    let mut out: Vec<Event> = Vec::with_capacity(n + 200);
    let mut t = 1_760_000_000.0_f64;
    let names: Vec<String> = (0..projects).map(|i| format!("hackclub/project-{i}")).collect();
    let mut sess = 0u32;
    out.push(Event::new(t, None, Kind::Start { version: "0.1.50".into(), os: "linux".into() }));
    while out.len() < n {
        let project = Some(names[rng.below(projects)].clone());
        let mode = rng.below(10);
        let mins = 15 + rng.below(75);
        let class = match mode {
            0..=4 => Class::AgentTerminal,
            5..=7 => Class::Editor,
            8 => Class::Terminal,
            _ => Class::Testing,
        };
        out.push(ev(t, &project, Kind::Focus { class, app: None, testing: None, editor: None }));
        for m in 0..mins {
            t += 60.0;
            let bits = input_bits(t, &[t - 50.0, t - 41.0, t - 30.0, t - 12.0]);
            out.push(ev(t, &None, Kind::Present { input: Some(bits.clone()), keys: Some(bits), injected: None }));
            match mode {
                0..=4 if m % 3 == 0 => {
                    sess += 1;
                    let session = format!("s{}", sess / 12);
                    let mut p = ev(
                        t,
                        &project,
                        Kind::Prompt { words: 8 + rng.below(60), pasted: false, model: Some("claude-opus-5-5".into()), session: session.clone(), shape: None, version: None, via: None, permissions: None, text_hash: None, sent: None, sent_from: None },
                    );
                    p.harness = Some("claude-code".into());
                    out.push(p);
                    out.push(ev(t + 5.0, &project, Kind::AgentStart { session: session.clone() }));
                    for k in 0..rng.below(4) {
                        out.push(ev(t + 20.0 + k as f64 * 15.0, &project, Kind::AgentEdit { session: session.clone(), path: format!("src/file{}.rs", rng.below(40)), added: 5, removed: 2 }));
                    }
                    out.push(ev(t + 30.0 + rng.below(200) as f64, &project, Kind::ReplyDone { session, reply_words: 50 + rng.below(300), tools: 4, files_changed: 2, model: Some("claude-opus-5-5".into()), wrote: Vec::new() }));
                }
                5..=7 => {
                    out.push(ev(
                        t,
                        &project,
                        Kind::Heartbeat { at: t - 2.0, editor: Some("vscode".into()), language: Some("rust".into()), category: Some("coding".into()), path: Some(format!("src/file{}.rs", rng.below(40))), write: m % 4 == 0, ai_lines: None, human_lines: Some(3), cursor: None },
                    ));
                    if m % 4 == 0 {
                        out.push(ev(t, &project, Kind::FileSave { count: 1, paths: vec![format!("src/file{}.rs", rng.below(40))] }));
                    }
                }
                8 | 9 if m % 10 == 9 => {
                    out.push(ev(t, &project, Kind::Commit { sha: format!("{:040x}", rng.next()), files: 3, added: 40, removed: 10, authored: None, committed: None, via: None, changes: Vec::new(), replaces: None, not_before: None }));
                }
                _ => {}
            }
        }
        out.push(ev(t + 1.0, &None, Kind::Idle {}));
        t += 600.0 + rng.below(4 * 3600) as f64;
    }
    out.sort_by(|a, b| a.ts.total_cmp(&b.ts));
    out
}

pub fn iso(t: f64) -> String {
    chrono::DateTime::from_timestamp(t as i64, 0).unwrap().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// What one harness writes for a turn at `t`, as the lines of its log.
pub struct Harness {
    pub name: &'static str,
    /// Where files go under the root, for file number `i`.
    pub file: fn(&Path, usize) -> PathBuf,
    pub head: fn(usize) -> Vec<String>,
    pub turn: fn(usize, usize, f64) -> Vec<String>,
    pub make: fn(Vec<PathBuf>) -> Box<dyn Source>,
}

pub fn claude_turn(f: usize, i: usize, t: f64) -> Vec<String> {
    let c = cwd(f);
    let u = |k: usize| format!("u-{f}-{i}-{k}");
    vec![
        format!(r#"{{"type":"user","uuid":"{}","sessionId":"s{f}","cwd":"{c}","version":"2.1.330","timestamp":"{}","message":{{"role":"user","content":"please fix the failing parser test number {i} now"}}}}"#, u(0), iso(t)),
        format!(r#"{{"type":"assistant","uuid":"{}","timestamp":"{}","message":{{"model":"claude-opus-5-5","stop_reason":"tool_use","content":[{{"type":"tool_use","name":"Edit","input":{{"file_path":"{c}/a.rs"}}}}]}}}}"#, u(1), iso(t + 5.0)),
        format!(r#"{{"type":"user","uuid":"{}","timestamp":"{}","message":{{"role":"user","content":[{{"type":"tool_result","content":"ok"}}]}}}}"#, u(2), iso(t + 6.0)),
        format!(r#"{{"type":"assistant","uuid":"{}","timestamp":"{}","message":{{"model":"claude-opus-5-5","stop_reason":"end_turn","content":[{{"type":"text","text":"Fixed it in a.rs and ran the tests."}}]}}}}"#, u(3), iso(t + 60.0)),
        format!(r#"{{"type":"system","uuid":"{}","subtype":"turn_duration","timestamp":"{}"}}"#, u(4), iso(t + 61.0)),
    ]
}

pub fn codex_turn(f: usize, i: usize, t: f64) -> Vec<String> {
    let c = cwd(f);
    vec![
        format!(r#"{{"timestamp":"{}","type":"event_msg","payload":{{"type":"task_started","turn_id":"t{f}-{i}"}}}}"#, iso(t)),
        format!(r#"{{"timestamp":"{}","type":"turn_context","payload":{{"cwd":"{c}","model":"gpt-x"}}}}"#, iso(t)),
        format!(r#"{{"timestamp":"{}","type":"event_msg","payload":{{"type":"item_completed","item":{{"type":"UserMessage","content":[{{"type":"text","text":"please fix the failing parser test number {i} now"}}]}}}}}}"#, iso(t + 1.0)),
        format!(r#"{{"timestamp":"{}","type":"response_item","payload":{{"type":"custom_tool_call","name":"exec","input":"run()"}}}}"#, iso(t + 5.0)),
        format!(r#"{{"timestamp":"{}","type":"event_msg","payload":{{"type":"item_completed","item":{{"type":"FileChange","changes":{{"{c}/a.rs":{{"type":"update"}}}}}}}}}}"#, iso(t + 6.0)),
        format!(r#"{{"timestamp":"{}","type":"response_item","payload":{{"type":"message","role":"assistant","phase":"final_answer","content":[{{"type":"output_text","text":"Fixed it in a.rs."}}]}}}}"#, iso(t + 60.0)),
        format!(r#"{{"timestamp":"{}","type":"event_msg","payload":{{"type":"task_complete","turn_id":"t{f}-{i}"}}}}"#, iso(t + 61.0)),
    ]
}

pub fn qwen_turn(f: usize, i: usize, t: f64) -> Vec<String> {
    let c = cwd(f);
    vec![
        format!(r#"{{"type":"user","sessionId":"q{f}","cwd":"{c}","timestamp":"{}","message":{{"role":"user","parts":[{{"text":"please fix the failing parser test number {i} now"}}]}}}}"#, iso(t)),
        format!(r#"{{"type":"assistant","sessionId":"q{f}","cwd":"{c}","timestamp":"{}","model":"qwen3-coder","message":{{"role":"model","parts":[{{"text":"Looking at it."}},{{"functionCall":{{"id":"c{i}","name":"edit","args":{{"file_path":"{c}/a.rs"}}}}}}]}}}}"#, iso(t + 5.0)),
        format!(r#"{{"type":"tool_result","sessionId":"q{f}","cwd":"{c}","timestamp":"{}","message":{{"role":"user","parts":[{{"functionResponse":{{"id":"c{i}","name":"edit"}}}}]}},"toolCallResult":{{"callId":"c{i}","status":"success","resultDisplay":{{"fileName":"a.rs","diffStat":{{"model_added_lines":1}}}}}}}}"#, iso(t + 6.0)),
        format!(r#"{{"type":"assistant","sessionId":"q{f}","cwd":"{c}","timestamp":"{}","model":"qwen3-coder","message":{{"role":"model","parts":[{{"text":"Fixed it in a.rs."}}]}}}}"#, iso(t + 60.0)),
    ]
}

pub fn pi_head(f: usize) -> Vec<String> {
    let c = cwd(f);
    vec![format!(r#"{{"type":"session","version":3,"id":"019a9b2c-4d5e-7f60-8a1b-{f:012}","timestamp":"2026-11-24T10:15:30.123Z","cwd":"{c}"}}"#)]
}

pub fn pi_turn(f: usize, i: usize, t: f64) -> Vec<String> {
    let id = |k: usize| format!("{f:04x}{i:06x}{k:02x}");
    vec![
        format!(r#"{{"type":"message","id":"{}","parentId":null,"timestamp":"{}","message":{{"role":"user","content":[{{"type":"text","text":"add a --verbose flag to main.py and commit it {i}"}}],"timestamp":{}}}}}"#, id(0), iso(t), (t * 1000.0) as u64),
        format!(r#"{{"type":"message","id":"{}","parentId":"{}","timestamp":"{}","message":{{"role":"assistant","content":[{{"type":"text","text":"I'll add the flag."}},{{"type":"toolCall","id":"c{i}","name":"edit","arguments":{{"path":"main.py","edits":[{{"oldText":"a","newText":"b"}}]}}}}],"model":"fake-model","stopReason":"toolUse","timestamp":{}}}}}"#, id(1), id(0), iso(t + 5.0), (t * 1000.0) as u64),
        format!(r#"{{"type":"message","id":"{}","parentId":"{}","timestamp":"{}","message":{{"role":"toolResult","toolCallId":"c{i}","toolName":"edit","content":[{{"type":"text","text":"ok"}}],"details":{{"diff":"+1","patch":"--- main.py\n+++ main.py\n@@ -1 +1 @@\n-a\n+b\n"}},"isError":false,"timestamp":{}}}}}"#, id(2), id(1), iso(t + 6.0), (t * 1000.0) as u64),
        format!(r#"{{"type":"message","id":"{}","parentId":"{}","timestamp":"{}","message":{{"role":"assistant","content":[{{"type":"text","text":"Added the flag."}}],"model":"fake-model","stopReason":"stop","timestamp":{}}}}}"#, id(3), id(2), iso(t + 60.0), (t * 1000.0) as u64),
    ]
}

pub fn copilot_cli_head(f: usize) -> Vec<String> {
    let c = cwd(f);
    vec![format!(r#"{{"type":"session.start","timestamp":"2026-11-19T09:59:00Z","data":{{"sessionId":"cli-{f}","copilotVersion":"1.0.62","context":{{"cwd":"{c}","gitRoot":"{c}"}}}}}}"#)]
}

pub fn copilot_cli_turn(f: usize, i: usize, t: f64) -> Vec<String> {
    let c = cwd(f);
    vec![
        format!(r#"{{"type":"user.message","timestamp":"{}","data":{{"content":"please fix the failing parser test number {i} now","agentMode":"interactive"}}}}"#, iso(t)),
        format!(r#"{{"type":"assistant.message","timestamp":"{}","data":{{"messageId":"m{f}-{i}","content":"Looking at it.","toolRequests":[{{"toolCallId":"t{i}","name":"edit"}}]}}}}"#, iso(t + 3.0)),
        format!(r#"{{"type":"tool.execution_start","timestamp":"{}","data":{{"toolCallId":"t{i}","toolName":"edit","arguments":{{"path":"{c}/a.rs"}}}}}}"#, iso(t + 4.0)),
        format!(r#"{{"type":"tool.execution_complete","timestamp":"{}","data":{{"toolCallId":"t{i}","success":true}}}}"#, iso(t + 5.0)),
        format!(r#"{{"type":"assistant.message","timestamp":"{}","data":{{"messageId":"mf{f}-{i}","content":"Fixed it in a.rs.","toolRequests":[]}}}}"#, iso(t + 60.0)),
    ]
}

pub fn codex_head(f: usize) -> Vec<String> {
    let c = cwd(f);
    vec![format!(r#"{{"timestamp":"2026-11-19T09:59:59Z","type":"session_meta","payload":{{"id":"{f:08x}","cwd":"{c}","source":"cli","thread_source":"user","cli_version":"0.167.0"}}}}"#)]
}

pub fn none(_: usize) -> Vec<String> {
    Vec::new()
}

pub fn harnesses() -> Vec<Harness> {
    vec![
        Harness {
            name: "claude-code",
            file: |root, i| root.join(format!("-w-p{i}")).join(format!("session-{i}.jsonl")),
            head: none,
            turn: claude_turn,
            make: |roots| Box::new(sources::claude::Claude::without_t3(roots)),
        },
        Harness {
            name: "codex",
            file: |root, i| root.join("2026").join("11").join(format!("rollout-2026-11-19T10-00-00-{i:08x}.jsonl")),
            head: codex_head,
            turn: codex_turn,
            make: |roots| Box::new(sources::codex::Codex::without_t3(roots)),
        },
        Harness {
            name: "qwen-code",
            file: |root, i| root.join(format!("proj{i}")).join("chats").join(format!("q{i}.jsonl")),
            head: none,
            turn: qwen_turn,
            make: |roots| Box::new(sources::qwen::Qwen::new(roots)),
        },
        Harness {
            name: "pi",
            file: |root, i| root.join(format!("proj{i}")).join(format!("pi-{i}.jsonl")),
            head: pi_head,
            turn: pi_turn,
            make: |roots| Box::new(sources::pi::Pi::without_t3(roots)),
        },
        Harness {
            name: "copilot-cli",
            file: |root, i| root.join(format!("cli-{i}")).join("events.jsonl"),
            head: copilot_cli_head,
            turn: copilot_cli_turn,
            make: |roots| Box::new(sources::copilot_cli::CopilotCli::new(roots)),
        },
    ]
}

pub fn append(path: &Path, lines: &[String]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut w = BufWriter::new(OpenOptions::new().create(true).append(true).open(path).unwrap());
    for l in lines {
        writeln!(w, "{l}").unwrap();
    }
}

pub fn dir_bytes(root: &Path) -> u64 {
    walkdir_sum(root)
}

pub fn walkdir_sum(p: &Path) -> u64 {
    let mut n = 0;
    for e in fs::read_dir(p).into_iter().flatten().flatten() {
        let m = e.metadata().unwrap();
        n += if m.is_dir() { walkdir_sum(&e.path()) } else { m.len() };
    }
    n
}

pub fn gemini_doc(messages: usize, base: f64) -> String {
    let mut msgs = Vec::new();
    for i in 0..messages / 2 {
        let t = base + i as f64 * 120.0;
        msgs.push(format!(r#"{{"id":"u{i}","type":"user","timestamp":"{}","content":[{{"text":"please fix the failing parser test number {i} now"}}]}}"#, iso(t)));
        msgs.push(format!(
            r#"{{"id":"g{i}","type":"gemini","timestamp":"{}","content":"Fixed it in a.rs.","model":"gemini-x","toolCalls":[{{"id":"c{i}","name":"replace","status":"success","timestamp":"{}","args":{{"file_path":"/w/p/a.rs"}}}}]}}"#,
            iso(t + 60.0),
            iso(t + 5.0)
        ));
    }
    format!(r#"{{"sessionId":"g1","messages":[{}]}}"#, msgs.join(","))
}

