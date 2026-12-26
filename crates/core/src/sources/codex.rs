use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};
use walkdir::WalkDir;

use super::claude_history::appended;
use super::t3code::{woke_thread, Accounts, T3Code};
use super::tail::{now, Cuts};
use super::{string_words, tail, uri_path, work, words, Found, Source, Tail, Written};
use crate::event::{App, Ask, Kind, SKIPPED_KINDS};
use crate::parse::timestamp;
use crate::secret::{digest, prompt_hash};
use crate::{prompt_shape, prompt_stats};

const IDE_REQUEST: &str = "## My request for Codex:";
const INJECTED: [&str; 8] = [
    "<environment_context>",
    "<user_instructions>",
    "<instructions>",
    "<turn_aborted>",
    "<subagent_notification>",
    "<recommended_plugins>",
    "# AGENTS.md instructions",
    "Another language model started to solve this problem",
];
const PATCH_MARKERS: [&str; 4] = ["*** Update File: ", "*** Add File: ", "*** Delete File: ", "*** Move to: "];

pub fn default_roots() -> Vec<PathBuf> {
    let home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".codex")));
    home.map(|h| h.join("sessions")).into_iter().collect()
}

#[derive(Default)]
struct Turn {
    known: bool,
    // Not a person's session, and what kind it is.
    skip: Option<&'static str>,
    items: bool,
    session: String,
    cwd: Option<PathBuf>,
    model: Option<String>,
    version: Option<String>,
    // The Codex app's own sessions, and whether the turn running was started from its composer (it also starts turns
    // for automations, reviews and reconnects, which say so).
    desktop: bool,
    composer: bool,
    t3: bool,
    t3_prompt: Option<f64>,
    // Inside a task (task_started to task_complete), and whether a prompt began it: one typed while it runs is steered
    // into the same task, so the agent's turn goes on.
    task: bool,
    prompted: bool,
    // When the last prompt was sent.
    asked: f64,
    armed: bool,
    open: bool,
    last_ts: f64,
    reply_words: usize,
    written: Written,
    tools: usize,
    files: BTreeSet<PathBuf>,
    done: VecDeque<String>,
    asks: HashMap<String, (f64, usize)>,
    // Files a call's patch text added, taken back when its result names the files itself (the two can spell a path differently).
    texts: HashMap<String, Vec<PathBuf>>,
    // `exec` scripts' shell commands that may commit, until their output arrives, and where in the rollout the script is.
    // What a command says is never saved, only where to read it again.
    execs: HashMap<String, (String, Option<String>, u64)>,
    // Where the line being read starts.
    at: u64,
    // A forked subagent's rollout starts with its own session_meta, then copies the parent's history, the parent's
    // session_meta too. The first one says whose rollout it is.
    meta_id: Option<String>,
    // In a turn copied from the thread this one was forked from. Its lines have the fork's time.
    copied: bool,
    // Codex's lock on the thread was seen while the turn ran, and since when it's gone.
    locked: bool,
    gone: Option<f64>,
    // Closed because the lock was gone. The agent writing again shows the turn went on.
    left: bool,
}

// Patches and shell commands whose results the rollout logged, once each even if two event
// generations report the same call.
const DONE_KEPT: usize = 256;
// Between turns only the last few can still come up again, and only soon after.
const DONE_AFTER: usize = 8;
const DONE_FOR: f64 = 86400.0;

const HISTORY_KEPT: usize = 2000;
// history.jsonl is stamped in whole seconds, and as close to its rollout line as this unless the prompt waited.
const HISTORY_SLACK: f64 = 3.0;

// history.jsonl has each prompt from when the terminal's prompt box sent it. One steered into a running turn reaches the
// rollout only when the agent takes it.
#[derive(Default)]
struct History {
    files: Vec<PathBuf>,
    offsets: HashMap<PathBuf, u64>,
    // Each prompt's thread, time and digest.
    entries: VecDeque<(String, f64, [u8; 32])>,
}

impl History {
    fn add(&mut self, sessions: &Path) {
        self.files.push(sessions.with_file_name("history.jsonl"));
    }

    fn refresh(&mut self) {
        for path in &self.files {
            self.entries.extend(appended(path, &mut self.offsets).lines().filter_map(|line| {
                let v: Value = serde_json::from_str(line).ok()?;
                let session = v.get("session_id")?.as_str()?.to_string();
                Some((session, v.get("ts")?.as_f64()?, digest(v.get("text")?.as_str()?)))
            }));
        }
        while self.entries.len() > HISTORY_KEPT {
            self.entries.pop_front();
        }
    }

    // When a prompt that came at `ts` was typed, where that was a while before and after the one before it.
    fn sent(&self, session: &str, text: &str, after: f64, ts: f64) -> Option<f64> {
        let (after, text) = (after.max(ts - 600.0), digest(text));
        let of = self.entries.iter().filter(|e| e.0 == session && e.1 > after && e.1 < ts - HISTORY_SLACK && e.2 == text);
        of.map(|e| e.1).min_by(f64::total_cmp)
    }
}

// Long enough for another Codex to take the thread over, and for the last lines written to be read.
const LOCK_GONE: f64 = 180.0;

impl Turn {
    fn kept(&self) -> bool {
        self.open || self.left || self.task || self.copied || !self.execs.is_empty()
    }

    fn save(&self) -> Value {
        let done = &self.done.as_slices();
        let done: Vec<&String> = done.0.iter().chain(done.1).collect();
        let execs: BTreeMap<&String, u64> = self.execs.iter().map(|(id, run)| (id, run.2)).collect();
        if !self.open {
            return json!({
                "items": self.items, "cwd": self.cwd.as_ref().map(|c| c.to_string_lossy()), "model": self.model, "last_ts": self.last_ts,
                "done": done[done.len().saturating_sub(DONE_AFTER)..], "task": self.task, "prompted": self.prompted, "asked": self.asked,
                "open": false, "locked": self.locked, "left": self.left, "composer": self.composer, "copied": self.copied, "execs": execs,
            });
        }
        json!({
            "items": self.items, "cwd": self.cwd.as_ref().map(|c| c.to_string_lossy()), "model": self.model, "armed": self.armed,
            "last_ts": self.last_ts, "reply_words": self.reply_words, "written": self.written, "tools": self.tools,
            "files": self.files.iter().map(|f| f.to_string_lossy()).collect::<Vec<_>>(), "done": done, "texts": self.texts,
            "task": self.task, "prompted": self.prompted, "asked": self.asked, "open": self.open, "locked": self.locked, "left": self.left,
            "composer": self.composer, "copied": self.copied, "asks": self.asks, "execs": execs,
        })
    }

    fn load(path: &Path, v: &Value) -> Turn {
        let mut t = Turn::default();
        t.head(path);
        t.items = v.get("items").and_then(Value::as_bool).unwrap_or(false);
        if let Some(c) = v.get("cwd").and_then(Value::as_str) {
            t.cwd = Some(PathBuf::from(c));
        }
        t.model = v.get("model").and_then(Value::as_str).map(str::to_string);
        t.armed = v.get("armed").and_then(Value::as_bool).unwrap_or(false);
        t.open = v.get("open").and_then(Value::as_bool).unwrap_or(true);
        t.locked = v.get("locked").and_then(Value::as_bool).unwrap_or(false);
        t.left = v.get("left").and_then(Value::as_bool).unwrap_or(false);
        t.last_ts = v.get("last_ts").and_then(Value::as_f64).unwrap_or(0.0);
        t.reply_words = v.get("reply_words").and_then(Value::as_u64).unwrap_or(0) as usize;
        t.written = v.get("written").and_then(|w| serde_json::from_value(w.clone()).ok()).unwrap_or_default();
        t.tools = v.get("tools").and_then(Value::as_u64).unwrap_or(0) as usize;
        let strings = |k: &str| -> Vec<String> {
            v.get(k).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
        };
        t.files = strings("files").into_iter().map(PathBuf::from).collect();
        t.done = strings("done").into();
        t.texts = v.get("texts").and_then(|x| serde_json::from_value(x.clone()).ok()).unwrap_or_default();
        t.task = v.get("task").and_then(Value::as_bool).unwrap_or(false);
        t.prompted = v.get("prompted").and_then(Value::as_bool).unwrap_or(false);
        t.asked = v.get("asked").and_then(Value::as_f64).unwrap_or(t.last_ts);
        t.composer = v.get("composer").and_then(Value::as_bool).unwrap_or(false);
        t.copied = v.get("copied").and_then(Value::as_bool).unwrap_or(false);
        t.asks = v.get("asks").and_then(|a| serde_json::from_value(a.clone()).ok()).unwrap_or_default();
        for (id, at) in v.get("execs").and_then(Value::as_object).into_iter().flatten() {
            let Some((at, e)) = at.as_u64().and_then(|at| Some((at, tail::line_at(path, at)?))) else { continue };
            if let Some(p) = e.get("payload").filter(|p| p.get("call_id").and_then(Value::as_str) == Some(id)) {
                t.at = at;
                t.exec(p);
            }
        }
        t
    }

    fn exec(&mut self, p: &Value) {
        let script = p.get("input").and_then(Value::as_str).and_then(exec_commands);
        if let (Some(id), Some((cmd, dir))) = (p.get("call_id").and_then(Value::as_str), script.filter(|(c, _)| c.contains("commit"))) {
            work::remember(&mut self.execs, id.to_string(), (cmd, dir, self.at));
        }
    }

    fn fresh(&mut self, id: Option<&str>) -> bool {
        let Some(id) = id.filter(|i| !i.is_empty()) else { return true };
        if self.done.iter().any(|d| d == id) {
            return false;
        }
        if self.done.len() >= DONE_KEPT {
            self.done.pop_front();
        }
        self.done.push_back(id.to_string());
        true
    }

    fn meta(&mut self, p: &Value) {
        let id = p.get("id").or_else(|| p.get("session_id")).and_then(Value::as_str);
        if self.meta_id.as_deref().is_some_and(|first| id != Some(first)) {
            return;
        }
        self.meta_id = self.meta_id.take().or(id.map(str::to_string));
        let source = p.get("source");
        self.known = true;
        // An object source is a subagent or Codex's own work, except ChatGPT's and Atlas's front ends, which Codex counts
        // among people's sessions (rollout INTERACTIVE_SESSION_SOURCES).
        let front_end = |s: &Value| matches!(s.get("custom").and_then(Value::as_str), Some("chatgpt" | "atlas"));
        let thread = p.get("thread_source").and_then(Value::as_str).filter(|s| !matches!(*s, "user" | "tui_side_chat"));
        let other = source.filter(|s| (s.is_object() && !front_end(s)) || s.as_str() == Some("exec"));
        self.skip = thread.map(thread_kind).or_else(|| other.map(source_kind));
        if let Some(id) = id {
            self.session = id.to_string();
        }
        if let Some(c) = p.get("cwd").and_then(Value::as_str).and_then(folder) {
            self.cwd = Some(c);
        }
        if let Some(v) = p.get("cli_version").and_then(Value::as_str) {
            self.version = Some(v.to_string());
        }
        self.desktop = p.get("originator").and_then(Value::as_str) == Some("Codex Desktop");
        self.t3 = p.get("originator").and_then(Value::as_str) == Some("T3 Code");
    }

    // Tail skips history on first run, so a session's metadata line may never reach feed().
    fn head(&mut self, path: &Path) {
        self.known = true;
        self.session = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let mut line = String::new();
        let Ok(f) = File::open(path) else { return };
        if BufReader::new(f).read_line(&mut line).is_err() {
            return;
        }
        if let Ok(e) = serde_json::from_str::<Value>(&line) {
            if e.get("type").and_then(Value::as_str) == Some("session_meta") {
                if let Some(p) = e.get("payload") {
                    self.meta(p);
                }
            }
        }
    }

    fn close(&mut self, ts: f64, out: &mut Vec<Found>) {
        if !self.open {
            return;
        }
        self.open = false;
        self.armed = false;
        out.push(Found {
            ts,
            cwd: self.cwd.clone(),
            kind: Kind::ReplyDone {
                session: self.session.clone(),
                reply_words: self.reply_words,
                tools: self.tools,
                files_changed: self.files.len(),
                model: self.model.clone(),
                wrote: self.written.list(ts, self.reply_words),
            },
        });
    }

    // Codex holds a lock on a thread for as long as it has it open, and never lets go of one while its turn runs. The
    // lock a killed Codex left is deleted by the next Codex that starts (rollout/src/writer_lock.rs, 0.160).
    fn check_lock(&mut self, locks: &Path, now: f64, out: &mut Vec<Found>) {
        if locks.join(format!("{}.lock", self.session)).exists() {
            (self.locked, self.gone) = (true, None);
        } else if self.locked && locks.join(".coordination.lock").exists() {
            if now - *self.gone.get_or_insert(now) >= LOCK_GONE {
                let last = self.last_ts;
                self.close(last, out);
                self.left = true;
            }
        }
    }

    fn t3_typed(&mut self, text: &str, id: Option<&str>, ts: f64, t3: &mut T3Code) -> Option<bool> {
        if self.session.is_empty() {
            return None;
        }
        if woke_thread(text) {
            if self.t3 || t3.knows(&self.session) {
                self.t3 = true;
                return Some(false);
            }
            return None;
        }
        let res = if self.t3 {
            t3.typed(&self.session, self.t3_prompt, ts)
        } else {
            t3.typed_now(&self.session, self.t3_prompt, ts)
        };
        // `codex resume` in a terminal: the TUI names each prompt with a plain UUID. T3 Code gives Codex no name or its
        // own message's, and the ones it makes up itself (`message:...`) are no plain UUID.
        let res = if res == Some(false) && id.is_some_and(|id| plain_uuid(id) && t3.lacks(id) == Some(true)) { Some(true) } else { res };
        if self.t3 || res.is_some() {
            self.t3 = true;
            self.t3_prompt = Some(ts);
        }
        res
    }

    #[allow(clippy::too_many_arguments)]
    fn prompt(&mut self, ts: f64, text: &str, image: bool, id: Option<&str>, t3: &mut T3Code, history: &History, out: &mut Vec<Found>) {
        let text = text.split_once(IDE_REQUEST).map_or(text, |(_, r)| r).trim();
        if INJECTED.iter().any(|p| text.starts_with(p)) || (text.is_empty() && !image) {
            return;
        }
        if self.t3_typed(text, id, ts, t3) == Some(false) {
            if !(self.task && self.prompted && self.open) {
                let last = self.last_ts;
                self.close(last.min(ts), out);
            }
            return;
        }
        let (words, pasted) = prompt_stats(text);
        let steered = self.task && self.prompted && self.open;
        let sent = steered.then(|| history.sent(&self.session, text, self.asked, ts)).flatten();
        self.asked = sent.unwrap_or(ts);
        if !steered {
            let last = self.last_ts;
            self.close(last.min(ts), out);
            self.armed = true;
            self.open = true;
            self.reply_words = 0;
            self.written.clear();
            self.tools = 0;
            self.files.clear();
            self.texts.clear();
            (self.locked, self.gone, self.left) = (false, None, false);
        }
        self.prompted = self.task;
        self.last_ts = ts;
        out.push(Found {
            ts,
            cwd: self.cwd.clone(),
            kind: Kind::Prompt {
                words,
                pasted,
                model: None,
                session: self.session.clone(),
                shape: Some(prompt_shape(text)),
                version: self.version.clone(),
                via: (self.desktop && self.composer).then_some(App::CodexApp),
                permissions: None,
                text_hash: prompt_hash(&self.session, text),
                sent,
                sent_from: None,
            },
        });
    }

    fn add_file(&mut self, path: &str) -> Option<PathBuf> {
        let file = self.cwd.clone().unwrap_or_default().join(path);
        self.files.insert(file.clone()).then_some(file)
    }
}

fn thread_kind(thread: &str) -> &'static str {
    SKIPPED_KINDS.into_iter().find(|k| k.strip_prefix("thread:") == Some(thread)).unwrap_or("thread:other")
}

fn source_kind(source: &Value) -> &'static str {
    if source.as_str() == Some("exec") {
        return "source:exec";
    }
    match source.as_object().and_then(|o| o.keys().next()).map(String::as_str) {
        Some("custom") => "source:custom",
        Some("internal") => "source:internal",
        Some("subagent") => "source:subagent",
        _ => "source:other",
    }
}

// Ids start with the time they were made (UUIDv7), and a copied turn keeps its own while its lines (`ts`) have the fork's
// time. A turn started after the clock went back has an older id too, but its lines are as old.
fn copied(turn: &str, session: &str, ts: f64) -> bool {
    let made = |id: &str| {
        let v7 = plain_uuid(id) && id.as_bytes()[14] == b'7';
        v7.then(|| u64::from_str_radix(&id[..13].replace('-', ""), 16).ok()).flatten()
    };
    made(turn).zip(made(session)).is_some_and(|(turn, session)| turn < session && (ts * 1000.0).round() as u64 >= session)
}

fn plain_uuid(id: &str) -> bool {
    id.len() == 36 && id.bytes().enumerate().all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() })
}

fn patch_paths(v: &Value, found: &mut Vec<String>) {
    match v {
        Value::String(s) if s.contains("*** Begin Patch") => {
            for line in s.lines() {
                let line = line.trim();
                if let Some(p) = PATCH_MARKERS.iter().find_map(|m| line.strip_prefix(m)) {
                    found.push(p.trim().to_string());
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|x| patch_paths(x, found)),
        Value::Object(m) => m.values().for_each(|x| patch_paths(x, found)),
        _ => {}
    }
}

// `add` and `delete` carry the whole file, `update` a unified diff (and `move_path` when it also renamed the file).
fn patch(t: &mut Turn, ts: f64, id: Option<&str>, changes: Option<&Value>, out: &mut Vec<Found>) {
    let Some(changes) = changes.and_then(Value::as_object) else { return };
    if !t.fresh(id) {
        return;
    }
    for (path, c) in changes {
        let text = |k: &str| c.get(k).and_then(Value::as_str);
        let counts = match c.get("type").and_then(Value::as_str) {
            Some("add") => (text("content").map_or(0, work::line_count), 0),
            Some("delete") => (0, text("content").map_or(0, work::line_count)),
            Some("update") => text("unified_diff").map_or((0, 0), work::patch_counts),
            _ => continue,
        };
        if t.open {
            for file in id.and_then(|i| t.texts.remove(i)).into_iter().flatten() {
                t.files.remove(&file);
            }
            t.add_file(path);
        }
        let path = text("move_path").filter(|m| !m.is_empty()).unwrap_or(path);
        work::edit(ts, t.cwd.as_deref(), &t.session, path, counts, out);
    }
}

// exec runs a JS script whose shell commands are the `cmd` strings of its tools.exec_command({...}) calls. A script that
// builds one any other way, or runs them in different folders, is left alone.
fn exec_commands(script: &str) -> Option<(String, Option<String>)> {
    const CALL: &str = "tools.exec_command(";
    let calls: Vec<(String, Option<String>)> =
        script.match_indices(CALL).filter_map(|(i, _)| exec_args(&script[i + CALL.len()..])).collect();
    let dir = calls.first()?.1.clone();
    calls.iter().all(|c| c.1 == dir).then(|| (calls.iter().map(|c| c.0.as_str()).collect::<Vec<_>>().join("\n"), dir))
}

fn exec_args(s: &str) -> Option<(String, Option<String>)> {
    let mut r = s.trim_start().strip_prefix('{')?;
    let (mut cmd, mut dir) = (None, None);
    loop {
        r = r.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
        if r.starts_with('}') {
            return Some((cmd?, dir));
        }
        let (key, rest) = if r.starts_with(['"', '\'']) {
            js_string(r)?
        } else {
            let n = r.find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$')).unwrap_or(r.len());
            (r[..n].to_string(), &r[n..])
        };
        r = rest.trim_start().strip_prefix(':')?.trim_start();
        if r.starts_with(['"', '\'', '`']) {
            let (v, rest) = js_string(r)?;
            match key.as_str() {
                "cmd" => cmd = Some(v),
                "workdir" => dir = Some(v),
                _ => {}
            }
            r = rest;
        } else {
            let end = r.find([',', '}'])?;
            if matches!(key.as_str(), "cmd" | "workdir") || r[..end].contains(['[', '(', '{', '"', '\'', '`']) {
                return None;
            }
            r = &r[end..];
        }
    }
}

fn js_string(s: &str) -> Option<(String, &str)> {
    let mut chars = s.char_indices();
    let quote = chars.next()?.1;
    let mut out = String::new();
    while let Some((i, c)) = chars.next() {
        if c == quote {
            return Some((out, &s[i + 1..]));
        }
        // A template that fills something in: what ran isn't in the script.
        if quote == '`' && c == '$' && s[i + 1..].starts_with('{') {
            return None;
        }
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next()?.1 {
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            '\n' => {}
            digits @ ('u' | 'x') => {
                let n = if digits == 'u' { 4 } else { 2 };
                let hex: String = (&mut chars).take(n).map(|(_, c)| c).collect();
                out.push(u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32).filter(|_| hex.len() == n)?);
            }
            other => out.push(other),
        }
    }
    None
}

// What a finished exec script printed, after the status line. Nothing printed says nothing about its commands.
fn exec_output(v: Option<&Value>) -> Option<String> {
    let mut texts = v?.as_array()?.iter().filter_map(|c| c.get("text").and_then(Value::as_str));
    texts.next().filter(|h| h.starts_with("Script completed"))?;
    let body = texts.collect::<Vec<_>>().join("\n");
    (!body.trim().is_empty()).then_some(body)
}

// A commit seen twice (an exec script and the command it ran, when both are logged) counts once.
fn agent_commits(t: &mut Turn, ts: f64, cwd: Option<&Path>, command: &str, output: &str, succeeded: bool, out: &mut Vec<Found>) {
    let mut found = Vec::new();
    work::commits(ts, cwd, &t.session, command, output, succeeded, &mut found);
    for f in found {
        if matches!(&f.kind, Kind::AgentCommit { sha: Some(sha), .. } if !t.fresh(Some(sha))) {
            continue;
        }
        out.push(f);
    }
}

fn command(t: &mut Turn, ts: f64, id: Option<&str>, v: &Value, out: &mut Vec<Found>) {
    let argv: Vec<&str> = match v.get("command") {
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect(),
        Some(Value::String(s)) => vec![s.as_str()],
        _ => return,
    };
    let output = ["aggregated_output", "stdout"].iter().find_map(|k| v.get(*k).and_then(Value::as_str)).unwrap_or("");
    if !argv.iter().any(|a| a.contains("commit")) || !t.fresh(id) {
        return;
    }
    let cwd = v.get("cwd").and_then(Value::as_str).and_then(folder).or_else(|| t.cwd.clone());
    agent_commits(t, ts, cwd.as_deref(), &work::shell_join(argv), output, v.get("exit_code").and_then(Value::as_i64) == Some(0), out);
}

// Codex 0.167 names a command's folder with a file:// URI.
pub(crate) fn folder(s: &str) -> Option<PathBuf> {
    if s.starts_with("file://") {
        uri_path(s)
    } else {
        Some(PathBuf::from(s))
    }
}

// Subagent and `codex exec` rollouts count too.
fn agent_work(t: &mut Turn, ts: f64, ty: &str, p: &Value, out: &mut Vec<Found>) {
    if ty != "event_msg" {
        return;
    }
    match p.get("type").and_then(Value::as_str) {
        Some("item_completed") => {
            let Some(item) = p.get("item") else { return };
            let id = item.get("id").and_then(Value::as_str);
            match item.get("type").and_then(Value::as_str) {
                Some("FileChange") if item.get("status").and_then(Value::as_str) == Some("completed") => {
                    patch(t, ts, id, item.get("changes"), out)
                }
                Some("CommandExecution") => command(t, ts, id, item, out),
                _ => {}
            }
        }
        Some("patch_apply_end") if p.get("success").and_then(Value::as_bool) == Some(true) => {
            patch(t, ts, p.get("call_id").and_then(Value::as_str), p.get("changes"), out)
        }
        Some("exec_command_end") => command(t, ts, p.get("call_id").and_then(Value::as_str), p, out),
        _ => {}
    }
}

fn feed(t: &mut Turn, e: &Value, t3: &mut T3Code, history: &History, out: &mut Vec<Found>) {
    let Some(ts) = timestamp(e) else { return };
    let Some(p) = e.get("payload") else { return };
    let ty = e.get("type").and_then(Value::as_str).unwrap_or("");
    let pt = p.get("type").and_then(Value::as_str).unwrap_or("");
    if ty == "session_meta" {
        t.meta(p);
        return;
    }
    if (ty, pt) == ("event_msg", "task_started") {
        t.copied = p.get("turn_id").and_then(Value::as_str).is_some_and(|id| copied(id, &t.session, ts));
    }
    if t.copied {
        return;
    }
    agent_work(t, ts, ty, p, out);
    if t.skip.is_some() {
        return;
    }
    t.gone = None;
    let works = match pt {
        "message" => p.get("role").and_then(Value::as_str) == Some("assistant"),
        _ => matches!(pt, "function_call" | "custom_tool_call" | "local_shell_call"),
    };
    if t.left && ty == "response_item" && works {
        (t.open, t.left, t.locked) = (true, false, false);
        (t.reply_words, t.tools) = (0, 0);
        t.written.clear();
        t.files.clear();
        out.push(Found { ts, cwd: t.cwd.clone(), kind: Kind::AgentStart { session: t.session.clone() } });
    }
    match (ty, pt) {
        ("turn_context", _) => {
            if let Some(c) = p.get("cwd").and_then(Value::as_str).and_then(folder) {
                t.cwd = Some(c);
            }
            if let Some(m) = p.get("model").and_then(Value::as_str) {
                t.model = Some(m.to_string());
            }
        }
        ("event_msg", "task_started") => {
            let last = t.last_ts;
            t.close(last, out);
            t.left = false;
            (t.task, t.prompted) = (true, false);
            let trigger = p.pointer("/turn_attribution/turn_trigger").and_then(Value::as_str);
            t.composer = trigger.map_or(true, |k| matches!(k, "composer" | "composer_queue" | "edit_user_message"));
        }
        ("event_msg", "task_complete" | "turn_aborted") => {
            t.close(ts, out);
            t.left = false;
            (t.task, t.prompted) = (false, false);
        }
        ("event_msg", "user_message") if !t.items => {
            t.prompt(ts, p.get("message").and_then(Value::as_str).unwrap_or(""), false, p.get("client_id").and_then(Value::as_str), t3, history, out);
        }
        ("event_msg", "item_completed") => {
            let Some(item) = p.get("item") else { return };
            match item.get("type").and_then(Value::as_str) {
                Some("UserMessage") => {
                    t.items = true;
                    let content: Vec<&Value> =
                        item.get("content").and_then(Value::as_array).into_iter().flatten().collect();
                    let text: Vec<&str> = content
                        .iter()
                        .filter(|c| c.get("type").and_then(Value::as_str) == Some("text"))
                        .filter_map(|c| c.get("text").and_then(Value::as_str))
                        .collect();
                    let image = content.iter().any(|c| c.get("type").and_then(Value::as_str) == Some("image"));
                    t.prompt(ts, &text.join("\n"), image, item.get("client_id").and_then(Value::as_str), t3, history, out);
                }
                Some("FileChange") if t.open => {
                    t.last_ts = ts;
                    for path in item.get("changes").and_then(Value::as_object).into_iter().flat_map(|m| m.keys()) {
                        t.add_file(path);
                    }
                }
                _ => {}
            }
        }
        ("response_item", "message") if t.open => {
            if p.get("role").and_then(Value::as_str) == Some("assistant") {
                t.last_ts = ts;
                for c in p.get("content").and_then(Value::as_array).into_iter().flatten() {
                    if c.get("type").and_then(Value::as_str) == Some("output_text") {
                        let n = c.get("text").and_then(Value::as_str).map_or(0, words);
                        t.reply_words += n;
                        t.written.add(ts, n);
                    }
                }
            }
        }
        ("response_item", "function_call" | "custom_tool_call" | "local_shell_call") if t.open => {
            t.last_ts = ts;
            if t.armed {
                t.armed = false;
                out.push(Found { ts, cwd: t.cwd.clone(), kind: Kind::AgentStart { session: t.session.clone() } });
            }
            t.tools += 1;
            if let (Some("request_user_input"), Some(id)) = (p.get("name").and_then(Value::as_str), p.get("call_id").and_then(Value::as_str)) {
                let shown = p
                    .get("arguments")
                    .and_then(Value::as_str)
                    .and_then(|a| serde_json::from_str::<Value>(a).ok())
                    .and_then(|a| a.get("questions").map(|q| string_words(q, usize::MAX)))
                    .unwrap_or(0);
                work::remember(&mut t.asks, id.to_string(), (ts, shown));
            }
            let call = p.get("call_id").and_then(Value::as_str);
            // exec wraps patches in escaped JS strings; its patch_apply_end names the files
            if p.get("name").and_then(Value::as_str) == Some("exec") {
                t.exec(p);
            } else {
                let args: Option<Value> =
                    p.get("arguments").and_then(Value::as_str).and_then(|a| serde_json::from_str(a).ok());
                let mut found = Vec::new();
                for v in [p.get("input"), p.get("action"), args.as_ref()].into_iter().flatten() {
                    patch_paths(v, &mut found);
                }
                let added: Vec<PathBuf> = found.iter().filter_map(|f| t.add_file(f)).collect();
                if let Some(id) = call.filter(|_| !added.is_empty()) {
                    work::remember(&mut t.texts, id.to_string(), added);
                }
            }
        }
        ("response_item", "custom_tool_call_output") => {
            let Some((command, dir, _)) = p.get("call_id").and_then(Value::as_str).and_then(|id| t.execs.remove(id)) else { return };
            let Some(output) = exec_output(p.get("output")) else { return };
            let cwd = dir.as_deref().and_then(folder).or_else(|| t.cwd.clone());
            // Only a printed sha tells a commit here from the same one logged as its own command.
            agent_commits(t, ts, cwd.as_deref(), &command, &output, false, out);
        }
        ("response_item", "function_call_output") => {
            let asked = p.get("call_id").and_then(Value::as_str).and_then(|id| t.asks.remove(id));
            if let Some((asked, shown_words)) = asked {
                let answer_words = p.get("output").and_then(Value::as_str).map_or(0, words);
                let kind = Kind::Answered { session: t.session.clone(), asked, why: Ask::Question, shown_words, answer_words };
                out.push(Found { ts, cwd: t.cwd.clone(), kind });
            }
        }
        _ => {}
    }
}

pub struct Codex {
    tail: Tail,
    turns: HashMap<PathBuf, Turn>,
    // The newest line read from each thread. Codex writes a thread's lines out again (unarchiving moves the rollout back
    // with a new time, migrating an old one rewrites it, a compressed one is put back), and those must not be reported twice.
    read: HashMap<String, f64>,
    cuts: Cuts,
    // A thread that isn't in `read` was there before the first listing or aged out of it, so its lines up to here were
    // never this reader's to report.
    floor: f64,
    listed: bool,
    roots: Vec<PathBuf>,
    archived: Vec<PathBuf>,
    accounts: Accounts,
    t3: T3Code,
    t3_prompts: HashMap<String, f64>,
    history: History,
    // Skipped sessions already counted, and the kinds of the ones not reported yet.
    counted: HashSet<String>,
    skipped: BTreeMap<String, u64>,
}

// An archived thread can be opened again months later.
const READ_KEPT: f64 = 365.0 * 86400.0;

impl Codex {
    pub fn new(roots: Vec<PathBuf>) -> Codex {
        Codex { accounts: Accounts::new("codex"), ..Codex::with_t3(roots, T3Code::new(super::t3code::default_dbs())) }
    }

    /// Codex inside WSL: T3 Code on Windows starts its sessions on Windows.
    pub fn without_t3(roots: Vec<PathBuf>) -> Codex {
        Codex::with_t3(roots, T3Code::new(Vec::new()))
    }

    pub(super) fn with_t3(roots: Vec<PathBuf>, t3: T3Code) -> Codex {
        let archived = roots.iter().filter_map(|r| Some(r.parent()?.join("archived_sessions"))).collect();
        let tail = Tail::new(roots.clone(), "jsonl", |_| false).telling();
        let mut history = History::default();
        roots.iter().for_each(|r| history.add(r));
        Codex { history, tail, turns: HashMap::new(), read: HashMap::new(), cuts: Cuts::default(), floor: 0.0, listed: false, roots, archived, accounts: Accounts::none(), t3, t3_prompts: HashMap::new(), counted: HashSet::new(), skipped: BTreeMap::new() }
    }

    fn rollouts(&self) -> Vec<PathBuf> {
        rollouts_in(self.roots.iter().chain(&self.archived))
    }

    fn add_home(&mut self, sessions: PathBuf) -> [PathBuf; 2] {
        let archived = sessions.with_file_name("archived_sessions");
        self.history.add(&sessions);
        self.roots.push(sessions.clone());
        self.archived.push(archived.clone());
        [sessions, archived]
    }

    fn seed(&mut self, files: impl IntoIterator<Item = PathBuf>, at: f64) {
        for path in files {
            if let Some(thread) = thread_of(&path) {
                self.read.entry(thread.to_string()).or_insert(at);
            }
        }
    }
}

fn rollouts_in<'a>(dirs: impl IntoIterator<Item = &'a PathBuf>) -> Vec<PathBuf> {
    let all = dirs.into_iter().flat_map(|d| WalkDir::new(d).into_iter().filter_map(Result::ok));
    all.filter(|e| e.file_type().is_file()).map(|e| e.into_path()).collect()
}

// rollout-<time>-<thread>.jsonl (.zst once compressed), or rollout-<time>-<thread>_<rollout>.jsonl for a reverted thread.
fn thread_of(path: &Path) -> Option<&str> {
    let ids = path.file_stem()?.to_str()?.strip_prefix("rollout-")?.get(20..)?;
    ids.split(['_', '.']).next()
}

impl Source for Codex {
    fn health(&mut self) -> super::Health {
        super::Health { skipped: std::mem::take(&mut self.skipped), ..self.tail.health() }
    }

    fn name(&self) -> &'static str {
        "codex"
    }

    fn poll(&mut self) -> Vec<Found> {
        let mut out = Vec::new();
        if !self.listed {
            self.listed = true;
            // The first listing skips every rollout there, so what they hold is never read, and must stay unread if one is rewritten.
            self.seed(self.rollouts(), now());
        }
        for home in self.accounts.changed() {
            let sessions = home.join("sessions");
            if self.tail.join(sessions.clone()) {
                let dirs = self.add_home(sessions);
                self.seed(rollouts_in(&dirs), now());
            }
        }
        self.history.refresh();
        let floor = self.floor;
        let history = &self.history;
        let (turns, read, t3, t3_prompts) = (&mut self.turns, &mut self.read, &mut self.t3, &mut self.t3_prompts);
        let (counted, skipped) = (&mut self.counted, &mut self.skipped);
        // A rollout read from its start still sets up its turn from the lines already read, but reports only what's newer.
        let cuts = &mut self.cuts;
        self.tail.poll_lines_at(|path, line, at, part| {
            let Ok(e) = serde_json::from_str::<Value>(line) else { return };
            let Some(ts) = timestamp(&e) else { return };
            let t = turns.entry(path.to_path_buf()).or_default();
            if !t.known {
                t.head(path);
            }
            if cuts.begins(path, part) {
                cuts.set(path, read.get(&t.session).copied().unwrap_or(floor));
            }
            let replaying = cuts.old(path, ts);
            if !replaying && t.t3_prompt.is_none() && !t.session.is_empty() {
                if let Some(&at) = t3_prompts.get(&t.session) {
                    t.t3 = true;
                    t.t3_prompt = Some(at);
                }
            }
            let before = out.len();
            t.at = at;
            feed(t, &e, t3, history, &mut out);
            if replaying {
                out.truncate(before);
            } else if let Some(kind) = &t.skip {
                if !counted.contains(&t.session) {
                    counted.insert(t.session.clone());
                    *skipped.entry(kind.to_string()).or_default() += 1;
                }
            }
            if let Some(at) = t.t3_prompt {
                if !t.session.is_empty() {
                    let p = t3_prompts.entry(t.session.clone()).or_insert(at);
                    *p = p.max(at);
                }
            }
            if !t.session.is_empty() {
                let r = read.entry(t.session.clone()).or_insert(ts);
                *r = r.max(ts);
            }
        });
        self.cuts.polled();
        for (path, t) in turns.iter_mut().filter(|(_, t)| t.open) {
            if let Some(home) = self.roots.iter().find(|r| path.starts_with(r)).and_then(|r| r.parent()) {
                t.check_lock(&home.join("thread-writer-locks"), now(), &mut out);
            }
        }
        let skipped = self.tail.take_skipped();
        self.seed(skipped, now());
        // Never past now: a clock that once ran ahead would raise the floor over every thread started after it's set right.
        let newest = self.read.values().copied().fold(f64::MIN, f64::max).min(now());
        self.floor = self.floor.max(newest - READ_KEPT);
        self.read.retain(|_, ts| *ts > newest - READ_KEPT);
        self.t3_prompts.retain(|_, ts| *ts > newest - READ_KEPT);
        self.turns.retain(|p, _| p.exists());
        out.sort_by(|a, b| a.ts.total_cmp(&b.ts));
        out
    }

    fn state(&self) -> Value {
        let mut state = self.tail.state();
        state["read"] = json!(self.read);
        state["floor"] = json!(self.floor);
        state["t3_prompts"] = json!(self.t3_prompts);
        let late = |t: &Turn| !t.done.is_empty() && self.read.get(&t.session).is_some_and(|ts| now() - ts < DONE_FOR);
        let open: Map<String, Value> =
            self.turns.iter().filter(|(_, t)| t.kept() || late(t)).map(|(p, t)| (p.to_string_lossy().into_owned(), t.save())).collect();
        state["turns"] = Value::Object(open);
        state
    }

    fn start_at(&mut self, t: f64) {
        self.tail.start_at(t);
        self.t3.read_all();
        self.listed = true;
        self.seed(self.rollouts(), t);
    }

    fn restore(&mut self, state: &Value) {
        self.tail.restore(state);
        for sessions in self.tail.joined().to_vec() {
            self.add_home(sessions);
        }
        for (p, t) in state.get("turns").and_then(Value::as_object).into_iter().flatten() {
            let path = PathBuf::from(p);
            let turn = Turn::load(&path, t);
            self.turns.insert(path, turn);
        }
        let since = state.get("since").and_then(Value::as_f64);
        self.listed = since.is_some();
        if let Some(read) = state.get("read").and_then(Value::as_object) {
            self.read.extend(read.iter().filter_map(|(k, v)| Some((k.clone(), v.as_f64()?))));
        }
        if let Some(prompts) = state.get("t3_prompts").and_then(Value::as_object) {
            self.t3_prompts.extend(prompts.iter().filter_map(|(k, v)| Some((k.clone(), v.as_f64()?))));
        }
        if let Some(floor) = state.get("floor").and_then(Value::as_f64) {
            self.floor = floor;
            return;
        }
        // Saved before threads were kept, or before unknown ones were cut: what the rollouts held at the last poll was
        // read, and so was every archived one. A little before it, for lines Codex was still writing out then.
        let Some(since) = since else { return };
        let saved = state.get("files").and_then(Value::as_object).into_iter().flat_map(|f| f.keys()).map(PathBuf::from);
        let archived = self.archived.iter().flat_map(|d| WalkDir::new(d).into_iter().filter_map(Result::ok).map(|e| e.into_path()));
        let known: Vec<PathBuf> = saved.chain(archived).collect();
        self.seed(known, since - 10.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(lines: &[&str]) -> Vec<Found> {
        let mut t = Turn::default();
        let mut out = Vec::new();
        for l in lines {
            feed(&mut t, &serde_json::from_str(l).unwrap(), &mut T3Code::new(Vec::new()), &History::default(), &mut out);
        }
        out
    }

    fn names(out: &[Found]) -> Vec<&'static str> {
        out.iter().map(|f| f.kind.name()).collect()
    }

    const META: &str = r#"{"timestamp":"2026-11-19T09:59:59Z","type":"session_meta","payload":{"id":"s1","cwd":"/w/p","source":"cli","thread_source":"user","cli_version":"0.167.0"}}"#;
    const START: &str = r#"{"timestamp":"2026-11-19T10:00:00Z","type":"event_msg","payload":{"type":"task_started","turn_id":"t1"}}"#;
    const CTX: &str = r#"{"timestamp":"2026-11-19T10:00:00Z","type":"turn_context","payload":{"cwd":"/w/p","model":"gpt-x"}}"#;
    const USER: &str = r#"{"timestamp":"2026-11-19T10:00:01Z","type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage","content":[{"type":"text","text":"please fix the failing parser test now"}]}}}"#;
    const SAY: &str = r#"{"timestamp":"2026-11-19T10:00:03Z","type":"response_item","payload":{"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"Looking at it."}]}}"#;
    const TOOL: &str = r#"{"timestamp":"2026-11-19T10:00:05Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","input":"run()"}}"#;
    const EDIT: &str = r#"{"timestamp":"2026-11-19T10:00:06Z","type":"event_msg","payload":{"type":"item_completed","item":{"type":"FileChange","changes":{"/w/p/a.rs":{"type":"update"}}}}}"#;
    const FINAL: &str = r#"{"timestamp":"2026-11-19T10:01:00Z","type":"response_item","payload":{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"Fixed it in a.rs."}]}}"#;
    const DONE: &str = r#"{"timestamp":"2026-11-19T10:01:01Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"t1"}}"#;
    const ABORT: &str = r#"{"timestamp":"2026-11-19T10:00:30Z","type":"event_msg","payload":{"type":"turn_aborted","reason":"interrupted"}}"#;

    #[test]
    fn a_prompt_typed_in_the_codex_app_composer_says_so() {
        let via = |meta: &str, start: &str| {
            run(&[meta, start, CTX, USER]).into_iter().find_map(|f| match f.kind {
                Kind::Prompt { via, .. } => Some(via),
                _ => None,
            })
        };
        let app = META.replace(r#""source":"cli""#, r#""originator":"Codex Desktop","source":"vscode""#);
        let started = |trigger: &str| START.replace(r#""turn_id":"t1""#, &format!(r#""turn_id":"t1","turn_attribution":{{"turn_trigger":"{trigger}"}}"#));
        assert_eq!(via(&app, START), Some(Some(App::CodexApp)));
        assert_eq!(via(&app, &started("composer")), Some(Some(App::CodexApp)));
        assert_eq!(via(&app, &started("automation_heartbeat_x")), Some(None));
        assert_eq!(via(META, &started("composer")), Some(None), "the CLI");
        let vscode = META.replace(r#""source":"cli""#, r#""originator":"codex_vscode","source":"vscode""#);
        assert_eq!(via(&vscode, START), Some(None));
    }

    #[test]
    fn a_turn_becomes_prompt_start_done() {
        let out = run(&[META, START, CTX, USER, SAY, TOOL, EDIT, FINAL, DONE]);
        assert_eq!(names(&out), ["prompt", "agent_start", "reply_done"]);
        assert_eq!(out[0].cwd.as_deref(), Some(Path::new("/w/p")));
        match &out[0].kind {
            Kind::Prompt { words, pasted, model, session, shape, version, .. } => {
                assert_eq!((*words, *pasted, session.as_str(), version.as_deref()), (7, false, "s1", Some("0.167.0")));
                assert_eq!(shape.as_ref().map(|s| (s.lines, s.sentences)), Some((1, 1)));
                assert_eq!(*model, None);
            }
            k => panic!("{k:?}"),
        }
        match &out[2].kind {
            Kind::ReplyDone { reply_words, tools, files_changed, model, .. } => {
                assert_eq!((*reply_words, *tools, *files_changed), (7, 1, 1));
                assert_eq!(model.as_deref(), Some("gpt-x"));
            }
            k => panic!("{k:?}"),
        }
        assert_eq!(out[2].ts - out[0].ts, 60.0);
    }

    #[test]
    fn legacy_user_message_and_patch_inputs() {
        let user = r#"{"timestamp":"2026-11-19T10:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"add a retry loop to the fetcher"}}"#;
        let patch = r#"{"timestamp":"2026-11-19T10:00:02Z","type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","input":"*** Begin Patch\n*** Update File: a.rs\n@@\n*** End Patch"}}"#;
        let shell = r#"{"timestamp":"2026-11-19T10:00:03Z","type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{\"command\":[\"apply_patch\",\"*** Begin Patch\\n*** Add File: b.rs\\n+x\\n*** End Patch\"]}"}}"#;
        let out = run(&[META, START, CTX, user, patch, shell, EDIT, DONE]);
        assert_eq!(names(&out), ["prompt", "agent_start", "reply_done"]);
        match &out[2].kind {
            Kind::ReplyDone { tools, files_changed, .. } => assert_eq!((*tools, *files_changed), (2, 2)),
            k => panic!("{k:?}"),
        }
    }

    #[test]
    fn interrupted_turn_closes_on_abort_or_next_prompt() {
        let out = run(&[META, START, CTX, USER, TOOL, ABORT]);
        assert_eq!(names(&out), ["prompt", "agent_start", "reply_done"]);
        assert_eq!(out[2].ts, out[0].ts + 29.0);

        let next = USER.replace("10:00:01", "10:02:00");
        let out = run(&[META, START, CTX, USER, TOOL, &START.replace("10:00:00", "10:02:00"), &next]);
        assert_eq!(names(&out), ["prompt", "agent_start", "reply_done", "prompt"]);
        assert_eq!(out[2].ts, out[1].ts);
        let out = run(&[META, CTX, USER, TOOL, &next]);
        assert_eq!(names(&out), ["prompt", "agent_start", "reply_done", "prompt"], "a rollout with no tasks");
    }

    #[test]
    fn injected_context_and_subagents_are_not_prompts() {
        let item = |text: &str| {
            format!(
                r#"{{"timestamp":"2026-11-19T10:00:01Z","type":"event_msg","payload":{{"type":"item_completed","item":{{"type":"UserMessage","content":[{{"type":"text","text":{text:?}}}]}}}}}}"#
            )
        };
        let env = item("<environment_context>\n<cwd>/w/p</cwd>\n</environment_context>");
        let agents = item("# AGENTS.md instructions for /w/p\n\nbe nice");
        let out = run(&[META, START, CTX, &env, &agents, SAY, TOOL, DONE]);
        assert!(out.is_empty());

        let ide = item("# Context from my IDE setup:\n\n## Open tabs\n- a.rs\n\n## My request for Codex:\nrename the parser struct please");
        let out = run(&[META, START, CTX, &ide, DONE]);
        assert!(matches!(&out[0].kind, Kind::Prompt { words: 5, .. }));

        let child = META.replace(r#""thread_source":"user""#, r#""thread_source":"subagent""#);
        assert!(run(&[&child, START, CTX, USER, TOOL, DONE]).is_empty());
        let exec = META.replace(r#""source":"cli""#, r#""source":"exec""#);
        assert!(run(&[&exec, START, CTX, USER, TOOL, DONE]).is_empty());
        let guardian = META.replace(r#""thread_source":"user""#, r#""thread_source":"guardian_review""#);
        assert!(run(&[&guardian, START, CTX, USER, TOOL, DONE]).is_empty());
        let spawned = META
            .replace(r#","thread_source":"user""#, "")
            .replace(r#""source":"cli""#, r#""source":{"subagent":{"other":"guardian"}}"#);
        assert!(run(&[&spawned, START, CTX, USER, TOOL, DONE]).is_empty());
        let internal = META
            .replace(r#","thread_source":"user""#, "")
            .replace(r#""source":"cli""#, r#""source":{"internal":"memory_consolidation"}"#);
        assert!(run(&[&internal, START, CTX, USER, TOOL, DONE]).is_empty());
        for front in ["chatgpt", "atlas"] {
            let custom = META.replace(r#""source":"cli""#, &format!(r#""source":{{"custom":"{front}"}}"#));
            assert_eq!(names(&run(&[&custom, START, CTX, USER, SAY, TOOL, EDIT, FINAL, DONE])), ["prompt", "agent_start", "reply_done"], "{front}");
        }
        let scripted = META.replace(r#""source":"cli""#, r#""source":{"custom":"nightly-job"}"#);
        assert!(names(&run(&[&scripted, START, CTX, USER, SAY, TOOL, EDIT, FINAL, DONE])).iter().all(|n| *n != "prompt"));
    }

    #[test]
    fn tail_skips_history_then_reads_appends() {
        let dir = std::env::temp_dir().join(format!("kairos-codex-src-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("2026/11/19")).unwrap();
        let f = dir.join("2026/11/19/rollout-1.jsonl");
        std::fs::write(&f, format!("{META}\n{START}\n{CTX}\n{USER}\n{TOOL}\n")).unwrap();
        let mut src = Codex::new(vec![dir.clone()]);
        assert!(src.poll().is_empty());
        let mut text = std::fs::read_to_string(&f).unwrap();
        text.push_str(&format!(
            "{DONE}\n{START}\n{CTX}\n{}\n{}\n",
            USER.replace("10:00:01", "10:05:00"),
            TOOL.replace("10:00:05", "10:05:05")
        ));
        std::fs::write(&f, &text).unwrap();
        let out = src.poll();
        assert_eq!(names(&out), ["prompt", "agent_start"]);
        assert!(matches!(&out[0].kind, Kind::Prompt { session, .. } if session == "s1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn rollouts(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kairos-codex-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sessions/2026/11/19")).unwrap();
        std::fs::create_dir_all(dir.join("archived_sessions")).unwrap();
        dir
    }

    const ROLLOUT: &str = "sessions/2026/11/19/rollout-2026-11-19T09-59-59-s1.jsonl";
    const ARCHIVED: &str = "archived_sessions/rollout-2026-11-19T09-59-59-s1.jsonl";

    fn first_turn() -> String {
        format!("{META}\n{START}\n{CTX}\n{USER}\n{SAY}\n{TOOL}\n{FINAL}\n{DONE}\n")
    }

    fn second_turn(minute: &str) -> String {
        [START, CTX, USER, TOOL].iter().map(|l| format!("{}\n", l.replacen("T10:00:", &format!("T10:{minute}:"), 1))).collect()
    }

    #[test]
    fn skipped_sessions_are_counted_once_by_a_kind_from_a_fixed_list() {
        let dir = rollouts("skipped");
        let day = dir.join("sessions/2026/11/19");
        let meta = |id: &str, from: &str| {
            format!(r#"{{"timestamp":"2026-11-19T09:59:59Z","type":"session_meta","payload":{{"id":"{id}","cwd":"/w/p",{from}}}}}"#)
        };
        let write = |id: &str, from: &str| {
            let file = day.join(format!("rollout-2026-11-19T09-59-59-{id}.jsonl"));
            std::fs::write(file, format!("{}\n{START}\n{USER}\n", meta(id, from))).unwrap();
        };
        write("old", r#""source":"exec""#);
        let mut src = Codex::without_t3(vec![dir.join("sessions")]);
        assert!(src.poll().is_empty());
        assert_eq!(src.health().skipped, BTreeMap::new(), "what was there before isn't read");

        let spawned = r#""source":{"subagent":{"thread_spawn":{"parent_thread_id":"p-1","depth":1,"agent_nickname":"zelda"}}}"#;
        for (id, from) in [
            ("a", r#""source":"exec""#),
            ("b", r#""source":{"custom":"acme-secret"}"#),
            ("c", r#""source":{"subagent":{"other":"hidden-name"}}"#),
            ("d", r#""source":"cli","thread_source":"my-private-feature""#),
            ("e", r#""source":"vscode","thread_source":"voice_chat""#),
            ("f", spawned),
            ("g", r#""source":{"internal":"guardian"}"#),
            ("h", r#""source":{"surprise":"acme-secret"}"#),
            ("i", r#""source":{"subagent":"review"},"thread_source":"subagent""#),
            ("j", r#""source":"cli","thread_source":"guardian_review""#),
            ("k", r#""source":"cli","thread_source":"memory_consolidation""#),
            ("l", r#""source":"vscode","thread_source":"agent_created_thread""#),
            ("person", r#""source":{"custom":"chatgpt"},"thread_source":"user""#),
        ] {
            write(id, from);
        }
        assert_eq!(names(&src.poll()), ["prompt"], "only the person's");
        let health = src.health();
        let kinds: Vec<(&str, u64)> = health.skipped.iter().map(|(k, n)| (k.as_str(), *n)).collect();
        assert_eq!(
            kinds,
            [
                ("source:custom", 1),
                ("source:exec", 1),
                ("source:internal", 1),
                ("source:other", 1),
                ("source:subagent", 2),
                ("thread:agent_created_thread", 1),
                ("thread:guardian_review", 1),
                ("thread:memory_consolidation", 1),
                ("thread:other", 1),
                ("thread:subagent", 1),
                ("thread:voice_chat", 1),
            ]
        );
        assert!(health.skipped.keys().all(|k| SKIPPED_KINDS.contains(&k.as_str())));

        for id in ["a", "b"] {
            let file = day.join(format!("rollout-2026-11-19T09-59-59-{id}.jsonl"));
            let text = std::fs::read_to_string(&file).unwrap();
            std::fs::write(&file, format!("{text}{DONE}\n")).unwrap();
        }
        src.poll();
        let health = src.health();
        assert_eq!((health.read, health.skipped), (2, BTreeMap::new()), "a session counts once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_thread_codex_writes_out_again_is_reported_once() {
        let dir = rollouts("again");
        let f = dir.join(ROLLOUT);
        let mut src = Codex::new(vec![dir.join("sessions")]);
        assert!(src.poll().is_empty());
        std::fs::write(&f, first_turn()).unwrap();
        assert_eq!(names(&src.poll()), ["prompt", "agent_start", "reply_done"], "a new rollout, its lines older than the last poll");
        // Rewritten shorter where it is, like Codex migrating an old rollout.
        std::fs::write(&f, first_turn().replace(&format!("{SAY}\n"), "")).unwrap();
        assert!(src.poll().is_empty());
        // Compressed after a week, put back when the thread resumes.
        let zst = f.with_extension("jsonl.zst");
        std::fs::rename(&f, &zst).unwrap();
        assert!(src.poll().is_empty());
        std::fs::rename(&zst, &f).unwrap();
        std::fs::write(&f, first_turn() + &second_turn("05")).unwrap();
        let out = src.poll();
        assert_eq!(names(&out), ["prompt", "agent_start"]);
        assert_eq!(out[0].ts - ts_of(USER), 300.0);
        // Archived, then opened again: Codex moves it back with a new time.
        std::fs::rename(&f, dir.join(ARCHIVED)).unwrap();
        assert!(src.poll().is_empty());
        std::fs::rename(dir.join(ARCHIVED), &f).unwrap();
        assert!(src.poll().is_empty());
        std::fs::write(&f, first_turn() + &second_turn("05") + &second_turn("07")).unwrap();
        assert_eq!(names(&src.poll()), ["reply_done", "prompt", "agent_start"], "the 10:05 turn ends once, when the next one starts");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn ts_of(line: &str) -> f64 {
        timestamp(&serde_json::from_str(line).unwrap()).unwrap()
    }

    #[test]
    fn rollouts_read_before_threads_were_kept_are_not_reported_again() {
        let dir = rollouts("update");
        let f = dir.join(ROLLOUT);
        std::fs::write(&f, first_turn()).unwrap();
        let len = std::fs::metadata(&f).unwrap().len();
        let since = ts_of(r#"{"timestamp":"2026-11-19T10:02:00Z"}"#);
        let mut src = Codex::new(vec![dir.join("sessions")]);
        src.restore(&json!({ "since": since, "files": { f.to_string_lossy().to_string(): len } }));
        let shorter = first_turn().replace(&format!("{SAY}\n"), "");
        std::fs::write(&f, &shorter).unwrap();
        assert!(src.poll().is_empty());
        std::fs::write(&f, shorter.clone() + &second_turn("05")).unwrap();
        assert_eq!(names(&src.poll()), ["prompt", "agent_start"]);
        // And what's kept survives a restart.
        let mut again = Codex::new(vec![dir.join("sessions")]);
        again.restore(&src.state());
        std::fs::write(&f, &shorter).unwrap();
        assert!(again.poll().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_thread_archived_before_threads_were_kept_is_not_reported_again() {
        let dir = rollouts("archived");
        std::fs::write(dir.join(ARCHIVED), first_turn()).unwrap();
        let since = ts_of(r#"{"timestamp":"2026-11-19T10:02:00Z"}"#);
        let mut src = Codex::new(vec![dir.join("sessions")]);
        src.restore(&json!({ "since": since, "files": {} }));
        let f = dir.join(ROLLOUT);
        std::fs::rename(dir.join(ARCHIVED), &f).unwrap();
        assert!(src.poll().is_empty());
        std::fs::write(&f, first_turn() + &second_turn("05")).unwrap();
        assert_eq!(names(&src.poll()), ["prompt", "agent_start"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_store_found_late_reads_what_came_after_it_was_last_seen_missing() {
        let dir = rollouts("late");
        std::fs::write(dir.join(ROLLOUT), first_turn() + &second_turn("05")).unwrap();
        let old = dir.join("sessions/2026/11/19/rollout-2026-11-19T09-59-59-s2.jsonl");
        std::fs::write(&old, first_turn().replace("\"s1\"", "\"s2\"")).unwrap();
        let t = ts_of(r#"{"timestamp":"2026-11-19T10:02:00Z"}"#);
        let then = std::time::UNIX_EPOCH + std::time::Duration::from_secs_f64(t - 60.0);
        std::fs::File::options().write(true).open(&old).unwrap().set_modified(then).unwrap();
        let mut src = Codex::new(vec![dir.join("sessions")]);
        src.start_at(t);
        let out = src.poll();
        assert_eq!(names(&out), ["prompt", "agent_start"], "only the turn after, and nothing from the rollout untouched since");
        assert!(matches!(&out[0].kind, Kind::Prompt { session, .. } if session == "s1"));
        assert_eq!(out[0].ts - ts_of(USER), 300.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn later(text: &str) -> String {
        text.replace("2026-11-19", "2999-01-01")
    }

    fn touched(path: &Path) {
        std::fs::File::options().write(true).open(path).unwrap().set_modified(std::time::SystemTime::now()).unwrap();
    }

    #[test]
    fn a_thread_there_before_the_first_listing_is_not_reported_when_rewritten() {
        let dir = rollouts("preinstall");
        let f = dir.join(ROLLOUT);
        std::fs::write(&f, first_turn()).unwrap();
        std::fs::write(dir.join(ARCHIVED).with_file_name("rollout-2026-11-19T09-59-59-s2.jsonl"), first_turn().replace("\"s1\"", "\"s2\"")).unwrap();
        let mut src = Codex::new(vec![dir.join("sessions")]);
        assert!(src.poll().is_empty());
        let shorter = first_turn().replace(&format!("{SAY}\n"), "");
        std::fs::write(&f, &shorter).unwrap();
        assert!(src.poll().is_empty(), "rewritten shorter");
        std::fs::write(&f, shorter.clone() + &later(&second_turn("05"))).unwrap();
        assert_eq!(names(&src.poll()), ["prompt", "agent_start"], "a line appended after the first listing");

        let archived = dir.join("archived_sessions/rollout-2026-11-19T09-59-59-s2.jsonl");
        let back = dir.join("sessions/2026/11/19/rollout-2026-11-19T09-59-59-s2.jsonl");
        std::fs::rename(&archived, &back).unwrap();
        touched(&back);
        assert!(src.poll().is_empty(), "moved out of the archive");
        let resumed = first_turn().replace("\"s1\"", "\"s2\"") + &later(&second_turn("05"));
        std::fs::write(&back, resumed).unwrap();
        touched(&back);
        let out = src.poll();
        assert_eq!(names(&out), ["prompt", "agent_start"], "only the lines written after the first listing");
        assert!(out[0].ts > ts_of(USER) + 1e9);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_thread_created_after_the_first_listing_is_read_in_full() {
        let dir = rollouts("created");
        let mut src = Codex::new(vec![dir.join("sessions")]);
        assert!(src.poll().is_empty());
        std::fs::write(dir.join(ROLLOUT), later(&first_turn())).unwrap();
        assert_eq!(names(&src.poll()), ["prompt", "agent_start", "reply_done"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_thread_that_aged_out_of_read_is_not_reported_when_rewritten() {
        let dir = rollouts("aged");
        let f = dir.join(ROLLOUT);
        let earlier = |text: &str| text.replace("2026-11-19", "2024-11-19");
        std::fs::write(&f, earlier(&first_turn())).unwrap();
        let len = std::fs::metadata(&f).unwrap().len();
        let since = ts_of(r#"{"timestamp":"2026-11-19T10:02:00Z"}"#);
        let mut src = Codex::new(vec![dir.join("sessions")]);
        let saved = json!({ "since": since, "files": { f.to_string_lossy().to_string(): len }, "floor": 0.0,
            "read": { "s1": ts_of(&earlier(USER)), "recent": ts_of(USER) } });
        src.restore(&saved);
        assert!(src.poll().is_empty());
        assert!(!src.read.contains_key("s1"));
        let shorter = earlier(&first_turn()).replace(&format!("{SAY}\n"), "");
        std::fs::write(&f, &shorter).unwrap();
        assert!(src.poll().is_empty());
        std::fs::write(&f, shorter + &later(&second_turn("05"))).unwrap();
        assert_eq!(names(&src.poll()), ["prompt", "agent_start"]);
        let mut again = Codex::new(vec![dir.join("sessions")]);
        again.restore(&src.state());
        assert_eq!(again.floor, src.floor);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_clock_that_ran_ahead_once_cuts_no_thread_started_after() {
        let dir = rollouts("ahead");
        let mut src = Codex::new(vec![dir.join("sessions")]);
        assert!(src.poll().is_empty());
        std::fs::write(dir.join(ROLLOUT), later(&first_turn())).unwrap();
        assert_eq!(names(&src.poll()), ["prompt", "agent_start", "reply_done"]);
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let s2 = first_turn().replace("\"s1\"", "\"s2\"").replace("2026-11-19", &today);
        std::fs::write(dir.join(ROLLOUT.replace("-s1.", "-s2.")), s2).unwrap();
        assert_eq!(names(&src.poll()), ["prompt", "agent_start", "reply_done"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn state_saved_before_unknown_threads_were_cut_still_loads() {
        let dir = rollouts("saved");
        let f = dir.join(ROLLOUT);
        std::fs::write(&f, first_turn()).unwrap();
        let len = std::fs::metadata(&f).unwrap().len();
        let since = ts_of(r#"{"timestamp":"2026-11-19T10:02:00Z"}"#);
        let mut src = Codex::new(vec![dir.join("sessions")]);
        src.restore(&json!({ "since": since, "files": { f.to_string_lossy().to_string(): len }, "read": {} }));
        std::fs::write(&f, first_turn().replace(&format!("{SAY}\n"), "")).unwrap();
        assert!(src.poll().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_turn_open_at_a_restart_goes_on_where_it_was() {
        let lines = [META, START, CTX, USER, SAY, TOOL, EDIT, FINAL, DONE];
        let read = |name: &str, cut: usize| {
            let dir = rollouts(name);
            let f = dir.join(ROLLOUT);
            let mut src = Codex::new(vec![dir.join("sessions")]);
            assert!(src.poll().is_empty());
            let text = |range: &[&str]| range.iter().map(|l| format!("{l}\n")).collect::<String>();
            std::fs::write(&f, text(&lines[..cut])).unwrap();
            let mut out = src.poll();
            let mut src2 = Codex::new(vec![dir.join("sessions")]);
            src2.restore(&src.state());
            std::fs::write(&f, text(&lines)).unwrap();
            out.extend(src2.poll());
            let _ = std::fs::remove_dir_all(&dir);
            out
        };
        let whole = read("restart-whole", lines.len());
        assert_eq!(names(&whole), ["prompt", "agent_start", "reply_done"]);
        for cut in 2..lines.len() {
            let out = read(&format!("restart-{cut}"), cut);
            assert_eq!(names(&out), names(&whole), "cut after {cut}");
            let Kind::ReplyDone { reply_words, tools, files_changed, .. } = &out.last().unwrap().kind else { panic!("{out:?}") };
            assert_eq!((*reply_words, *tools, *files_changed), (7, 1, 1), "cut after {cut}");
        }
    }

    #[test]
    fn a_turn_ends_when_the_lock_its_codex_held_is_gone() {
        let dir = rollouts("lock");
        let f = dir.join(ROLLOUT);
        let locks = dir.join("thread-writer-locks");
        let lock = locks.join("s1.lock");
        std::fs::create_dir_all(&locks).unwrap();
        std::fs::write(locks.join(".coordination.lock"), "").unwrap();
        let new = || Codex::new(vec![dir.join("sessions")]);
        let long_gone = |src: &mut Codex| src.turns.get_mut(&f).unwrap().gone.as_mut().map(|g| *g -= LOCK_GONE);
        let mut body = String::new();
        let mut write = |lines: &[&str]| {
            body.extend(lines.iter().map(|l| format!("{l}\n")));
            std::fs::write(&f, &body).unwrap();
        };

        // A Codex from before the locks: nothing says it's gone.
        let mut src = new();
        assert!(src.poll().is_empty());
        write(&[META, START, CTX, USER, TOOL]);
        assert_eq!(names(&src.poll()), ["prompt", "agent_start"]);
        assert!(src.turns[&f].gone.is_none());

        std::fs::write(&lock, "").unwrap();
        assert!(src.poll().is_empty());
        // Another kairosd reads on, and the next Codex deletes the lock.
        let saved = src.state();
        let mut src = new();
        src.restore(&saved);
        std::fs::remove_file(&lock).unwrap();
        assert!(src.poll().is_empty());
        // Another Codex took the thread over.
        std::fs::write(&lock, "").unwrap();
        long_gone(&mut src);
        assert!(src.poll().is_empty());
        std::fs::remove_file(&lock).unwrap();
        assert!(src.poll().is_empty(), "not right away");
        long_gone(&mut src);
        let out = src.poll();
        assert_eq!(names(&out), ["reply_done"]);
        assert_eq!(out[0].ts, ts_of(TOOL), "at the last line it wrote");

        // It was running after all, somewhere the lock can't be seen from.
        let saved = src.state();
        let mut src = new();
        src.restore(&saved);
        write(&[FINAL, DONE]);
        let out = src.poll();
        assert_eq!(names(&out), ["agent_start", "reply_done"]);
        assert!(matches!(&out[1].kind, Kind::ReplyDone { reply_words: 4, tools: 0, .. }), "{out:?}");

        // No lock folder to look in, like a home that isn't mounted.
        write(&[&START.replace("10:00", "10:10"), &USER.replace("10:00", "10:10"), &TOOL.replace("10:00", "10:10")]);
        std::fs::write(&lock, "").unwrap();
        assert_eq!(names(&src.poll()), ["prompt", "agent_start"]);
        std::fs::remove_dir_all(&locks).unwrap();
        assert!(src.poll().is_empty());
        assert!(src.turns[&f].gone.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn item(item: &str) -> String {
        format!(r#"{{"timestamp":"2026-11-19T10:00:07Z","type":"event_msg","payload":{{"type":"item_completed","item":{item}}}}}"#)
    }

    fn event(payload: &str) -> String {
        format!(r#"{{"timestamp":"2026-11-19T10:00:07Z","type":"event_msg","payload":{payload}}}"#)
    }

    fn edits(out: &[Found]) -> Vec<(String, u32, u32)> {
        let mut v: Vec<_> = out
            .iter()
            .filter_map(|f| match &f.kind {
                Kind::AgentEdit { path, added, removed, .. } => Some((path.clone(), *added, *removed)),
                _ => None,
            })
            .collect();
        v.sort();
        v
    }

    fn commits(out: &[Found]) -> Vec<(String, Option<String>)> {
        out.iter()
            .filter_map(|f| match &f.kind {
                Kind::AgentCommit { sha, .. } => Some((sha.clone().unwrap_or_default(), f.cwd.as_ref().map(|c| c.to_string_lossy().replace('\\', "/")))),
                _ => None,
            })
            .collect()
    }

    const CHANGES: &str = r#""changes":{"/w/p/a.rs":{"type":"update","unified_diff":"@@ -1,3 +1,3 @@\n keep\n-old\n+new\n keep\n@@ -9 +9,2 @@\n x\n+y\n","move_path":null},"/w/p/new.rs":{"type":"add","content":"a\nb\n"},"/w/p/gone.rs":{"type":"delete","content":"1\n2\n3\n"}}"#;

    #[test]
    fn applied_patches_count_lines_per_file() {
        let done = item(&format!(r#"{{"id":"fc1","type":"FileChange","status":"completed",{CHANGES},"stdout":"Success","stderr":""}}"#));
        let out = run(&[META, START, CTX, USER, SAY, TOOL, &done, FINAL, DONE]);
        assert_eq!(edits(&out), [("/w/p/a.rs".into(), 2, 1), ("/w/p/gone.rs".into(), 0, 3), ("/w/p/new.rs".into(), 2, 0)]);
        assert!(out.iter().filter(|f| f.kind.name() == "agent_edit").all(|f| f.cwd.as_deref() == Some(Path::new("/w/p"))));
        assert!(out.iter().any(|f| matches!(&f.kind, Kind::AgentEdit { session, .. } if session == "s1")));
        let rest: Vec<&str> = out.iter().filter(|f| f.kind.name() != "agent_edit").map(|f| f.kind.name()).collect();
        assert_eq!(rest, ["prompt", "agent_start", "reply_done"]);

        let moved = item(r#"{"id":"fc2","type":"FileChange","status":"completed","changes":{"/w/p/old.rs":{"type":"update","unified_diff":"@@ -1 +1 @@\n-a\n+b\n","move_path":"/w/p/renamed.rs"}}}"#);
        assert_eq!(edits(&run(&[META, START, CTX, USER, &moved])), [("/w/p/renamed.rs".into(), 1, 1)]);
    }

    #[test]
    fn rejected_and_failed_patches_make_nothing() {
        for status in ["failed", "declined"] {
            let bad = item(&format!(r#"{{"id":"fc1","type":"FileChange","status":"{status}",{CHANGES}}}"#));
            assert!(edits(&run(&[META, START, CTX, USER, &bad])).is_empty(), "{status}");
        }
        let legacy = |success: bool| event(&format!(r#"{{"type":"patch_apply_end","call_id":"c1","success":{success},"stdout":"","stderr":"",{CHANGES}}}"#));
        assert!(edits(&run(&[META, START, CTX, USER, &legacy(false)])).is_empty());
        assert_eq!(edits(&run(&[META, START, CTX, USER, &legacy(true)])).len(), 3);
    }

    #[test]
    fn one_patch_reported_twice_counts_once() {
        let a = item(&format!(r#"{{"id":"c1","type":"FileChange","status":"completed",{CHANGES}}}"#));
        let b = event(&format!(r#"{{"type":"patch_apply_end","call_id":"c1","success":true,{CHANGES}}}"#));
        assert_eq!(edits(&run(&[META, START, CTX, USER, &a, &b])).len(), 3);
    }

    #[test]
    fn a_commit_is_a_shell_command_whose_output_printed_a_sha() {
        let cmd = |id: &str, script: &str, out: &str, code: i32| {
            item(&format!(
                r#"{{"id":"{id}","type":"CommandExecution","command":["bash","-lc",{script:?}],"cwd":"/w/q","aggregated_output":{out:?},"exit_code":{code},"status":"completed"}}"#
            ))
        };
        let ok = cmd("k1", "git add -A && git commit -m 'add x'", "[main abc1234] add x\n 1 file changed\n", 0);
        let out = run(&[META, START, CTX, USER, &ok]);
        assert_eq!(commits(&out), [("abc1234".into(), Some("/w/q".into()))]);
        assert!(matches!(&out[1].kind, Kind::AgentCommit { session, .. } if session == "s1"));

        let status = cmd("k2", "git status --short", "[main abc1234] stray\n", 0);
        let empty = cmd("k3", "git commit -m x", "nothing to commit, working tree clean\n", 1);
        assert!(commits(&run(&[META, START, CTX, USER, &status, &empty])).is_empty());

        let legacy = event(r#"{"type":"exec_command_end","call_id":"k4","command":["git","commit","-m","two words"],"cwd":"/w/p","aggregated_output":"[main (root-commit) 0123abc] two words\n","exit_code":0}"#);
        assert_eq!(commits(&run(&[META, START, CTX, USER, &legacy])), [("0123abc".into(), Some("/w/p".into()))]);
        assert_eq!(commits(&run(&[META, START, CTX, USER, &ok, &ok])).len(), 1);

        let uri = ok.replace(r#""cwd":"/w/q""#, r#""cwd":"file:///w/my%20q""#).replace("k1", "k5");
        assert_eq!(commits(&run(&[META, START, CTX, USER, &uri])), [("abc1234".into(), Some("/w/my q".into()))]);
    }

    fn response(payload: Value) -> String {
        json!({"timestamp": "2026-11-19T10:00:08Z", "type": "response_item", "payload": payload}).to_string()
    }

    fn exec_call(id: &str, script: &str) -> String {
        response(json!({"type": "custom_tool_call", "name": "exec", "call_id": id, "input": script}))
    }

    fn exec_result(id: &str, printed: &[&str]) -> String {
        let mut parts = vec![json!({"type": "input_text", "text": "Script completed\nWall time 0.1 seconds\nOutput:\n"})];
        parts.extend(printed.iter().map(|t| json!({"type": "input_text", "text": t})));
        response(json!({"type": "custom_tool_call_output", "call_id": id, "output": parts}))
    }

    fn files_changed(out: &[Found]) -> usize {
        let Some(Kind::ReplyDone { files_changed, .. }) = out.last().map(|f| &f.kind) else { panic!("{out:?}") };
        *files_changed
    }

    #[test]
    fn files_a_patch_applied_are_counted_once_however_they_are_spelled() {
        let applied = |id: &str, changes: &str| event(&format!(r#"{{"type":"patch_apply_end","call_id":"{id}","success":true,"changes":{changes}}}"#));
        let run_in = |cwd: &str, lines: &[&str]| {
            let at = |l: &str| l.replace(r#""cwd":"/w/p""#, &format!(r#""cwd":{cwd:?}"#));
            run(&[&[at(META), at(CTX), USER.to_string()][..], &lines.iter().map(|l| l.to_string()).collect::<Vec<_>>(), &[DONE.to_string()]].concat().iter().map(String::as_str).collect::<Vec<_>>())
        };
        let panel = exec_call("c1", "const patch = \"*** Begin Patch\\n*** Update File: src/a.rs\\n*** End Patch\";\nawait tools.apply_patch(patch);");
        let changes = r#"{"/w/p/src/a.rs":{"type":"update","unified_diff":"@@ -1 +1 @@\n-a\n+b\n"}}"#;
        assert_eq!(files_changed(&run_in("/w/p", &[&panel, &applied("c1", changes)])), 1);
        let failed = event(r#"{"type":"patch_apply_end","call_id":"c1","success":false,"changes":{}}"#);
        assert_eq!(files_changed(&run_in("/w/p", &[&panel, &failed])), 0);

        let text = "*** Begin Patch\n*** Update File: src/a.rs\n*** Add File: src/b.rs\n*** End Patch";
        let cli = response(json!({"type": "custom_tool_call", "name": "apply_patch", "call_id": "c2", "input": text}));
        let both = r#"{"C:\\w\\p\\src\\a.rs":{"type":"update","unified_diff":"@@ -1 +1 @@\n-a\n+b\n"},"C:\\w\\p\\src\\b.rs":{"type":"add","content":"x\n"}}"#;
        let windows = r"C:\w\p";
        assert_eq!(files_changed(&run_in(windows, &[&cli, &applied("c2", both)])), 2);
        assert_eq!(files_changed(&run_in(windows, &[&cli])), 2, "without a result the patch text names them");
    }

    #[test]
    fn a_commit_made_through_the_panels_exec_tool_is_an_agent_commit() {
        let script = |cmd: &str| format!("const r = await tools.exec_command({{\"cmd\":{cmd:?},\"workdir\":\"/w/q\",\"yield_time_ms\":10000}});\ntext(r.output);");
        let printed = "Chunk ID: 1\nProcess exited with code 0\nOutput:\n[main abc1234] add x\n 1 file changed\n";
        let call = exec_call("x1", &script("git add -A && git commit -m 'add x'"));
        let out = run(&[META, START, CTX, USER, &call, &exec_result("x1", &[printed]), DONE]);
        assert_eq!(commits(&out), [("abc1234".into(), Some("/w/q".into()))]);

        let bare = exec_call("x2", "const r = await tools.exec_command({cmd: 'git commit -m \"it\\'s done\"', workdir: \"/w/q\"});\ntext(r.output);");
        assert_eq!(commits(&run(&[META, START, CTX, USER, &bare, &exec_result("x2", &[printed])])), [("abc1234".into(), Some("/w/q".into()))]);

        let backticks = exec_call("x5", "const r = await tools.exec_command({cmd:`git commit -m 'add \\`x\\` for $5'`, workdir:\"/w/q\"});\ntext(r.output);");
        assert_eq!(commits(&run(&[META, START, CTX, USER, &backticks, &exec_result("x5", &[printed])])), [("abc1234".into(), Some("/w/q".into()))]);
        let filled = exec_call("x6", "const r = await tools.exec_command({cmd:`cd ${dir} && git commit -m x`, workdir:\"/w/q\"});");
        assert!(commits(&run(&[META, START, CTX, USER, &filled, &exec_result("x6", &[printed])])).is_empty(), "what was filled in is not known");

        let again = [META, START, CTX, USER, &call, &exec_result("x1", &[printed]), &call, &exec_result("x1", &[printed])];
        assert_eq!(commits(&run(&again)).len(), 1, "one sha is one commit");

        let tools_not_run = exec_call("x3", &script("git status"));
        let no_sha = exec_result("x3", &["nothing to commit\n"]);
        let unseen = exec_result("x1", &[]);
        let failed = response(json!({"type": "custom_tool_call_output", "call_id": "x1", "output": [{"type": "input_text", "text": "Script failed\nWall time 0.1 seconds\nOutput:\n"}, {"type": "input_text", "text": printed}]}));
        let running = response(json!({"type": "custom_tool_call_output", "call_id": "x1", "output": "Script running with cell ID 3\nWall time 1.0 seconds\nOutput:\n"}));
        for lines in [[&tools_not_run, &no_sha], [&call, &unseen], [&call, &failed], [&call, &running]] {
            let lines: Vec<&str> = [&[META, START, CTX, USER][..], &lines.map(String::as_str)].concat();
            assert!(commits(&run(&lines)).is_empty());
        }
        let moved = exec_call("x4", "const r = await tools.exec_command({cmd: cmd + 'git commit -m x'});");
        assert!(commits(&run(&[META, START, CTX, USER, &moved, &exec_result("x4", &[printed])])).is_empty(), "a command built at run time is not read");

        let ran = item(r#"{"id":"k1","type":"CommandExecution","command":["bash","-lc","git commit -m x"],"cwd":"/w/q","aggregated_output":"[main abc1234] add x\n","exit_code":0,"status":"completed"}"#);
        assert_eq!(commits(&run(&[META, START, CTX, USER, &call, &ran, &exec_result("x1", &[printed])])).len(), 1, "also logged as its own command");
    }

    #[test]
    fn subagent_and_exec_rollouts_count_for_their_work_only() {
        let done = item(&format!(r#"{{"id":"fc1","type":"FileChange","status":"completed",{CHANGES}}}"#));
        let child = META.replace(r#""thread_source":"user""#, r#""thread_source":"subagent""#);
        let out = run(&[&child, START, CTX, USER, TOOL, &done, DONE]);
        assert_eq!(names(&out), ["agent_edit", "agent_edit", "agent_edit"]);
        let exec = META.replace(r#""source":"cli""#, r#""source":"exec""#);
        assert_eq!(edits(&run(&[&exec, START, CTX, USER, TOOL, &done, DONE])).len(), 3);
    }

    // Codex 0.177 delivers what the person types while a task runs into that task (no task_complete before it) and drops
    // the reply it was writing, so the agent's turn runs on until the task completes.
    #[test]
    fn a_prompt_steered_into_a_running_task_keeps_the_turn_going() {
        let steer = |text: &str, at: &str| USER.replace("please fix the failing parser test now", text).replace("10:00:01", at);
        let (second, third) = (steer("also add a docstring please", "10:00:50"), steer("and a test for it too", "10:00:50"));
        let later = TOOL.replace("10:00:05", "10:00:51");
        let out = run(&[META, START, CTX, USER, TOOL, EDIT, &second, &third, &later, FINAL, DONE]);
        assert_eq!(names(&out), ["prompt", "agent_start", "prompt", "prompt", "reply_done"]);
        let Kind::ReplyDone { reply_words, tools, .. } = out[4].kind else { panic!() };
        assert_eq!((reply_words, tools), (4, 2));
        assert_eq!(out[4].ts, ts_of(DONE));

        let next = format!("{}", START.replace("10:00:00", "10:02:00"));
        let out = run(&[META, START, CTX, USER, TOOL, FINAL, DONE, &next, &steer("now the docs", "10:02:01"), &TOOL.replace("10:00:05", "10:02:05"), &DONE.replace("10:01:01", "10:03:00")]);
        assert_eq!(names(&out), ["prompt", "agent_start", "reply_done", "prompt", "agent_start", "reply_done"], "a prompt that starts its own task is a new turn");
    }

    #[test]
    fn a_prompt_steered_after_a_restart_keeps_the_turn_going() {
        let dir = rollouts("steer-restart");
        let f = dir.join(ROLLOUT);
        let mut src = Codex::without_t3(vec![dir.join("sessions")]);
        assert!(src.poll().is_empty());
        let start = format!("{META}\n{START}\n{CTX}\n{USER}\n{TOOL}\n");
        std::fs::write(&f, &start).unwrap();
        assert_eq!(names(&src.poll()), ["prompt", "agent_start"]);
        let mut again = Codex::without_t3(vec![dir.join("sessions")]);
        again.restore(&src.state());
        let steer = USER.replace("please fix the failing parser test now", "also add a docstring").replace("10:00:01", "10:00:50");
        std::fs::write(&f, format!("{start}{steer}\n{DONE}\n")).unwrap();
        assert_eq!(names(&again.poll()), ["prompt", "reply_done"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // What Codex 0.169 writes for a subagent forked from a thread: its own session_meta, then the parent's history copied
    // in at the fork time (the parent's session_meta first), then its own lines from subagent_history_start_ordinal.
    #[test]
    fn a_forked_subagent_counts_for_its_own_work_and_not_the_history_it_copied() {
        let dir = rollouts("fork");
        let mut src = Codex::new(vec![dir.join("sessions")]);
        assert!(src.poll().is_empty());
        let at = |l: &str, t: &str| {
            let v: Value = serde_json::from_str(l).unwrap();
            l.replacen(v["timestamp"].as_str().unwrap(), t, 1)
        };
        let fork = r#"{"timestamp":"2026-11-19T10:02:00Z","type":"session_meta","payload":{"id":"f1","session_id":"s1","forked_from_id":"s1","cwd":"/w/p","source":{"subagent":{"thread_spawn":{"parent_thread_id":"s1","depth":1}}},"thread_source":"subagent","cli_version":"0.169.0","subagent_history_start_ordinal":6}}"#;
        let asked = r#"{"timestamp":"2026-11-19T10:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"please fix the failing parser test now"}]}}"#;
        let own = item(r#"{"id":"fc2","type":"FileChange","status":"completed","changes":{"/w/p/b.rs":{"type":"add","content":"x\ny\n"}}}"#);
        let lines = [
            fork.to_string(),
            at(META, "2026-11-19T10:02:00Z"),
            at(START, "2026-11-19T10:02:00Z"),
            at(CTX, "2026-11-19T10:02:00Z"),
            at(asked, "2026-11-19T10:02:00Z"),
            at(DONE, "2026-11-19T10:02:00Z"),
            at(START, "2026-11-19T10:02:01Z"),
            at(CTX, "2026-11-19T10:02:01Z"),
            at(&USER.replace("please fix the failing parser test now", "look into the parser"), "2026-11-19T10:02:01Z"),
            at(TOOL, "2026-11-19T10:02:05Z"),
            at(&own, "2026-11-19T10:02:06Z"),
            at(FINAL, "2026-11-19T10:02:30Z"),
            at(DONE, "2026-11-19T10:02:31Z"),
        ];
        let f = dir.join("sessions/2026/11/19/rollout-2026-11-19T10-02-00-f1.jsonl");
        std::fs::write(&f, lines[..4].iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        let mut out = src.poll();
        std::fs::write(&f, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        out.extend(src.poll());
        assert_eq!(names(&out), ["agent_edit"], "{out:?}");
        assert_eq!(edits(&out), [("/w/p/b.rs".to_string(), 2, 0)]);
        assert!(matches!(&out[0].kind, Kind::AgentEdit { session, .. } if session == "f1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // What Codex 0.140 writes for `/fork` and `/side`: the parent's turns, with their own ids and the fork's time. Since
    // 0.155 a fork only points at them.
    #[test]
    fn a_fork_or_side_chat_counts_its_own_prompt_and_not_the_ones_it_copied() {
        let (parent, fork) = ("01a2ac37-9500-77f2-95d4-6bec1bb0f871", "01a2ac37-ad05-7ef1-bbe3-73a17fb1b1b9");
        let (old, own) = ("01a2ac37-9528-7780-b17e-5e21a5d8d54e", "01a2ac37-b91a-7c92-bdd9-eb131f3448d5");
        let patch = item(r#"{"id":"fc1","type":"FileChange","status":"completed","changes":{"/w/p/b.rs":{"type":"add","content":"x\ny\n"}}}"#);
        for from in ["user", "tui_side_chat"] {
            let meta = META.replace("\"s1\"", &format!("\"{fork}\"")).replace("\"user\"", &format!("\"{from}\""));
            let theirs = META.replace("\"s1\"", &format!("\"{parent}\""));
            let start = |id: &str, at: &str| START.replace("\"t1\"", &format!("\"{id}\"")).replace("2026-11-19T10:00:00Z", at);
            let (copy, mine) = (start(old, "2026-12-25T08:00:59.683Z"), start(own, "2026-12-25T08:01:02.748Z"));
            let copied = run(&[&meta, &theirs, &copy, CTX, USER, &patch, FINAL, DONE]);
            assert!(copied.is_empty(), "{from}: {copied:?}");
            let all = run(&[&meta, &theirs, &copy, CTX, USER, &patch, FINAL, DONE, &mine, CTX, USER, FINAL, DONE]);
            assert_eq!(names(&all), ["prompt", "reply_done"], "{from}");
            assert_eq!(all[0].kind.session(), Some(fork));
            assert_eq!(names(&run(&[&meta, &mine, CTX, USER, FINAL, DONE])), ["prompt", "reply_done"], "{from}, pointing at the parent");
        }
    }

    #[test]
    fn a_turn_started_after_the_clock_went_back_is_not_a_copy() {
        let meta = META.replace("\"s1\"", "\"01a2ac37-ad05-7ef1-bbe3-73a17fb1b1b9\"");
        let start = START.replace("\"t1\"", "\"01a2ac37-9528-7780-b17e-5e21a5d8d54e\"").replace("2026-11-19T10:00:00Z", "2026-12-25T08:00:53.546Z");
        assert_eq!(names(&run(&[&meta, &start, CTX, USER, FINAL, DONE])), ["prompt", "reply_done"]);
    }

    const ASK: &str = r#"{"timestamp":"2026-11-19T10:00:10Z","type":"response_item","payload":{"type":"function_call","name":"request_user_input","arguments":"{\"questions\":[{\"header\":\"Scope\",\"id\":\"scope\",\"question\":\"Which parser should I fix first?\",\"options\":[{\"label\":\"Lexer\",\"description\":\"Fix the lexer\"}]}]}","call_id":"c1"}}"#;
    const ANSWER: &str = r#"{"timestamp":"2026-11-19T10:00:40Z","type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"Lexer first please"}}"#;

    #[test]
    fn request_user_input_answered_is_a_question() {
        let out = run(&[META, START, CTX, USER, ASK, ANSWER, FINAL, DONE]);
        let got: Vec<&Found> = out.iter().filter(|f| f.kind.name() == "answered").collect();
        assert_eq!(got.len(), 1);
        let asked = crate::parse::timestamp(&serde_json::from_str::<Value>(ASK).unwrap()).unwrap();
        assert_eq!(got[0].ts - asked, 30.0);
        assert_eq!(got[0].kind, Kind::Answered { session: "s1".into(), asked, why: Ask::Question, shown_words: 12, answer_words: 3 });
        assert_eq!(names(&out), ["prompt", "agent_start", "answered", "reply_done"]);

        let other_call = ANSWER.replace("c1", "c2");
        assert!(!names(&run(&[META, START, CTX, USER, ASK, &other_call, DONE])).contains(&"answered"));
        let shell = ASK.replace("request_user_input", "shell_command");
        assert!(!names(&run(&[META, START, CTX, USER, &shell, ANSWER, DONE])).contains(&"answered"));
    }

    #[test]
    fn exec_sessions_make_no_answers() {
        let exec = META.replace(r#""source":"cli""#, r#""source":"exec""#);
        assert!(!names(&run(&[&exec, START, CTX, USER, ASK, ANSWER, DONE])).contains(&"answered"));
    }

    #[test]
    fn t3_code_prompts_count_only_when_its_store_shows_a_person_sent_them() {
        let at = |l: &str, s: u32| {
            let v: Value = serde_json::from_str(l).unwrap();
            l.replacen(v["timestamp"].as_str().unwrap(), &format!("2026-11-07T05:{:02}:{:02}Z", s / 60, s % 60), 1)
        };
        let meta = at(&META.replace(r#""source":"cli","thread_source":"user""#, r#""originator":"T3 Code","source":"vscode""#), 1);
        let turn = |s: u32, text: &str| {
            [
                at(START, s),
                at(CTX, s),
                at(&USER.replace("please fix the failing parser test now", text), s + 1),
                at(TOOL, s + 2),
                at(FINAL, s + 3),
                at(DONE, s + 4),
            ]
        };
        let feed_all = |lines: &[String], t3: &mut T3Code| {
            let (mut t, mut out) = (Turn::default(), Vec::new());
            for l in lines {
                feed(&mut t, &serde_json::from_str(l).unwrap(), t3, &History::default(), &mut out);
            }
            out
        };

        let mut s = super::super::t3code::tests::store("codex-mix");
        s.thread_for("p1", "codex", "s1");
        s.message("p1", 10, "user", "web", "");
        s.message("p1", 30, "agent", "mcp", "");
        s.message("p1", 50, "user", "mobile", "");
        s.message("p1", 70, "user", "web", r#","scheduledTaskId":"task-1""#);
        s.message("p1", 90, "user", "web", "");
        let mut lines = vec![meta.clone()];
        lines.extend(turn(10, "first typed prompt"));
        lines.extend(turn(30, "agent sent this"));
        lines.extend(turn(50, "sent from phone"));
        lines.extend(turn(70, "nightly scheduled run"));
        lines.extend(turn(90, "second typed prompt"));
        let out = feed_all(&lines, &mut T3Code::new(vec![s.path.clone()]));
        assert_eq!(names(&out), ["prompt", "agent_start", "reply_done", "prompt", "agent_start", "reply_done", "prompt", "agent_start", "reply_done"]);

        // A delegated task wake-up steered into a running turn keeps the turn open and does not consume the typed message after it.
        let mut s = super::super::t3code::tests::store("codex-wake");
        s.thread_for("p1", "codex", "s1");
        s.message("p1", 10, "user", "web", "");
        s.message("p1", 24, "user", "web", "");
        let wake = at(&USER.replace("please fix the failing parser test now", "Delegated task node:delegate-1 [completed]: done"), 25);
        let follow = at(&USER.replace("please fix the failing parser test now", "now add a test"), 26);
        let lines = vec![meta.clone(), at(START, 10), at(CTX, 10), at(USER, 11), at(TOOL, 12), wake, follow, at(FINAL, 28), at(DONE, 29)];
        let out = feed_all(&lines, &mut T3Code::new(vec![s.path.clone()]));
        assert_eq!(names(&out), ["prompt", "agent_start", "prompt", "reply_done"]);

        // A Codex session T3's store does not know stays unchanged, whether or not originator is "T3 Code".
        let s = super::super::t3code::tests::store("codex-unknown");
        let lines = vec![meta.clone(), at(START, 10), at(CTX, 10), at(USER, 11), at(TOOL, 12), at(DONE, 15)];
        assert_eq!(names(&feed_all(&lines, &mut T3Code::new(vec![s.path.clone()]))), ["prompt", "agent_start", "reply_done"]);
        let cli_meta = at(META, 1);
        let cli_wake = at(&USER.replace("please fix the failing parser test now", "Delegated task node: what is this"), 11);
        let cli_lines = vec![cli_meta.clone(), at(START, 10), at(CTX, 10), cli_wake, at(DONE, 15)];
        assert_eq!(names(&feed_all(&cli_lines, &mut T3Code::new(vec![s.path.clone()]))), ["prompt", "reply_done"]);

        // Even without originator "T3 Code" (for instance a resumed CLI thread), a session in T3's store is still checked.
        let mut s = super::super::t3code::tests::store("codex-resumed");
        s.thread_for("p1", "codex", "s1");
        s.message("p1", 10, "agent", "mcp", "");
        let resumed = vec![cli_meta, at(START, 10), at(CTX, 10), at(USER, 11), at(TOOL, 12), at(DONE, 15)];
        assert!(feed_all(&resumed, &mut T3Code::new(vec![s.path.clone()])).is_empty());
    }

    #[test]
    fn a_t3_code_thread_resumed_in_a_terminal_keeps_counting() {
        let at = |l: &str, s: u32| {
            let v: Value = serde_json::from_str(l).unwrap();
            l.replacen(v["timestamp"].as_str().unwrap(), &format!("2026-11-07T05:{:02}:{:02}Z", s / 60, s % 60), 1)
        };
        let named = |s: u32, id: &str| at(&USER.replace(r#""type":"UserMessage""#, &format!(r#""type":"UserMessage","client_id":"{id}""#)), s);
        let mut s = super::super::t3code::tests::store("codex-terminal");
        s.thread_for("p1", "codex", "s1");
        s.message("p1", 10, "user", "web", "");
        let meta = at(&META.replace(r#""source":"cli","thread_source":"user""#, r#""originator":"T3 Code","source":"vscode""#), 1);
        let lines = [
            meta,
            at(USER, 11),
            // Typed after `codex resume`.
            named(100, "98e2f6ec-2d37-476a-bfb2-7244aeb9e202"),
            named(200, "c2a1c5e1-e3dd-4957-ade4-de16307826d1"),
            // Sent by T3 Code with no message in its store.
            at(USER, 300),
            named(400, "message:restart-continuation:r1"),
        ];
        let (mut t, mut out) = (Turn::default(), Vec::new());
        let mut t3 = T3Code::new(vec![s.path.clone()]);
        for l in &lines {
            feed(&mut t, &serde_json::from_str(l).unwrap(), &mut t3, &History::default(), &mut out);
        }
        let prompts: Vec<f64> = out.iter().filter(|f| f.kind.name() == "prompt").map(|f| f.ts - out[0].ts).collect();
        assert_eq!(prompts, [0.0, 89.0, 189.0]);
        assert_eq!((t3.lacks("m1"), t3.lacks("m2")), (Some(false), Some(true)));
    }

    #[test]
    fn t3_prompt_survives_a_restart_after_a_closed_turn() {
        let dir = rollouts("t3-restart");
        let f = dir.join(ROLLOUT);
        let at = |l: &str, s: u32| {
            let v: Value = serde_json::from_str(l).unwrap();
            l.replacen(v["timestamp"].as_str().unwrap(), &format!("2026-11-07T05:{:02}:{:02}Z", s / 60, s % 60), 1)
        };
        let meta = at(&META.replace(r#""source":"cli","thread_source":"user""#, r#""originator":"T3 Code","source":"vscode""#), 1);
        let block = |s: u32, text: &str| {
            [
                at(START, s),
                at(CTX, s),
                at(&USER.replace("please fix the failing parser test now", text), s + 1),
                at(TOOL, s + 2),
                at(FINAL, s + 3),
                at(DONE, s + 4),
            ]
            .into_iter()
            .map(|l| format!("{l}\n"))
            .collect::<String>()
        };

        let mut s = super::super::t3code::tests::store("codex-restart");
        s.thread_for("p1", "codex", "s1");
        s.message("p1", 10, "user", "web", "");
        let mut src = Codex::with_t3(vec![dir.join("sessions")], T3Code::new(vec![s.path.clone()]));
        assert!(src.poll().is_empty());

        let mut body = format!("{meta}\n{}", block(10, "first typed prompt"));
        std::fs::write(&f, &body).unwrap();
        assert_eq!(names(&src.poll()), ["prompt", "agent_start", "reply_done"]);
        let saved = src.state();
        assert!(saved["turns"].as_object().unwrap().is_empty(), "turn closed before restart");

        // After restart, an agent message at 20 sits in the same stretch as a user message at 25: the prompt at 26 must not count.
        s.message("p1", 20, "agent", "mcp", "");
        s.message("p1", 25, "user", "web", "");
        let mut again = Codex::with_t3(vec![dir.join("sessions")], T3Code::new(vec![s.path.clone()]));
        again.restore(&saved);
        body.push_str(&block(25, "maybe queued agent message"));
        std::fs::write(&f, &body).unwrap();
        assert!(again.poll().is_empty());

        // A prompt with no new T3 message after a restart also stays out instead of reusing the older typed message.
        let mut third = Codex::with_t3(vec![dir.join("sessions")], T3Code::new(vec![s.path.clone()]));
        third.restore(&again.state());
        body.push_str(&block(35, "background notice with no t3 message"));
        std::fs::write(&f, &body).unwrap();
        assert!(third.poll().is_empty());

        // A real typed message after those still counts.
        s.message("p1", 50, "user", "web", "");
        body.push_str(&block(50, "real follow up"));
        std::fs::write(&f, &body).unwrap();
        assert_eq!(names(&third.poll()), ["prompt", "agent_start", "reply_done"]);

        // Unarchiving a rollout replays history from the start silently and checks only the new prompt.
        s.message("p1", 70, "user", "web", "");
        std::fs::rename(&f, dir.join(ARCHIVED)).unwrap();
        assert!(third.poll().is_empty());
        std::fs::rename(dir.join(ARCHIVED), &f).unwrap();
        body.push_str(&block(70, "after unarchive"));
        std::fs::write(&f, &body).unwrap();
        assert_eq!(names(&third.poll()), ["prompt", "agent_start", "reply_done"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rollout_restored_with_its_old_time_stays_history() {
        let dir = rollouts("restored");
        let f = dir.join(ROLLOUT);
        let mut src = Codex::without_t3(vec![dir.join("sessions")]);
        assert!(src.poll().is_empty());
        std::fs::write(&f, first_turn()).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(86400);
        File::options().write(true).open(&f).unwrap().set_modified(old).unwrap();
        assert!(src.poll().is_empty());
        std::fs::rename(&f, dir.join(ARCHIVED)).unwrap();
        assert!(src.poll().is_empty());
        std::fs::write(&f, format!("{}{}", first_turn(), second_turn("05").replace("2026-11-19", "2099-11-19"))).unwrap();
        assert_eq!(names(&src.poll()), ["prompt", "agent_start"], "only what was written after it was put back");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_steered_prompt_was_sent_when_codex_history_says() {
        let dir = rollouts("steered");
        let f = dir.join(ROLLOUT);
        let mut src = Codex::without_t3(vec![dir.join("sessions")]);
        assert!(src.poll().is_empty());
        let at = |sec: u64| 1_795_082_400 + sec;
        let history = |sec: u64, text: &str| json!({"session_id": "s1", "ts": at(sec), "text": text}).to_string() + "\n";
        let user = |sec: &str, text: &str| USER.replace("10:00:01", sec).replace("please fix the failing parser test now", text) + "\n";
        let start = format!("{META}\n{START}\n{CTX}\n{USER}\n{TOOL}\n");
        let typed = [(1, "please fix the failing parser test now"), (10, "also add a docstring"), (12, "also add a docstring"), (50, "and a test")];
        std::fs::write(dir.join("history.jsonl"), typed.map(|(sec, text)| history(sec, text)).concat()).unwrap();
        let steered = user("10:00:40", "also add a docstring");
        let same = user("10:00:41", "also add a docstring");
        let quick = user("10:00:51", "and a test");
        let unknown = user("10:00:55", "typed somewhere with no history");
        std::fs::write(&f, format!("{start}{steered}{same}{quick}{unknown}")).unwrap();
        let sent: Vec<Option<f64>> = src
            .poll()
            .into_iter()
            .filter_map(|f| match f.kind {
                Kind::Prompt { sent, .. } => Some(sent),
                _ => None,
            })
            .collect();
        assert_eq!(sent, [None, Some(at(10) as f64), Some(at(12) as f64), None, None]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_patch_call_keeps_its_paths_over_a_restart_and_drops_them_with_its_turn() {
        let call = r#"{"timestamp":"2026-11-19T10:00:05Z","type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","call_id":"c1","input":"*** Begin Patch\n*** Update File: sub/../a.rs\n@@\n*** End Patch"}}"#;
        let end = r#"{"timestamp":"2026-11-19T10:00:07Z","type":"event_msg","payload":{"type":"patch_apply_end","call_id":"c1","success":true,"changes":{"/w/p/a.rs":{"type":"update","unified_diff":"@@ -1 +1 @@\n-a\n+b\n"}}}}"#;
        let mut t = Turn::default();
        let mut out = Vec::new();
        let mut read = |t: &mut Turn, lines: &[&str]| {
            for l in lines {
                feed(t, &serde_json::from_str(l).unwrap(), &mut T3Code::new(Vec::new()), &History::default(), &mut out);
            }
        };
        read(&mut t, &[META, START, CTX, USER, call]);
        let mut again = Turn::load(Path::new("rollout.jsonl"), &t.save());
        read(&mut again, &[end, DONE]);
        read(&mut t, &[DONE, START, &USER.replace("10:00:01", "10:02:00")]);
        assert!(t.texts.is_empty(), "a new turn starts without the last one's calls");
        let files = out.iter().find_map(|f| match f.kind {
            Kind::ReplyDone { files_changed, .. } => Some(files_changed),
            _ => None,
        });
        assert_eq!(files, Some(1));
    }

    #[test]
    fn a_second_account_added_in_t3_code_is_read_from_then_on() {
        let home = std::env::temp_dir().join(format!("kairos-codex-account-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let (usual, t3) = (home.join("usual/sessions"), home.join("t3"));
        let logs = home.join("work/sessions/2026/11/19");
        for d in [&usual, &t3.join("userdata"), &logs] {
            std::fs::create_dir_all(d).unwrap();
        }
        let write = |name: &str| {
            let lines = [META, START, CTX, USER].join("\n").replace("\"s1\"", &format!("\"{}\"", thread_of(Path::new(name)).unwrap()));
            std::fs::write(logs.join(name), lines + "\n").unwrap()
        };
        write("rollout-2026-11-19T10-00-01-0199aaaa-0000-7000-8000-000000000001.jsonl");
        let new = || Codex { accounts: Accounts::in_homes("codex", vec![t3.clone()]), ..Codex::with_t3(vec![usual.clone()], T3Code::new(Vec::new())) };
        let prompts = |src: &mut Codex| src.poll().iter().filter(|f| matches!(f.kind, Kind::Prompt { .. })).count();
        let mut src = new();
        assert_eq!(prompts(&mut src), 0);
        let settings = json!({ "providerInstances": { "work": { "driver": "codex", "config": { "homePath": home.join("work") } } } });
        std::fs::write(t3.join("userdata/settings.json"), settings.to_string()).unwrap();
        assert_eq!(prompts(&mut src), 0, "what it already held is history");
        write("rollout-2026-11-19T10-00-02-0199aaaa-0000-7000-8000-000000000002.jsonl");
        assert_eq!(prompts(&mut src), 1);
        let state = src.state();
        write("rollout-2026-11-19T10-00-03-0199aaaa-0000-7000-8000-000000000003.jsonl");
        let mut again = new();
        again.restore(&state);
        assert_eq!(prompts(&mut again), 1, "written while kairosd was off");
        std::fs::remove_dir_all(&home).unwrap();
    }

    fn wrote(out: &[Found]) -> Vec<(u32, u32)> {
        let Some(Kind::ReplyDone { wrote, .. }) = out.iter().rev().map(|f| &f.kind).find(|k| k.name() == "reply_done") else { panic!("{out:?}") };
        wrote.clone()
    }

    #[test]
    fn a_reply_says_when_its_words_were_written_across_a_save() {
        assert_eq!(wrote(&run(&[META, START, CTX, USER, SAY, FINAL, DONE])), [(50, 3), (0, 4)]);
        let (mut t, mut t3, mut out) = (Turn::default(), T3Code::new(Vec::new()), Vec::new());
        for l in [META, START, CTX, USER, SAY] {
            feed(&mut t, &serde_json::from_str(l).unwrap(), &mut t3, &History::default(), &mut out);
        }
        let mut t = Turn::load(Path::new("/x/s1.jsonl"), &t.save());
        for l in [FINAL, DONE] {
            feed(&mut t, &serde_json::from_str(l).unwrap(), &mut t3, &History::default(), &mut out);
        }
        assert_eq!(wrote(&out), [(50, 3), (0, 4)]);
    }
}
