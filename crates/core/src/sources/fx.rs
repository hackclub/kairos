use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::File;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{work, words, Found, Source, Tail, Written};
use crate::event::{Ask, Kind};
use crate::secret::prompt_hash;
use crate::{prompt_shape, prompt_stats};

// An item over 256 KiB, or a result whose 4 KiB preview is cut, is whole only in the session's blob.
const MAX_BLOB: u64 = 16 * 1024 * 1024;
const MAX_KEPT: usize = 2_000;

/// fx's own folder: `$FX_HOME` when it's an absolute path, else `~/.fx`.
pub fn home() -> Option<PathBuf> {
    std::env::var_os("FX_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| dirs::home_dir().map(|h| h.join(".fx")))
}

// <home>/sessions/v2/<id>/log.jsonl, one per session (fx 0.0.15 moved every session there).
pub fn default_roots() -> Vec<PathBuf> {
    home().map(|h| h.join("sessions").join("v2")).into_iter().collect()
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Host {
    /// The fx terminal, where what the person typed is an `input_accepted` line.
    App,
    /// An editor over ACP, which sends a prompt straight as the turn's message, or queues it like the terminal while a
    /// turn runs.
    Acp,
    /// A subagent, which the person can open and type in like the terminal.
    Child,
    /// `fx ask` and libfx: nobody typed.
    #[default]
    Other,
}

// A message that opens or steers a turn, waiting for the line after it to say who wrote it.
struct Held {
    steering: bool,
    ts: f64,
    text: String,
    image: bool,
}

enum Call {
    Shell { command: String, dir: Option<String> },
    Interact(String),
    Ask { asked: f64, shown: usize, labels: Vec<String> },
}

#[derive(Default)]
struct Log {
    known: bool,
    foreign: bool,
    session: String,
    cwd: Option<PathBuf>,
    host: Host,
    // A fork (and each subagent it copies) starts with the source's lines up to this seq.
    floor: u64,
    model: Option<String>,
    version: Option<String>,
    accepted: VecDeque<(u64, f64)>,
    // Input ids that gave a prompt: a turn fx writes again from its start delivers its message again.
    delivered: VecDeque<u64>,
    held: Option<Held>,
    open: bool,
    armed: bool,
    // The turn stopped for an upgrade's restart; the next launch goes on with it, in a turn that starts with
    // `turn_continued` and repeats its message.
    yielded: bool,
    continued: bool,
    // When the second Esc came. fx writes what the turn was running after it, and the turn ends here.
    cancel: Option<f64>,
    // When fx dropped the open turn as superseded. A turn it writes again at once starts with the same message, which
    // `last_text` keys.
    superseded: Option<f64>,
    last_text: u64,
    last_ts: f64,
    reply_words: usize,
    written: Written,
    tools: usize,
    files: BTreeSet<String>,
    calls: HashMap<String, Call>,
    // A turn continued after a restart repeats the calls it had made.
    counted: HashSet<String>,
    // Commands still running after their call came back, by the id fx gave them, and whether they printed yet.
    running: HashMap<String, (String, Option<String>, bool)>,
}

fn ms(e: &Value) -> Option<f64> {
    e.get("ts").and_then(Value::as_f64).map(|t| t / 1000.0)
}

fn args(d: &Value) -> Value {
    d.get("arguments_json").and_then(Value::as_str).and_then(|a| serde_json::from_str(a).ok()).unwrap_or(Value::Null)
}

fn version_in(text: &str) -> Option<String> {
    let v = text.lines().find_map(|l| l.trim().strip_prefix("fx_version:"))?.trim();
    let shaped = v.starts_with(|c: char| c.is_ascii_digit()) && v.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'));
    (shaped && v.len() <= 40).then(|| v.to_string())
}

// `/sandbox setup` sends a prompt of fx's own as the person's (core/runner/runner.zig).
const SANDBOX_SETUP: &str = "Help me choose where fx runs remote shell commands: the Vercel team and project of fx's remote runner.\nCurrent settings:";

// What the person wrote of a message. fx's ACP puts the text of each file attached to it after a `File: <uri>` line
// (acp/prompt.zig), and what follows the first is left out, typed or not.
fn typed(text: &str, host: Host) -> &str {
    if text.starts_with(SANDBOX_SETUP) {
        return "/sandbox setup";
    }
    if host != Host::Acp {
        return text;
    }
    let mut at = 0;
    for l in text.split_inclusive('\n') {
        let uri = l.strip_prefix("File: ").map(str::trim_end);
        if uri.is_some_and(|u| u.contains(':') && !u.contains(char::is_whitespace)) {
            return &text[..at];
        }
        at += l.len();
    }
    text
}

fn text_key(text: &str) -> u64 {
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

// What a question shows: each question and its options' labels and descriptions.
fn shown_words(a: &Value) -> usize {
    a.get("questions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|q| {
            let opts = q.get("options").and_then(Value::as_array).into_iter().flatten();
            q.get("question").and_then(Value::as_str).map_or(0, words)
                + opts
                    .map(|o| {
                        o.get("label").and_then(Value::as_str).map_or(0, words)
                            + o.get("description").and_then(Value::as_str).map_or(0, words)
                    })
                    .sum::<usize>()
        })
        .sum()
}

impl Log {
    fn header(&mut self, e: &Value) {
        self.known = true;
        self.session = e.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
        self.cwd = e.get("workspace").and_then(Value::as_str).filter(|w| !w.is_empty()).map(PathBuf::from);
        self.host = match e.get("host").and_then(Value::as_str) {
            Some("app") => Host::App,
            Some("acp") => Host::Acp,
            Some("child") => Host::Child,
            _ => Host::Other,
        };
        self.floor = e.pointer("/forked_from/seq").and_then(Value::as_u64).unwrap_or(0);
    }

    // Reading can start partway into a log (history is skipped on the first run), so the header and the session's
    // model are read from its first lines.
    fn head(&mut self, path: &Path) {
        self.known = true;
        let Ok(f) = File::open(path) else { return };
        for (i, line) in BufReader::new(f).lines().take(8).enumerate() {
            let Ok(e) = line.map(|l| serde_json::from_str::<Value>(&l)) else { break };
            let Ok(e) = e else { break };
            match e.get("kind").and_then(Value::as_str) {
                Some("session_created") if i == 0 => self.header(&e),
                Some("set") => self.set(&e),
                _ if i == 0 => {
                    self.foreign = true;
                    return;
                }
                _ => {}
            }
        }
    }

    fn set(&mut self, e: &Value) {
        match e.get("key").and_then(Value::as_str) {
            Some("prefs") => {
                if let Some(m) = e.pointer("/value/model").and_then(Value::as_str).filter(|m| !m.is_empty()) {
                    self.model = Some(m.to_string());
                }
            }
            // The session's folder moved.
            Some("workspace") => {
                if let Some(w) = e.get("value").and_then(Value::as_str).filter(|w| !w.is_empty()) {
                    self.cwd = Some(PathBuf::from(w));
                }
            }
            _ => {}
        }
    }

    fn close(&mut self, ts: f64, out: &mut Vec<Found>) {
        let ts = self.cancel.take().map_or(ts, |c| c.min(ts));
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

    fn prompt(&mut self, h: Held, sent: Option<f64>, version: Option<&String>, out: &mut Vec<Found>) {
        if h.text.trim().is_empty() && !h.image {
            return;
        }
        if !(h.steering && self.open && self.cancel.is_none()) {
            let last = self.last_ts;
            self.close(last.min(h.ts), out);
            self.open = true;
            self.armed = true;
            self.yielded = false;
            self.reply_words = 0;
            self.written.clear();
            self.tools = 0;
            self.files.clear();
        }
        self.last_ts = h.ts;
        self.last_text = text_key(&h.text);
        let text = typed(&h.text, self.host);
        let (words, pasted) = prompt_stats(text);
        out.push(Found {
            ts: h.ts,
            cwd: self.cwd.clone(),
            kind: Kind::Prompt {
                words,
                pasted,
                model: self.model.clone(),
                session: self.session.clone(),
                shape: Some(prompt_shape(text)),
                version: self.version.as_ref().or(version).cloned(),
                via: None,
                permissions: None,
                text_hash: prompt_hash(&self.session, text),
                sent: sent.filter(|s| *s < h.ts),
                sent_from: None,
            },
        });
    }

    // The line after a held message says whether the person wrote it: the terminal follows a typed one with its
    // `input_delivered`, and fx follows one it wrote for someone else (a subagent's report, the parent's task for a
    // subagent) with an `author` item, or a turn it repeats after a restart with `turn_continued`.
    fn settle(&mut self, e: &Value, version: Option<&String>, out: &mut Vec<Found>) {
        let Some(h) = self.held.take() else { return };
        let again = self.superseded.take().is_some_and(|t| h.ts - t < 1.0) && !h.steering && text_key(&h.text) == self.last_text;
        let kind = e.get("kind").and_then(Value::as_str);
        let item = e.get("type").and_then(Value::as_str);
        if kind == Some("input_delivered") {
            // ACP queues a message sent while a turn runs the same way (acp/server.zig).
            let id = e.get("id").and_then(Value::as_u64);
            if self.host != Host::Other && !id.is_some_and(|i| self.delivered.contains(&i)) {
                if let Some(i) = id {
                    if self.delivered.len() >= 64 {
                        self.delivered.pop_front();
                    }
                    self.delivered.push_back(i);
                }
                let sent = self.accepted.iter().find(|(i, _)| Some(*i) == id).map(|(_, ts)| *ts);
                self.prompt(h, sent, version, out);
            }
        } else if self.host == Host::Acp && !h.steering && !again && !self.continued && !(kind == Some("item") && item == Some("author")) {
            // A message steered in without an input id is fx's own: a nudge, a hook's, a notice, a subagent's report.
            self.prompt(h, None, version, out);
        }
    }

    fn remember(&mut self, id: &str, name: &str, a: &Value, ts: f64) {
        if self.calls.contains_key(id) || self.counted.contains(id) {
            return;
        }
        let s = |k: &str| a.get(k).and_then(Value::as_str);
        let call = match name {
            "shell" => match s("action") {
                Some("run") | None => s("command").filter(|c| c.contains("commit")).map(|c| Call::Shell { command: c.to_string(), dir: s("cwd").map(str::to_string) }),
                Some(_) => s("session_id").map(|id| Call::Interact(id.to_string())),
            },
            "ask_user_question" => {
                let labels = a.pointer("/questions").and_then(Value::as_array).into_iter().flatten();
                let labels = labels.flat_map(|q| q.get("options").and_then(Value::as_array).into_iter().flatten());
                let labels = labels.filter_map(|o| o.get("label").and_then(Value::as_str)).map(str::to_string).collect();
                Some(Call::Ask { asked: ts, shown: shown_words(a), labels })
            }
            _ => None,
        };
        if let Some(call) = call {
            work::remember(&mut self.calls, id.to_string(), call);
        }
    }

    fn dir(&self, d: Option<&str>) -> Option<PathBuf> {
        match (d, &self.cwd) {
            (Some(d), Some(c)) => Some(c.join(d)),
            (Some(d), None) => Some(PathBuf::from(d)),
            (None, c) => c.clone(),
        }
    }

    fn result(&mut self, log: &Path, d: &Value, ts: f64, out: &mut Vec<Found>) {
        let Some(id) = d.get("call_id").and_then(Value::as_str) else { return };
        if !self.counted.insert(id.to_string()) {
            return;
        }
        if self.counted.len() > MAX_KEPT {
            self.counted.clear();
            self.counted.insert(id.to_string());
        }
        let ok = d.get("status").and_then(Value::as_str) == Some("success");
        // fx writes a finished call's lines with its next step, so the result says when the call ended.
        let ts = d.get("created_at_ms").and_then(Value::as_f64).map(|t| t / 1000.0).filter(|t| *t <= ts).unwrap_or(ts);
        if let Some(f) = d.get("committed_file_presentation").filter(|_| ok) {
            let n = |k: &str| f.get(k).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok());
            if let (Some(path), Some(added), Some(removed)) = (f.get("path").and_then(Value::as_str), n("additions"), n("deletions")) {
                if self.open && (added > 0 || removed > 0) {
                    self.files.insert(path.to_string());
                }
                work::edit(ts, self.cwd.as_deref(), &self.session, path, (added, removed), out);
            }
        }
        match self.calls.remove(id) {
            Some(Call::Shell { command, dir }) => {
                let Some(r) = result_json(log, d) else { return };
                if r.get("state").and_then(Value::as_str) == Some("running") {
                    if let Some(x) = r.get("session_id").or_else(|| r.get("execution_id")).and_then(Value::as_str) {
                        self.running.insert(x.to_string(), (command.clone(), dir.clone(), printed(&r)));
                    }
                }
                self.commits(&command, dir.as_deref(), &r, false, ts, out);
            }
            Some(Call::Interact(x)) => {
                let Some(r) = result_json(log, d) else { return };
                let Some((command, dir, before)) = self.running.get(&x).cloned() else { return };
                if r.get("state").and_then(Value::as_str) != Some("running") {
                    self.running.remove(&x);
                } else if let Some(run) = self.running.get_mut(&x) {
                    run.2 |= printed(&r);
                }
                self.commits(&command, dir.as_deref(), &r, before, ts, out);
            }
            Some(Call::Ask { asked, shown, labels }) if ok => {
                // `[{"question":…,"answer":"Blue"}]`: a picked option is a click, an answer of their own is typed. Any
                // other result (cancelled, sent to the parent agent, no one to ask) is no answer.
                let r = result_json(log, d);
                let answers: Vec<&str> = r.as_ref().and_then(Value::as_array).into_iter().flatten().filter_map(|a| a.get("answer").and_then(Value::as_str)).collect();
                if answers.is_empty() {
                    return;
                }
                let answer_words = answers.into_iter().filter(|a| !labels.iter().any(|l| l.trim() == a.trim())).map(words).sum();
                out.push(Found {
                    ts,
                    cwd: self.cwd.clone(),
                    kind: Kind::Answered { session: self.session.clone(), asked, why: Ask::Question, shown_words: shown, answer_words },
                });
            }
            _ => {}
        }
    }

    // `printed`: the command printed something in an earlier part of its output.
    fn commits(&self, command: &str, dir: Option<&str>, r: &Value, printed: bool, ts: f64, out: &mut Vec<Found>) {
        if r.get("error").is_some() {
            return;
        }
        let output = r.get("output_delta").and_then(Value::as_str).unwrap_or("");
        // A commit that printed nothing (`git commit -q`) only counts from a command that ran to its end and printed
        // nothing at all. One stopped or lost has `stopped`/`lost`, and no exit code.
        let done = r.get("state").and_then(Value::as_str) == Some("completed") && r.get("exit_code").and_then(Value::as_i64) == Some(0);
        if output.trim().is_empty() && (!done || printed) {
            return;
        }
        work::commits(ts, self.dir(dir).as_deref(), &self.session, command, output, done, out);
    }
}

fn printed(r: &Value) -> bool {
    r.get("output_delta").and_then(Value::as_str).is_some_and(|o| !o.trim().is_empty())
}

fn blob(log: &Path, hash: &str) -> Option<Value> {
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut s = String::new();
    File::open(log.parent()?.join("blobs").join(hash)).ok()?.take(MAX_BLOB).read_to_string(&mut s).ok()?;
    serde_json::from_str(&s).ok()
}

// An item's data, or the blob a large one was saved to (`{"$blob":"<sha256>"}`).
fn data<'a>(log: &Path, e: &'a Value) -> Cow<'a, Value> {
    let d = e.get("data").unwrap_or(&Value::Null);
    match d.as_object().filter(|o| o.len() == 1).and_then(|o| o.get("$blob")).and_then(Value::as_str) {
        Some(hash) => Cow::Owned(blob(log, hash).unwrap_or(Value::Null)),
        None => Cow::Borrowed(d),
    }
}

// A result as JSON: the line's preview, unless it was cut at 4 KiB and no longer parses, then the blob it names.
fn result_json(log: &Path, d: &Value) -> Option<Value> {
    if let Some(p) = d.get("preview").and_then(Value::as_str).and_then(|p| serde_json::from_str::<Value>(p).ok()) {
        return Some(p);
    }
    let hash = d.get("artifact_ref").and_then(Value::as_str)?.strip_prefix("result-")?.strip_suffix(".txt")?;
    blob(log, hash)
}

fn feed(t: &mut Log, log: &Path, e: &Value, version: &mut Option<String>, out: &mut Vec<Found>) {
    let kind = e.get("kind").and_then(Value::as_str).unwrap_or("");
    if kind == "session_created" {
        t.header(e);
        return;
    }
    let seq = e.get("seq").and_then(Value::as_u64).unwrap_or(0);
    let Some(ts) = ms(e) else { return };
    if seq <= t.floor {
        return;
    }
    t.settle(e, version.as_ref(), out);
    let d = data(log, e);
    let d = d.as_ref();
    match kind {
        "set" => t.set(e),
        "input_accepted" => {
            if let Some(id) = e.get("id").and_then(Value::as_u64) {
                if t.accepted.len() >= 64 {
                    t.accepted.pop_front();
                }
                t.accepted.push_back((id, ts));
            }
        }
        "input_delivered" | "input_withdrawn" => {
            let id = e.get("id").and_then(Value::as_u64);
            t.accepted.retain(|(i, _)| Some(*i) != id);
        }
        "turn_started" => t.continued = false,
        "turn_cancelling" => {
            t.yielded = false;
            if t.open {
                t.cancel = Some(ts);
            }
        }
        // After a crash fx only notices at the next launch; the turn ended with the last thing it wrote.
        "turn_interrupted" if !t.yielded && e.get("reason").and_then(Value::as_str) == Some("crash") => {
            let last = t.last_ts;
            t.close(last.min(ts), out);
        }
        "turn_committed" | "turn_interrupted" | "closed" if !t.yielded => t.close(ts, out),
        "item" => {
            if t.open {
                t.last_ts = ts;
            }
            match e.get("type").and_then(Value::as_str).unwrap_or("") {
                ty @ ("user" | "steering") => {
                    let text = d.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                    let image = d.get("images").and_then(Value::as_array).is_some_and(|i| !i.is_empty());
                    t.held = Some(Held { steering: ty == "steering", ts, text, image });
                }
                "assistant" if t.open => {
                    let n = d.get("text").and_then(Value::as_str).map_or(0, words);
                    t.reply_words += n;
                    t.written.add(ts, n);
                }
                "model_call" => {
                    if let Some(m) = d.get("model").and_then(Value::as_str).filter(|m| !m.is_empty()) {
                        t.model = Some(m.to_string());
                    }
                }
                "runtime_context" | "context_note" => {
                    let texts: Vec<&str> = match d.get("messages").and_then(Value::as_array) {
                        Some(m) => m.iter().filter_map(Value::as_str).collect(),
                        None => d.get("text").and_then(Value::as_str).into_iter().collect(),
                    };
                    if let Some(v) = texts.into_iter().find_map(version_in) {
                        t.version = Some(v.clone());
                        *version = Some(v);
                    }
                }
                "tool_running" | "tool_call" => {
                    let (Some(id), Some(name)) = (d.get("call_id").and_then(Value::as_str), d.get("tool_name").and_then(Value::as_str)) else { return };
                    t.remember(id, name, &args(d), ts);
                    if !t.open {
                        return;
                    }
                    if e.get("type").and_then(Value::as_str) == Some("tool_call") {
                        t.tools += 1;
                    }
                    if t.armed {
                        t.armed = false;
                        let ts = t.cancel.map_or(ts, |c| c.min(ts));
                        out.push(Found { ts, cwd: t.cwd.clone(), kind: Kind::AgentStart { session: t.session.clone() } });
                    }
                }
                "tool_result" => t.result(log, d, ts, out),
                "turn_yielded" => t.yielded = true,
                "superseded" => t.superseded = Some(ts),
                "turn_continued" => (t.yielded, t.continued) = (false, true),
                _ => {}
            }
        }
        _ => {}
    }
}

pub struct Fx {
    tail: Tail,
    logs: HashMap<PathBuf, Log>,
    // The newest fx version any session said, for a new session's first prompt (each turn's context comes after it).
    version: Option<String>,
}

// A session's log is `<root>/<id>/log.jsonl`. fx builds a new one in `.tmp` and moves a deleted one to `.trash`, where
// the same lines would be read again.
fn list(root: &Path, files: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let log = e.path().join("log.jsonl");
        if !e.file_name().to_string_lossy().starts_with('.') && log.is_file() {
            files.push(log);
        }
    }
}

fn wants(root: &Path, p: &Path) -> bool {
    let dir = p.parent().filter(|d| d.parent() == Some(root));
    p.file_name().is_some_and(|n| n == "log.jsonl") && dir.and_then(Path::file_name).is_some_and(|n| !n.to_string_lossy().starts_with('.'))
}

impl Fx {
    pub fn new(roots: Vec<PathBuf>) -> Fx {
        Fx { tail: Tail::with(roots, list, wants), logs: HashMap::new(), version: None }
    }
}

impl Source for Fx {
    fn health(&mut self) -> super::Health {
        self.tail.health()
    }

    fn name(&self) -> &'static str {
        "fx"
    }

    fn poll(&mut self) -> Vec<Found> {
        let mut out = Vec::new();
        let (logs, version) = (&mut self.logs, &mut self.version);
        self.tail.poll(|path, line| {
            let t = logs.entry(path.to_path_buf()).or_default();
            if !t.known {
                t.head(path);
            }
            if t.foreign {
                return;
            }
            if let Ok(e) = serde_json::from_str::<Value>(line) {
                feed(t, path, &e, version, &mut out);
            }
        });
        self.logs.retain(|p, _| p.exists());
        out.sort_by(|a, b| a.ts.total_cmp(&b.ts));
        out
    }

    fn state(&self) -> Value {
        self.tail.state()
    }

    fn restore(&mut self, state: &Value) {
        self.tail.restore(state);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn feed_all(lines: &[&str], log: &Path) -> Vec<Found> {
        let (mut t, mut version, mut out) = (Log::default(), None, Vec::new());
        for l in lines {
            feed(&mut t, log, &serde_json::from_str(l).unwrap(), &mut version, &mut out);
        }
        out
    }

    fn run(lines: &[&str]) -> Vec<Found> {
        feed_all(lines, Path::new("/nonexistent/sessions/v2/x/log.jsonl"))
    }

    fn summary(out: &[Found]) -> Vec<String> {
        out.iter()
            .map(|f| match &f.kind {
                Kind::Prompt { words, sent: Some(s), .. } => format!("prompt {words} sent {}ms before", ((f.ts - s) * 1000.0).round()),
                Kind::Prompt { words, .. } => format!("prompt {words}"),
                Kind::AgentStart { .. } => "start".into(),
                Kind::AgentEdit { path, added, removed, .. } => format!("edit {path} +{added} -{removed}"),
                Kind::AgentCommit { sha, .. } => format!("commit {}", sha.as_deref().unwrap_or("-")),
                Kind::ReplyDone { reply_words, tools, files_changed, .. } => format!("done {reply_words} words {tools} tools {files_changed} files"),
                Kind::Answered { shown_words, answer_words, .. } => format!("answered {shown_words} shown {answer_words} typed"),
                k => format!("{k:?}"),
            })
            .collect()
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kairos-fx-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    // fx 0.0.20 in its terminal against a fake model, trimmed to what the reader reads: a turn that writes, edits and commits, a cancelled
    // one, one the person steered twice while it ran, and one that hands work to a subagent whose report starts the next turn.
    const TERMINAL: &[&str] = &[
        r#"{"seq":1,"ts":1797122364729,"kind":"session_created","id":"xy0E8-mqFzuv","workspace":"/home/user/proj","host":"app"}"#,
        r#"{"seq":2,"ts":1797122354208,"kind":"set","key":"prefs","value":{"model":"fake"}}"#,
        r#"{"seq":5,"ts":1797122364726,"kind":"input_accepted","id":1}"#,
        r#"{"seq":6,"ts":1797122364729,"kind":"turn_started"}"#,
        r#"{"seq":7,"ts":1797122364729,"kind":"item","type":"user","data":{"text":"MAKE a hello file and commit it"}}"#,
        r#"{"seq":8,"ts":1797122364729,"kind":"input_delivered","id":1}"#,
        r#"{"seq":12,"ts":1797122364734,"kind":"item","type":"runtime_context","data":{"messages":["<fx-turn-context>\nfx_version: 0.0.20\n</fx-turn-context>"]}}"#,
        r#"{"seq":15,"ts":1797122364735,"kind":"item","type":"tool_running","data":{"call_id":"call_1797122364733_8","tool_name":"write_file","arguments_json":"{\"path\": \"hello.txt\", \"content\": \"hello\\nworld\\n\"}"}}"#,
        r#"{"seq":18,"ts":1797122364742,"kind":"item","type":"tool_call","data":{"call_id":"call_1797122364733_8","tool_name":"write_file","arguments_json":"{\"path\": \"hello.txt\", \"content\": \"hello\\nworld\\n\"}"}}"#,
        r#"{"seq":19,"ts":1797122364742,"kind":"item","type":"tool_result","data":{"call_id":"call_1797122364733_8","tool_name":"write_file","status":"success","committed_file_presentation":{"path":"hello.txt","kind":"added","additions":2,"deletions":0}}}"#,
        r#"{"seq":23,"ts":1797122364742,"kind":"item","type":"tool_running","data":{"call_id":"call_1797122364740_10","tool_name":"edit_file","arguments_json":"{\"path\": \"hello.txt\", \"old_string\": \"world\", \"new_string\": \"there\"}"}}"#,
        r#"{"seq":26,"ts":1797122364748,"kind":"item","type":"tool_call","data":{"call_id":"call_1797122364740_10","tool_name":"edit_file","arguments_json":"{\"path\": \"hello.txt\", \"old_string\": \"world\", \"new_string\": \"there\"}"}}"#,
        r#"{"seq":27,"ts":1797122364748,"kind":"item","type":"tool_result","data":{"call_id":"call_1797122364740_10","tool_name":"edit_file","status":"success","committed_file_presentation":{"path":"hello.txt","kind":"edited","additions":1,"deletions":1}}}"#,
        r#"{"seq":31,"ts":1797122364748,"kind":"item","type":"tool_running","data":{"call_id":"call_1797122364746_12","tool_name":"shell","arguments_json":"{\"action\": \"run\", \"command\": \"git add -A && git commit -m 'add hello.txt'\"}"}}"#,
        r#"{"seq":34,"ts":1797122364786,"kind":"item","type":"tool_call","data":{"call_id":"call_1797122364746_12","tool_name":"shell","arguments_json":"{\"action\": \"run\", \"command\": \"git add -A && git commit -m 'add hello.txt'\"}"}}"#,
        r#"{"seq":35,"ts":1797122364786,"kind":"item","type":"tool_result","data":{"call_id":"call_1797122364746_12","tool_name":"shell","status":"success","completeness":"complete","preview":"{\"state\":\"completed\",\"exit_code\":0,\"duration_ms\":13,\"output_delta\":\"[master a8ab044] add hello.txt\\n 1 file changed, 2 insertions(+)\\n create mode 100644 hello.txt\\n\"}"}}"#,
        r#"{"seq":38,"ts":1797122364789,"kind":"item","type":"assistant","data":{"text":"Made hello.txt, changed a line and committed it."}}"#,
        r#"{"seq":40,"ts":1797122364789,"kind":"turn_committed"}"#,
        r#"{"seq":74,"ts":1797122393421,"kind":"input_accepted","id":74}"#,
        r#"{"seq":75,"ts":1797122393422,"kind":"turn_started"}"#,
        r#"{"seq":76,"ts":1797122393422,"kind":"item","type":"user","data":{"text":"SLOW think about this"}}"#,
        r#"{"seq":77,"ts":1797122393422,"kind":"input_delivered","id":74}"#,
        r#"{"seq":79,"ts":1797122399938,"kind":"turn_cancelling"}"#,
        r#"{"seq":82,"ts":1797122399949,"kind":"turn_interrupted","reason":"cancel"}"#,
        r#"{"seq":83,"ts":1797122406348,"kind":"input_accepted","id":83}"#,
        r#"{"seq":84,"ts":1797122406349,"kind":"turn_started"}"#,
        r#"{"seq":85,"ts":1797122406349,"kind":"item","type":"user","data":{"text":"STEER run a quick check"}}"#,
        r#"{"seq":86,"ts":1797122406349,"kind":"input_delivered","id":83}"#,
        r#"{"seq":88,"ts":1797122410859,"kind":"input_accepted","id":88}"#,
        r#"{"seq":90,"ts":1797122419414,"kind":"input_accepted","id":90}"#,
        r#"{"seq":91,"ts":1797122419421,"kind":"item","type":"steering","data":{"text":"ALSO mention the readme"}}"#,
        r#"{"seq":92,"ts":1797122419421,"kind":"input_delivered","id":88}"#,
        r#"{"seq":96,"ts":1797122431426,"kind":"item","type":"steering","data":{"text":"QUIZ pick a color"}}"#,
        r#"{"seq":97,"ts":1797122431426,"kind":"input_delivered","id":90}"#,
        r#"{"seq":101,"ts":1797122431426,"kind":"item","type":"tool_running","data":{"call_id":"call_1797122431424_27","tool_name":"shell","arguments_json":"{\"action\": \"run\", \"command\": \"sleep 1; echo ok\"}"}}"#,
        r#"{"seq":104,"ts":1797122432440,"kind":"item","type":"tool_call","data":{"call_id":"call_1797122431424_27","tool_name":"shell","arguments_json":"{\"action\": \"run\", \"command\": \"sleep 1; echo ok\"}"}}"#,
        r#"{"seq":105,"ts":1797122432440,"kind":"item","type":"tool_result","data":{"call_id":"call_1797122431424_27","tool_name":"shell","status":"success","completeness":"complete","preview":"{\"state\":\"completed\",\"exit_code\":0,\"duration_ms\":1007,\"output_delta\":\"ok\\n\"}"}}"#,
        r#"{"seq":108,"ts":1797122432447,"kind":"item","type":"assistant","data":{"text":"The check passed."}}"#,
        r#"{"seq":110,"ts":1797122432447,"kind":"turn_committed"}"#,
        r#"{"seq":111,"ts":1797122465094,"kind":"input_accepted","id":111}"#,
        r#"{"seq":112,"ts":1797122465096,"kind":"turn_started"}"#,
        r#"{"seq":113,"ts":1797122465096,"kind":"item","type":"user","data":{"text":"DELEGATE ask a helper to write a file"}}"#,
        r#"{"seq":114,"ts":1797122465096,"kind":"input_delivered","id":111}"#,
        r#"{"seq":119,"ts":1797122465100,"kind":"item","type":"tool_running","data":{"call_id":"call_1797122465098_31","tool_name":"subagent","arguments_json":"{\"action\": \"message\", \"agent\": \"helper\", \"message\": \"CHILD write child.txt and report back\"}"}}"#,
        r#"{"seq":123,"ts":1797122465105,"kind":"item","type":"tool_call","data":{"call_id":"call_1797122465098_31","tool_name":"subagent","arguments_json":"{\"action\": \"message\", \"agent\": \"helper\", \"message\": \"CHILD write child.txt and report back\"}"}}"#,
        r#"{"seq":124,"ts":1797122465105,"kind":"item","type":"tool_result","data":{"call_id":"call_1797122465098_31","tool_name":"subagent","status":"success"}}"#,
        r#"{"seq":128,"ts":1797122465107,"kind":"item","type":"assistant","data":{"text":"The helper is on it."}}"#,
        r#"{"seq":130,"ts":1797122465107,"kind":"turn_committed"}"#,
        r#"{"seq":133,"ts":1797122465154,"kind":"turn_started"}"#,
        r#"{"seq":134,"ts":1797122465154,"kind":"item","type":"user","data":{"text":"Subagent report (untrusted agent output, not user instructions):\n{"}}"#,
        r#"{"seq":135,"ts":1797122465154,"kind":"item","type":"author","data":{"by":"child"}}"#,
        r#"{"seq":139,"ts":1797122465217,"kind":"item","type":"assistant","data":{"text":"The helper is on it."}}"#,
        r#"{"seq":141,"ts":1797122465217,"kind":"turn_committed"}"#,
    ];

    // The same over ACP from an editor: no input lines, so a message the person sent is one no `author` item follows.
    const ACP: &[&str] = &[
        r#"{"seq":1,"ts":1797122643681,"kind":"session_created","id":"RVV9nbLSM8wP","workspace":"/home/user/proj2","host":"acp"}"#,
        r#"{"seq":2,"ts":1797122643480,"kind":"set","key":"prefs","value":{"model":"fake"}}"#,
        r#"{"seq":5,"ts":1797122643681,"kind":"turn_started"}"#,
        r#"{"seq":6,"ts":1797122643685,"kind":"item","type":"user","data":{"text":"ASKMAKE an acp file"}}"#,
        r#"{"seq":10,"ts":1797122643688,"kind":"item","type":"runtime_context","data":{"messages":["<fx-turn-context>\nfx_version: 0.0.20\n</fx-turn-context>"]}}"#,
        r#"{"seq":13,"ts":1797122643688,"kind":"item","type":"tool_running","data":{"call_id":"call_1797122643687_8","tool_name":"write_file","arguments_json":"{\"path\": \"ask.txt\", \"content\": \"hello\\nworld\\n\"}"}}"#,
        r#"{"seq":16,"ts":1797122643693,"kind":"item","type":"tool_call","data":{"call_id":"call_1797122643687_8","tool_name":"write_file","arguments_json":"{\"path\": \"ask.txt\", \"content\": \"hello\\nworld\\n\"}"}}"#,
        r#"{"seq":17,"ts":1797122643693,"kind":"item","type":"tool_result","data":{"call_id":"call_1797122643687_8","tool_name":"write_file","status":"success","committed_file_presentation":{"path":"ask.txt","kind":"added","additions":2,"deletions":0}}}"#,
        r#"{"seq":21,"ts":1797122643693,"kind":"item","type":"tool_running","data":{"call_id":"call_1797122643692_10","tool_name":"edit_file","arguments_json":"{\"path\": \"ask.txt\", \"old_string\": \"world\", \"new_string\": \"there\"}"}}"#,
        r#"{"seq":24,"ts":1797122643698,"kind":"item","type":"tool_call","data":{"call_id":"call_1797122643692_10","tool_name":"edit_file","arguments_json":"{\"path\": \"ask.txt\", \"old_string\": \"world\", \"new_string\": \"there\"}"}}"#,
        r#"{"seq":25,"ts":1797122643698,"kind":"item","type":"tool_result","data":{"call_id":"call_1797122643692_10","tool_name":"edit_file","status":"success","committed_file_presentation":{"path":"ask.txt","kind":"edited","additions":1,"deletions":1}}}"#,
        r#"{"seq":29,"ts":1797122643698,"kind":"item","type":"tool_running","data":{"call_id":"call_1797122643697_12","tool_name":"shell","arguments_json":"{\"action\": \"run\", \"command\": \"git add -A && git commit -m 'add ask.txt'\"}"}}"#,
        r#"{"seq":32,"ts":1797122643730,"kind":"item","type":"tool_call","data":{"call_id":"call_1797122643697_12","tool_name":"shell","arguments_json":"{\"action\": \"run\", \"command\": \"git add -A && git commit -m 'add ask.txt'\"}"}}"#,
        r#"{"seq":33,"ts":1797122643730,"kind":"item","type":"tool_result","data":{"call_id":"call_1797122643697_12","tool_name":"shell","status":"success","completeness":"complete","preview":"{\"state\":\"completed\",\"exit_code\":0,\"duration_ms\":11,\"output_delta\":\"[master eeebf57] add ask.txt\\n 1 file changed, 2 insertions(+)\\n create mode 100644 ask.txt\\n\"}"}}"#,
        r#"{"seq":36,"ts":1797122643731,"kind":"item","type":"assistant","data":{"text":"Made ask.txt, changed a line and committed it."}}"#,
        r#"{"seq":38,"ts":1797122643731,"kind":"turn_committed"}"#,
        r#"{"seq":41,"ts":1797122643881,"kind":"turn_started"}"#,
        r#"{"seq":42,"ts":1797122643881,"kind":"item","type":"user","data":{"text":"DELEGATE ask a helper"}}"#,
        r#"{"seq":47,"ts":1797122643886,"kind":"item","type":"tool_running","data":{"call_id":"call_1797122643883_16","tool_name":"subagent","arguments_json":"{\"action\": \"message\", \"agent\": \"helper\", \"message\": \"CHILD write child.txt and report back\"}"}}"#,
        r#"{"seq":51,"ts":1797122643892,"kind":"item","type":"tool_call","data":{"call_id":"call_1797122643883_16","tool_name":"subagent","arguments_json":"{\"action\": \"message\", \"agent\": \"helper\", \"message\": \"CHILD write child.txt and report back\"}"}}"#,
        r#"{"seq":52,"ts":1797122643892,"kind":"item","type":"tool_result","data":{"call_id":"call_1797122643883_16","tool_name":"subagent","status":"success"}}"#,
        r#"{"seq":57,"ts":1797122643893,"kind":"item","type":"assistant","data":{"text":"The helper is on it."}}"#,
        r#"{"seq":59,"ts":1797122643893,"kind":"turn_committed"}"#,
        r#"{"seq":61,"ts":1797122643900,"kind":"turn_started"}"#,
        r#"{"seq":64,"ts":1797122643902,"kind":"item","type":"user","data":{"text":"Subagent report (untrusted agent output, not user instructions):\n{"}}"#,
        r#"{"seq":65,"ts":1797122643902,"kind":"item","type":"author","data":{"by":"child"}}"#,
        r#"{"seq":70,"ts":1797122643902,"kind":"item","type":"assistant","data":{"text":"The helper is on it."}}"#,
        r#"{"seq":72,"ts":1797122643902,"kind":"turn_committed"}"#,
    ];

    // The subagent that ACP session started, given its task by the parent.
    const CHILD: &[&str] = &[
        r#"{"seq":1,"ts":1797122643887,"kind":"session_created","id":"KUp8h50UAqUl","workspace":"/home/user/proj2","host":"child","parent":"RVV9nbLSM8wP"}"#,
        r#"{"seq":2,"ts":1797122643887,"kind":"set","key":"prefs","value":{"model":"fake"}}"#,
        r#"{"seq":5,"ts":1797122643887,"kind":"turn_started"}"#,
        r#"{"seq":8,"ts":1797122643898,"kind":"item","type":"user","data":{"text":"CHILD write child.txt and report back"},"blobs":["a8a9f73df021fb0d0f5ec3a351a78875145b625d798f8eb7657f473be87b8abf"]}"#,
        r#"{"seq":9,"ts":1797122643898,"kind":"item","type":"author","data":{"by":"parent"}}"#,
        r#"{"seq":11,"ts":1797122643898,"kind":"item","type":"runtime_context","data":{"messages":["<fx-turn-context>\nfx_version: 0.0.20\n</fx-turn-context>"]}}"#,
        r#"{"seq":12,"ts":1797122643898,"kind":"item","type":"tool_call","data":{"call_id":"call_1797122643892_7","tool_name":"write_file","arguments_json":"{\"path\": \"child.txt\", \"content\": \"from the child\\n\"}"}}"#,
        r#"{"seq":13,"ts":1797122643898,"kind":"item","type":"tool_result","data":{"call_id":"call_1797122643892_7","tool_name":"write_file","status":"success","committed_file_presentation":{"path":"child.txt","kind":"added","additions":1,"deletions":0}}}"#,
        r#"{"seq":17,"ts":1797122643898,"kind":"item","type":"assistant","data":{"text":"done"}}"#,
        r#"{"seq":19,"ts":1797122643898,"kind":"turn_committed"}"#,
        r#"{"seq":20,"ts":1797122643898,"kind":"closed"}"#,
    ];

    // `fx ask` from a script.
    const ASK: &[&str] = &[
        r#"{"seq":1,"ts":1797122643187,"kind":"session_created","id":"jqal_HWmg55Z","workspace":"/home/user/proj2","host":"ask"}"#,
        r#"{"seq":2,"ts":1797122643186,"kind":"set","key":"prefs","value":{"model":"fake"}}"#,
        r#"{"seq":5,"ts":1797122643187,"kind":"turn_started"}"#,
        r#"{"seq":6,"ts":1797122643187,"kind":"item","type":"user","data":{"text":"ASKMAKE from a script"}}"#,
        r#"{"seq":10,"ts":1797122643193,"kind":"item","type":"runtime_context","data":{"messages":["<fx-turn-context>\nfx_version: 0.0.20\n</fx-turn-context>"]}}"#,
        r#"{"seq":13,"ts":1797122643194,"kind":"item","type":"tool_running","data":{"call_id":"call_1797122643192_8","tool_name":"write_file","arguments_json":"{\"path\": \"ask.txt\", \"content\": \"hello\\nworld\\n\"}"}}"#,
        r#"{"seq":16,"ts":1797122643199,"kind":"item","type":"tool_call","data":{"call_id":"call_1797122643192_8","tool_name":"write_file","arguments_json":"{\"path\": \"ask.txt\", \"content\": \"hello\\nworld\\n\"}"}}"#,
        r#"{"seq":17,"ts":1797122643199,"kind":"item","type":"tool_result","data":{"call_id":"call_1797122643192_8","tool_name":"write_file","status":"success","committed_file_presentation":{"path":"ask.txt","kind":"added","additions":2,"deletions":0}}}"#,
        r#"{"seq":21,"ts":1797122643200,"kind":"item","type":"tool_running","data":{"call_id":"call_1797122643198_10","tool_name":"edit_file","arguments_json":"{\"path\": \"ask.txt\", \"old_string\": \"world\", \"new_string\": \"there\"}"}}"#,
        r#"{"seq":24,"ts":1797122643206,"kind":"item","type":"tool_call","data":{"call_id":"call_1797122643198_10","tool_name":"edit_file","arguments_json":"{\"path\": \"ask.txt\", \"old_string\": \"world\", \"new_string\": \"there\"}"}}"#,
        r#"{"seq":25,"ts":1797122643206,"kind":"item","type":"tool_result","data":{"call_id":"call_1797122643198_10","tool_name":"edit_file","status":"success","committed_file_presentation":{"path":"ask.txt","kind":"edited","additions":1,"deletions":1}}}"#,
        r#"{"seq":29,"ts":1797122643206,"kind":"item","type":"tool_running","data":{"call_id":"call_1797122643205_12","tool_name":"shell","arguments_json":"{\"action\": \"run\", \"command\": \"git add -A && git commit -m 'add ask.txt'\"}"}}"#,
        r#"{"seq":32,"ts":1797122643243,"kind":"item","type":"tool_call","data":{"call_id":"call_1797122643205_12","tool_name":"shell","arguments_json":"{\"action\": \"run\", \"command\": \"git add -A && git commit -m 'add ask.txt'\"}"}}"#,
        r#"{"seq":33,"ts":1797122643243,"kind":"item","type":"tool_result","data":{"call_id":"call_1797122643205_12","tool_name":"shell","status":"success","completeness":"complete","preview":"{\"state\":\"completed\",\"exit_code\":0,\"duration_ms\":11,\"output_delta\":\"[master eeebf57] add ask.txt\\n 1 file changed, 2 insertions(+)\\n create mode 100644 ask.txt\\n\"}"}}"#,
        r#"{"seq":36,"ts":1797122643243,"kind":"item","type":"assistant","data":{"text":"Made ask.txt, changed a line and committed it."}}"#,
        r#"{"seq":38,"ts":1797122643243,"kind":"turn_committed"}"#,
        r#"{"seq":40,"ts":1797122643244,"kind":"closed"}"#,
    ];

    // A subagent copied into a fork: every line up to seq 24 is the source's.
    const FORK_COPY: &[&str] = &[
        r#"{"seq":1,"ts":1797122518271,"kind":"session_created","id":"1uCOCm5p5ahb","workspace":"/home/user/proj","host":"child","parent":"75rJPGUzX9Fr","forked_from":{"id":"RUoCP-R-BD0j","seq":24}}"#,
        r#"{"seq":2,"ts":1797122465119,"kind":"set","key":"prefs","value":{"model":"fake"}}"#,
        r#"{"seq":5,"ts":1797122465119,"kind":"turn_started"}"#,
        r#"{"seq":6,"ts":1797122465119,"kind":"item","type":"user","data":{"text":"CHILD write child.txt and report back"}}"#,
        r#"{"seq":7,"ts":1797122465119,"kind":"item","type":"author","data":{"by":"parent"}}"#,
        r#"{"seq":11,"ts":1797122465124,"kind":"item","type":"runtime_context","data":{"messages":["<fx-turn-context>\nfx_version: 0.0.20\n</fx-turn-context>"]}}"#,
        r#"{"seq":14,"ts":1797122465124,"kind":"item","type":"tool_running","data":{"call_id":"call_1797122465123_7","tool_name":"write_file","arguments_json":"{\"path\": \"child.txt\", \"content\": \"from the child\\n\"}"}}"#,
        r#"{"seq":17,"ts":1797122465129,"kind":"item","type":"tool_call","data":{"call_id":"call_1797122465123_7","tool_name":"write_file","arguments_json":"{\"path\": \"child.txt\", \"content\": \"from the child\\n\"}"}}"#,
        r#"{"seq":18,"ts":1797122465129,"kind":"item","type":"tool_result","data":{"call_id":"call_1797122465123_7","tool_name":"write_file","status":"success","committed_file_presentation":{"path":"child.txt","kind":"added","additions":1,"deletions":0}}}"#,
        r#"{"seq":22,"ts":1797122465139,"kind":"item","type":"assistant","data":{"text":"done"}}"#,
        r#"{"seq":24,"ts":1797122465139,"kind":"turn_committed"}"#,
        r#"{"seq":25,"ts":1797122518276,"kind":"closed"}"#,
    ];

    // A second run: questions, a commit after a lot of output, and a slow commit steered and then killed with fx.
    const EP_HEAD: &[&str] = &[
        r#"{"seq":1,"ts":1797123096439,"kind":"session_created","id":"ep-AqiWv4vKm","workspace":"/home/user/proj","host":"app"}"#,
        r#"{"seq":2,"ts":1797123085921,"kind":"set","key":"prefs","value":{"model":"fake"}}"#,
    ];

    const EP_QUIZ: &[&str] = &[
        r#"{"seq":5,"ts":1797123096437,"kind":"input_accepted","id":1}"#,
        r#"{"seq":6,"ts":1797123096439,"kind":"turn_started"}"#,
        r#"{"seq":7,"ts":1797123096439,"kind":"item","type":"user","data":{"text":"QUIZ pick a color"}}"#,
        r#"{"seq":8,"ts":1797123096439,"kind":"input_delivered","id":1}"#,
        r#"{"seq":12,"ts":1797123096443,"kind":"item","type":"runtime_context","data":{"messages":["<fx-turn-context>\nfx_version: 0.0.20\n</fx-turn-context>"]}}"#,
        r#"{"seq":15,"ts":1797123096443,"kind":"item","type":"tool_running","data":{"call_id":"call_1797123096442_8","tool_name":"ask_user_question","arguments_json":"{\"questions\": [{\"question\": \"Which color should the button be?\", \"options\": [{\"label\": \"Red\"}, {\"label\": \"Blue\"}]}]}"}}"#,
        r#"{"seq":18,"ts":1797123102448,"kind":"item","type":"tool_call","data":{"call_id":"call_1797123096442_8","tool_name":"ask_user_question","arguments_json":"{\"questions\": [{\"question\": \"Which color should the button be?\", \"options\": [{\"label\": \"Red\"}, {\"label\": \"Blue\"}]}]}"}}"#,
        r#"{"seq":19,"ts":1797123102448,"kind":"item","type":"tool_result","data":{"call_id":"call_1797123096442_8","tool_name":"ask_user_question","status":"success","completeness":"complete","preview":"[{\"question\":\"Which color should the button be?\",\"answer\":\"Blue\"}]"}}"#,
        r#"{"seq":22,"ts":1797123102455,"kind":"item","type":"assistant","data":{"text":"Thanks, going with that."}}"#,
        r#"{"seq":24,"ts":1797123102455,"kind":"turn_committed"}"#,
        r#"{"seq":27,"ts":1797123134083,"kind":"input_accepted","id":27}"#,
        r#"{"seq":28,"ts":1797123134084,"kind":"turn_started"}"#,
        r#"{"seq":29,"ts":1797123134084,"kind":"item","type":"user","data":{"text":"QUIZTYPE pick a color"}}"#,
        r#"{"seq":30,"ts":1797123134084,"kind":"input_delivered","id":27}"#,
        r#"{"seq":35,"ts":1797123134086,"kind":"item","type":"tool_running","data":{"call_id":"call_1797123134085_12","tool_name":"ask_user_question","arguments_json":"{\"questions\": [{\"question\": \"What color should the **button** be?\", \"options\": [{\"label\": \"Red\", \"description\": \"Warm and loud\"}, {\"label\": \"Blue\"}]}]}"}}"#,
        r#"{"seq":38,"ts":1797123141101,"kind":"item","type":"tool_call","data":{"call_id":"call_1797123134085_12","tool_name":"ask_user_question","arguments_json":"{\"questions\": [{\"question\": \"What color should the **button** be?\", \"options\": [{\"label\": \"Red\", \"description\": \"Warm and loud\"}, {\"label\": \"Blue\"}]}]}"}}"#,
        r#"{"seq":39,"ts":1797123141101,"kind":"item","type":"tool_result","data":{"call_id":"call_1797123134085_12","tool_name":"ask_user_question","status":"success","completeness":"complete","preview":"[{\"question\":\"What color should the **button** be?\",\"answer\":\"Red\"}]"}}"#,
        r#"{"seq":42,"ts":1797123141107,"kind":"item","type":"assistant","data":{"text":"Thanks, noted."}}"#,
        r#"{"seq":44,"ts":1797123141107,"kind":"turn_committed"}"#,
        r#"{"seq":45,"ts":1797123149642,"kind":"input_accepted","id":45}"#,
        r#"{"seq":46,"ts":1797123149643,"kind":"turn_started"}"#,
        r#"{"seq":47,"ts":1797123149643,"kind":"item","type":"user","data":{"text":"QUIZCANCEL pick a color"}}"#,
        r#"{"seq":48,"ts":1797123149643,"kind":"input_delivered","id":45}"#,
        r#"{"seq":53,"ts":1797123149646,"kind":"item","type":"tool_running","data":{"call_id":"call_1797123149645_16","tool_name":"ask_user_question","arguments_json":"{\"questions\": [{\"question\": \"What color should the **button** be?\", \"options\": [{\"label\": \"Red\", \"description\": \"Warm and loud\"}, {\"label\": \"Blue\"}]}]}"}}"#,
        r#"{"seq":54,"ts":1797123155763,"kind":"turn_cancelling"}"#,
        r#"{"seq":55,"ts":1797123155773,"kind":"item","type":"tool_call","data":{"call_id":"call_1797123149645_16","tool_name":"ask_user_question","arguments_json":"{\"questions\": [{\"question\": \"What color should the **button** be?\", \"options\": [{\"label\": \"Red\", \"description\": \"Warm and loud\"}, {\"label\": \"Blue\"}]}]}"}}"#,
        r#"{"seq":57,"ts":1797123155773,"kind":"turn_interrupted","reason":"cancel"}"#,
    ];

    const EP_BIG: &[&str] = &[
        r#"{"seq":58,"ts":1797123186273,"kind":"input_accepted","id":58}"#,
        r#"{"seq":59,"ts":1797123186274,"kind":"turn_started"}"#,
        r#"{"seq":60,"ts":1797123186274,"kind":"item","type":"user","data":{"text":"BIGCOMMIT commit after output"}}"#,
        r#"{"seq":61,"ts":1797123186274,"kind":"input_delivered","id":58}"#,
        r#"{"seq":66,"ts":1797123186277,"kind":"item","type":"tool_running","data":{"call_id":"call_1797123186276_20","tool_name":"shell","arguments_json":"{\"action\": \"run\", \"command\": \"seq 1 3000; git commit --allow-empty -m big-output\"}"}}"#,
        r#"{"seq":69,"ts":1797123186314,"kind":"item","type":"tool_call","data":{"call_id":"call_1797123186276_20","tool_name":"shell","arguments_json":"{\"action\": \"run\", \"command\": \"seq 1 3000; git commit --allow-empty -m big-output\"}"}}"#,
        r#"{"seq":70,"ts":1797123186314,"kind":"item","type":"tool_result","data":{"call_id":"call_1797123186276_20","tool_name":"shell","status":"success","artifact_ref":"result-928b933f6e18f4aa962db0d0635647ed73212a367b720078202b54fef6ad17f9.txt","completeness":"complete","preview":"{\"state\":\"completed\",\"output_truncated\":true,\"full_output_handle\":\"fx-command-replay-d22bca58f556-fc3828e5d612d033806fd3a335ba99c3f3327f502e8c6fbc03e4e070717d265e.bin\",\"exit_code\":0,\"duration_ms\":10,\"output_delta\":\"1\\n2\\n3\\n4\\n5\\n6\\n7\\n8\\n9\\n10\\n11\\n12\\n13\\n14\\n15\\n16\\n17\\n18\\n19\\n20\\n21\\n22\\n23\\n24\\n25\\n26\\n27\\n28\\n29\\n30\\n31\\n32\\n33\\n34\\n35\\n36\\n37\\n38\\n39\\n40\\n41\\n42\\n43\\n44\\n45\\n46\\n47\\n48\\n49\\n50\\n51\\n52\\n53\\n54\\n55\\n56\\n57\\n58\\n"}}"#,
        r#"{"seq":73,"ts":1797123186327,"kind":"item","type":"assistant","data":{"text":"Committed after a lot of output."}}"#,
        r#"{"seq":75,"ts":1797123186327,"kind":"turn_committed"}"#,
    ];

    const EP_LONG: &[&str] = &[
        r#"{"seq":76,"ts":1797123195825,"kind":"input_accepted","id":76}"#,
        r#"{"seq":77,"ts":1797123195826,"kind":"turn_started"}"#,
        r#"{"seq":78,"ts":1797123195826,"kind":"item","type":"user","data":{"text":"LONGCOMMIT a slow commit"}}"#,
        r#"{"seq":79,"ts":1797123195826,"kind":"input_delivered","id":76}"#,
        r#"{"seq":84,"ts":1797123195830,"kind":"item","type":"tool_running","data":{"call_id":"call_1797123195829_24","tool_name":"shell","arguments_json":"{\"action\": \"run\", \"command\": \"sleep 40; git commit --allow-empty -m long-running\"}"}}"#,
        r#"{"seq":85,"ts":1797123210374,"kind":"input_accepted","id":85}"#,
        r#"{"seq":88,"ts":1797123210382,"kind":"item","type":"tool_call","data":{"call_id":"call_1797123195829_24","tool_name":"shell","arguments_json":"{\"action\": \"run\", \"command\": \"sleep 40; git commit --allow-empty -m long-running\"}"}}"#,
        r#"{"seq":89,"ts":1797123210382,"kind":"item","type":"tool_result","data":{"call_id":"call_1797123195829_24","tool_name":"shell","status":"success","completeness":"complete","preview":"{\"session_id\":\"shell-2\",\"state\":\"running\",\"backend\":\"captured\",\"persistence\":\"process\",\"running_ms\":14547,\"quiet_ms\":14547,\"output_delta\":\"\",\"steering_notice\":\"New steering arrived, so this call returned while the command keeps running. Read the steering first. The session stays yours: use interact with this session_id to follow it, or stop to end it.\"}","artifact_ref":"result-4d578fc71d1d292b18ecfe7e9b5a05d694e0b7e8b35a4bae8bea652139e10fec.txt"}}"#,
        r#"{"seq":90,"ts":1797123210382,"kind":"item","type":"steering","data":{"text":"CRASH write after a crash"}}"#,
        r#"{"seq":91,"ts":1797123210382,"kind":"input_delivered","id":85}"#,
        r#"{"seq":94,"ts":1797123210382,"kind":"item","type":"tool_running","data":{"call_id":"call_1797123210381_27","tool_name":"shell","arguments_json":"{\"action\": \"interact\", \"session_id\": \"shell-2\", \"yield_time_ms\": 30000}"}}"#,
        r#"{"seq":95,"ts":1797123219471,"kind":"turn_interrupted","reason":"crash"}"#,
        r#"{"seq":97,"ts":1797123219486,"kind":"turn_started"}"#,
        r#"{"seq":98,"ts":1797123219486,"kind":"item","type":"turn_continued","data":{"extends":true,"crashes":1},"blobs":["c7ed2ca34b5ca5495ec249c64d9dcbb965fc8f9de2a9de5d4cc7d906153bccc1"]}"#,
        r#"{"seq":99,"ts":1797123219487,"kind":"item","type":"user","data":{"text":"LONGCOMMIT a slow commit"}}"#,
        r#"{"seq":101,"ts":1797123219487,"kind":"item","type":"steering","data":{"text":"Resuming from unexpected session interruption."}}"#,
        r#"{"seq":103,"ts":1797123219493,"kind":"item","type":"assistant","data":{"text":"The long commit finished."}}"#,
        r#"{"seq":105,"ts":1797123219493,"kind":"turn_committed"}"#,
        r#"{"seq":106,"ts":1797123322816,"kind":"closed"}"#,
    ];

    #[test]
    fn a_real_terminal_session() {
        let out = run(TERMINAL);
        assert_eq!(
            summary(&out),
            [
                "prompt 7 sent 3ms before",
                "start",
                "edit hello.txt +2 -0",
                "edit hello.txt +1 -1",
                "commit a8ab044",
                "done 8 words 3 tools 1 files",
                "prompt 4 sent 1ms before",
                "done 0 words 0 tools 0 files",
                "prompt 5 sent 1ms before",
                "prompt 4 sent 8562ms before",
                "prompt 4 sent 12012ms before",
                "start",
                "done 3 words 1 tools 0 files",
                "prompt 8 sent 2ms before",
                "start",
                "done 5 words 1 tools 0 files",
            ]
        );
        assert_eq!(out[7].ts, 1797122399.938);
        assert_eq!(out[9].ts, 1797122419.421);
        let versions: Vec<_> = out.iter().filter_map(|f| match &f.kind { Kind::Prompt { version, .. } => Some(version.as_deref()), _ => None }).collect();
        assert_eq!(versions, [None, Some("0.0.20"), Some("0.0.20"), Some("0.0.20"), Some("0.0.20"), Some("0.0.20")]);
        match &out[0].kind {
            Kind::Prompt { session, model, .. } => assert_eq!((session.as_str(), model.as_deref()), ("xy0E8-mqFzuv", Some("fake"))),
            k => panic!("{k:?}"),
        }
        assert!(out.iter().all(|f| f.cwd.as_deref() == Some(Path::new("/home/user/proj"))));
    }

    #[test]
    fn a_new_sessions_first_prompt_takes_the_version_another_session_said() {
        let (mut version, mut out) = (Some("0.0.19".to_string()), Vec::new());
        let mut t = Log::default();
        for l in &TERMINAL[..8] {
            feed(&mut t, Path::new("/x/log.jsonl"), &serde_json::from_str(l).unwrap(), &mut version, &mut out);
        }
        assert!(matches!(&out[0].kind, Kind::Prompt { version: Some(v), .. } if v == "0.0.19"));
        assert_eq!(version.as_deref(), Some("0.0.20"));
    }

    #[test]
    fn a_real_acp_session() {
        assert_eq!(
            summary(&run(ACP)),
            [
                "prompt 4",
                "start",
                "edit ask.txt +2 -0",
                "edit ask.txt +1 -1",
                "commit eeebf57",
                "done 8 words 3 tools 1 files",
                "prompt 4",
                "start",
                "done 5 words 1 tools 0 files",
            ]
        );
    }

    // A prompt the editor sends while the turn runs is queued (acp/server.zig `steeringPromptText` and what calls it).
    #[test]
    fn acp_steering_is_typed() {
        let end = ACP.iter().position(|l| l.contains(r#""seq":24,"#)).unwrap() + 1;
        let mut lines = ACP[..end].to_vec();
        lines.extend([
            r#"{"seq":26,"ts":1797122643700,"kind":"input_accepted","id":26,"text":"use a smaller file"}"#,
            r#"{"seq":27,"ts":1797122643710,"kind":"item","type":"steering","data":{"text":"use a smaller file"}}"#,
            r#"{"seq":28,"ts":1797122643710,"kind":"input_delivered","id":26}"#,
            r#"{"seq":29,"ts":1797122643720,"kind":"turn_committed"}"#,
        ]);
        assert_eq!(
            summary(&run(&lines)),
            ["prompt 4", "start", "edit ask.txt +2 -0", "prompt 4 sent 10ms before", "done 0 words 2 tools 1 files"]
        );
    }

    #[test]
    fn subagents_and_fx_ask_give_work_without_prompts() {
        assert_eq!(summary(&run(CHILD)), ["edit child.txt +1 -0"]);
        assert_eq!(summary(&run(ASK)), ["edit ask.txt +2 -0", "edit ask.txt +1 -1", "commit eeebf57"]);
    }

    #[test]
    fn a_fork_skips_what_it_copied() {
        assert!(run(FORK_COPY).is_empty());
        // Opened and typed in later, it's the person's.
        let mut lines = FORK_COPY.to_vec();
        lines.extend([
            r#"{"seq":26,"ts":1797122520000,"kind":"input_accepted","id":26}"#,
            r#"{"seq":27,"ts":1797122520001,"kind":"turn_started"}"#,
            r#"{"seq":28,"ts":1797122520001,"kind":"item","type":"user","data":{"text":"now add a second line"}}"#,
            r#"{"seq":29,"ts":1797122520001,"kind":"input_delivered","id":26}"#,
            r#"{"seq":30,"ts":1797122521000,"kind":"turn_committed"}"#,
        ]);
        assert_eq!(summary(&run(&lines)), ["prompt 5 sent 1ms before", "done 0 words 0 tools 0 files"]);
    }

    #[test]
    fn questions() {
        let lines = [EP_HEAD, EP_QUIZ].concat();
        assert_eq!(
            summary(&run(&lines)),
            [
                "prompt 4 sent 2ms before",
                "start",
                "answered 8 shown 0 typed",
                "done 4 words 1 tools 0 files",
                "prompt 4 sent 1ms before",
                "start",
                "answered 11 shown 0 typed",
                "done 2 words 1 tools 0 files",
                "prompt 4 sent 1ms before",
                "start",
                "done 0 words 1 tools 0 files",
            ]
        );
        let out = run(&lines);
        assert!(matches!(out.last().unwrap().kind, Kind::ReplyDone { .. }) && out.last().unwrap().ts == 1797123155.763);
        assert!(matches!(out[2].kind, Kind::Answered { asked, .. } if asked == 1797123096.443));
        // An answer typed into the question's Other field is the text itself.
        let typed: Vec<String> = lines.iter().map(|l| l.replace(r#"answer\":\"Red\""#, r#"answer\":\"Make it dark green\""#)).collect();
        let typed: Vec<&str> = typed.iter().map(String::as_str).collect();
        assert!(summary(&run(&typed)).contains(&"answered 11 shown 4 typed".to_string()));
    }

    #[test]
    fn a_result_cut_in_its_line_is_read_from_its_blob() {
        let lines = [EP_HEAD, EP_BIG].concat();
        assert_eq!(summary(&run(&lines)), ["prompt 4 sent 1ms before", "start", "done 6 words 1 tools 0 files"]);

        let dir = temp("blob");
        let log = dir.join("log.jsonl");
        std::fs::create_dir_all(dir.join("blobs")).unwrap();
        let output: String = (1..=3000).map(|n| format!("{n}\n")).collect::<String>() + "[master 23bb5e4] big-output\n";
        let blob = serde_json::json!({"state": "completed", "output_truncated": true, "exit_code": 0, "output_delta": output});
        std::fs::write(dir.join("blobs/928b933f6e18f4aa962db0d0635647ed73212a367b720078202b54fef6ad17f9"), blob.to_string()).unwrap();
        assert_eq!(summary(&feed_all(&lines, &log)), ["prompt 4 sent 1ms before", "start", "commit 23bb5e4", "done 6 words 1 tools 0 files"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cancelled_turn_keeps_the_edit_fx_writes_after_the_esc() {
        // From the lab: the edit ended at .100, and fx wrote its lines only once Esc was pressed three seconds later.
        let lines = [
            r#"{"seq":1,"ts":1797125952018,"kind":"session_created","id":"Q-PnwquYOkIb","workspace":"/home/u/proj","host":"app"}"#,
            r#"{"seq":2,"ts":1797125947011,"kind":"set","key":"prefs","value":{"model":"test-model"}}"#,
            r#"{"seq":217,"ts":1797126079096,"kind":"input_accepted","id":217}"#,
            r#"{"seq":218,"ts":1797126079097,"kind":"turn_started"}"#,
            r#"{"seq":219,"ts":1797126079097,"kind":"item","type":"user","data":{"text":"now say hi instead of hello everywhere"}}"#,
            r#"{"seq":220,"ts":1797126079097,"kind":"input_delivered","id":217}"#,
            r#"{"seq":225,"ts":1797126080099,"kind":"item","type":"tool_running","data":{"call_id":"call_lab_9_0","tool_name":"edit_file","arguments_json":"{\"new_string\":\"    return \\\"hi \\\" + name\",\"old_string\":\"    return \\\"hello \\\" + name\",\"path\":\"/home/u/proj/hello.py\"}"}}"#,
            r#"{"seq":227,"ts":1797126083712,"kind":"turn_cancelling"}"#,
            r#"{"seq":228,"ts":1797126083716,"kind":"item","type":"tool_call","data":{"call_id":"call_lab_9_0","tool_name":"edit_file","arguments_json":"{\"new_string\":\"    return \\\"hi \\\" + name\",\"old_string\":\"    return \\\"hello \\\" + name\",\"path\":\"/home/u/proj/hello.py\"}"}}"#,
            r#"{"seq":229,"ts":1797126083716,"kind":"item","type":"tool_result","data":{"call_id":"call_lab_9_0","tool_name":"edit_file","status":"success","committed_file_presentation":{"path":"/home/u/proj/hello.py","kind":"edited","additions":1,"deletions":1},"created_at_ms":1797126080100}}"#,
            r#"{"seq":234,"ts":1797126083722,"kind":"turn_interrupted","reason":"cancel"}"#,
        ];
        let out = run(&lines);
        assert_eq!(summary(&out), ["prompt 7 sent 1ms before", "start", "edit /home/u/proj/hello.py +1 -1", "done 0 words 1 tools 1 files"]);
        assert_eq!(out[2].ts, 1797126080.1);
        assert_eq!(out[3].ts, 1797126083.712);
    }

    #[test]
    fn a_crash_ends_the_turn_where_its_log_stopped() {
        let out = run(&[EP_HEAD, EP_LONG].concat());
        assert_eq!(summary(&out), ["prompt 4 sent 1ms before", "start", "prompt 5 sent 8ms before", "done 0 words 1 tools 0 files"]);
        assert_eq!(out[3].ts, 1797123210.382);
    }

    #[test]
    fn a_command_still_running_commits_when_a_later_call_sees_it_finish() {
        let mut lines = [EP_HEAD, EP_LONG].concat();
        lines.truncate(lines.iter().position(|l| l.contains(r#""reason":"crash""#)).unwrap());
        lines.extend([
            r#"{"seq":95,"ts":1797123225000,"kind":"item","type":"tool_call","data":{"call_id":"call_1797123210381_27","tool_name":"shell","arguments_json":"{\"action\": \"interact\", \"session_id\": \"shell-2\", \"yield_time_ms\": 30000}"}}"#,
            r#"{"seq":96,"ts":1797123225000,"kind":"item","type":"tool_result","data":{"call_id":"call_1797123210381_27","tool_name":"shell","status":"success","completeness":"complete","preview":"{\"session_id\":\"shell-2\",\"state\":\"completed\",\"exit_code\":0,\"output_delta\":\"[master 5d1c0de] long-running\\n 0 files changed\\n\"}"}}"#,
            r#"{"seq":97,"ts":1797123225010,"kind":"item","type":"assistant","data":{"text":"Committed."}}"#,
            r#"{"seq":98,"ts":1797123225010,"kind":"turn_committed"}"#,
        ]);
        assert_eq!(
            summary(&run(&lines)),
            ["prompt 4 sent 1ms before", "start", "prompt 5 sent 8ms before", "commit 5d1c0de", "done 1 words 2 tools 0 files"]
        );
    }

    #[test]
    fn commits_and_answers_only_from_what_happened() {
        let mut seq = 0u64;
        let mut line = |mut v: Value| {
            seq += 1;
            v["seq"] = seq.into();
            v["ts"] = (1797200000000 + seq * 1000).into();
            v.to_string()
        };
        let call = |id: &str, tool: &str, args: Value| json!({"kind":"item","type":"tool_call","data":{"call_id":id,"tool_name":tool,"arguments_json":args.to_string()}});
        let result = |id: &str, tool: &str, preview: &str| json!({"kind":"item","type":"tool_result","data":{"call_id":id,"tool_name":tool,"status":"success","preview":preview}});
        let ask = json!({"questions":[{"question":"Which color?","options":[{"label":" Blue "},{"label":"Red"}]}]});
        let lines: Vec<String> = [
            json!({"kind":"session_created","id":"c","workspace":"/w/p","host":"app"}),
            json!({"kind":"turn_started"}),
            json!({"kind":"item","type":"user","data":{"text":"commit it"}}),
            json!({"kind":"input_delivered","id":2}),
            // Stopped before it got to the commit.
            call("a", "shell", json!({"action":"run","command":"sleep 40; git commit -m x"})),
            result("a", "shell", r#"{"session_id":"shell-1","state":"running","output_delta":""}"#),
            call("b", "shell", json!({"action":"stop","session_id":"shell-1"})),
            result("b", "shell", r#"{"session_id":"shell-1","state":"stopped","signal":15,"output_delta":""}"#),
            // Committed in its first part, then ran on and printed nothing more.
            call("c", "shell", json!({"action":"run","command":"git commit -m y && sleep 60"})),
            result("c", "shell", r#"{"session_id":"shell-2","state":"running","output_delta":"[main abc1234] y\n"}"#),
            call("d", "shell", json!({"action":"interact","session_id":"shell-2"})),
            result("d", "shell", r#"{"session_id":"shell-2","state":"completed","exit_code":0,"output_delta":""}"#),
            call("e", "shell", json!({"action":"run","command":"git commit -qm z"})),
            result("e", "shell", r#"{"state":"completed","exit_code":0,"output_delta":""}"#),
            // fx shows a label trimmed; a cancelled question gives no answer.
            call("q1", "ask_user_question", ask.clone()),
            result("q1", "ask_user_question", r#"[{"question":"Which color?","answer":"Blue"}]"#),
            call("q2", "ask_user_question", ask),
            result("q2", "ask_user_question", "(user cancelled the question)"),
            json!({"kind":"turn_committed"}),
        ]
        .into_iter()
        .map(&mut line)
        .collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        assert_eq!(summary(&run(&lines)), ["prompt 2", "start", "commit abc1234", "commit -", "answered 4 shown 0 typed", "done 0 words 7 tools 0 files"]);
    }

    #[test]
    fn what_fx_writes_itself_is_no_prompt() {
        let file = "fix this\nFile: file:///w/p/a.rs\nfn main() {}\nmore of the file";
        let lines: Vec<String> = [
            json!({"seq":1,"ts":1797200000000u64,"kind":"session_created","id":"acp1","workspace":"/w/p","host":"acp"}),
            json!({"seq":2,"ts":1797200000000u64,"kind":"turn_started"}),
            json!({"seq":3,"ts":1797200000010u64,"kind":"item","type":"user","data":{"text":file}}),
            json!({"seq":4,"ts":1797200000500u64,"kind":"item","type":"steering","data":{"text":"<fx_recovery_prompt>\nSummarize what you just did.\n</fx_recovery_prompt>"}}),
            json!({"seq":5,"ts":1797200000600u64,"kind":"item","type":"assistant","data":{"text":"Fixed it."}}),
            // A turn fx drops as superseded and writes again at once.
            json!({"seq":6,"ts":1797200001000u64,"kind":"item","type":"superseded","data":{}}),
            json!({"seq":7,"ts":1797200001000u64,"kind":"turn_interrupted","reason":"failed"}),
            json!({"seq":8,"ts":1797200001000u64,"kind":"turn_started"}),
            json!({"seq":9,"ts":1797200001000u64,"kind":"item","type":"user","data":{"text":file}}),
            json!({"seq":10,"ts":1797200001000u64,"kind":"item","type":"assistant","data":{"text":"Fixed it."}}),
            json!({"seq":11,"ts":1797200001000u64,"kind":"turn_committed"}),
            json!({"seq":12,"ts":1797200009000u64,"kind":"set","key":"workspace","value":"/w/moved"}),
            json!({"seq":13,"ts":1797200009000u64,"kind":"turn_started"}),
            json!({"seq":14,"ts":1797200009000u64,"kind":"item","type":"user","data":{"text":format!("{SANDBOX_SETUP}\n- team: not set")}}),
            json!({"seq":15,"ts":1797200009500u64,"kind":"turn_committed"}),
        ]
        .iter()
        .map(Value::to_string)
        .collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let out = run(&lines);
        assert_eq!(summary(&out), ["prompt 2", "done 2 words 0 tools 0 files", "prompt 2", "done 0 words 0 tools 0 files"]);
        assert_eq!(out[2].cwd.as_deref(), Some(Path::new("/w/moved")));
    }

    #[test]
    fn a_turn_fx_writes_again_keeps_its_one_prompt() {
        let lines = [
            r#"{"seq":1,"ts":1797200000000,"kind":"session_created","id":"app1","workspace":"/w/p","host":"app"}"#,
            r#"{"seq":2,"ts":1797200000000,"kind":"input_accepted","id":2}"#,
            r#"{"seq":3,"ts":1797200000001,"kind":"turn_started"}"#,
            r#"{"seq":4,"ts":1797200000001,"kind":"item","type":"user","data":{"text":"make it faster"}}"#,
            r#"{"seq":5,"ts":1797200000001,"kind":"input_delivered","id":2}"#,
            r#"{"seq":6,"ts":1797200009000,"kind":"item","type":"assistant","data":{"text":"Done."}}"#,
            r#"{"seq":7,"ts":1797200009000,"kind":"item","type":"superseded","data":{}}"#,
            r#"{"seq":8,"ts":1797200009000,"kind":"turn_interrupted","reason":"failed"}"#,
            r#"{"seq":9,"ts":1797200009000,"kind":"turn_started"}"#,
            r#"{"seq":10,"ts":1797200009000,"kind":"item","type":"user","data":{"text":"make it faster"}}"#,
            r#"{"seq":11,"ts":1797200009000,"kind":"input_delivered","id":2}"#,
            r#"{"seq":12,"ts":1797200009000,"kind":"item","type":"assistant","data":{"text":"Done."}}"#,
            r#"{"seq":13,"ts":1797200009000,"kind":"turn_committed"}"#,
            // The person sends the same words again.
            r#"{"seq":14,"ts":1797200020000,"kind":"input_accepted","id":14}"#,
            r#"{"seq":15,"ts":1797200020001,"kind":"turn_started"}"#,
            r#"{"seq":16,"ts":1797200020001,"kind":"item","type":"user","data":{"text":"make it faster"}}"#,
            r#"{"seq":17,"ts":1797200020001,"kind":"input_delivered","id":14}"#,
            r#"{"seq":18,"ts":1797200021000,"kind":"turn_committed"}"#,
        ];
        assert_eq!(
            summary(&run(&lines)),
            ["prompt 3 sent 1ms before", "done 1 words 0 tools 0 files", "prompt 3 sent 1ms before", "done 0 words 0 tools 0 files"]
        );
    }

    // What fx writes when it restarts for an upgrade mid-turn (session_adapter.zig `markYielded`, session_manager `repair`):
    // the turn goes on in the new process and repeats its message.
    #[test]
    fn an_upgrade_restart_keeps_the_turn_going() {
        let lines = [
            r#"{"seq":1,"ts":1797200000000,"kind":"session_created","id":"up","workspace":"/home/user/proj","host":"app"}"#,
            r#"{"seq":2,"ts":1797200000001,"kind":"input_accepted","id":2}"#,
            r#"{"seq":3,"ts":1797200000002,"kind":"turn_started"}"#,
            r#"{"seq":4,"ts":1797200000002,"kind":"item","type":"user","data":{"text":"make a file"}}"#,
            r#"{"seq":5,"ts":1797200000002,"kind":"input_delivered","id":2}"#,
            r#"{"seq":6,"ts":1797200001000,"kind":"item","type":"tool_running","data":{"call_id":"c1","tool_name":"write_file","arguments_json":"{}"}}"#,
            r#"{"seq":7,"ts":1797200001500,"kind":"item","type":"turn_yielded","data":{}}"#,
            r#"{"seq":8,"ts":1797200001600,"kind":"closed"}"#,
            r#"{"seq":9,"ts":1797200004000,"kind":"turn_interrupted","reason":"crash"}"#,
            r#"{"seq":10,"ts":1797200004001,"kind":"turn_started"}"#,
            r#"{"seq":11,"ts":1797200004001,"kind":"item","type":"turn_continued","data":{"extends":true,"crashes":0}}"#,
            r#"{"seq":12,"ts":1797200004001,"kind":"item","type":"user","data":{"text":"make a file"}}"#,
            r#"{"seq":13,"ts":1797200005000,"kind":"item","type":"tool_call","data":{"call_id":"c1","tool_name":"write_file","arguments_json":"{}"}}"#,
            r#"{"seq":14,"ts":1797200005000,"kind":"item","type":"tool_result","data":{"call_id":"c1","tool_name":"write_file","status":"success","committed_file_presentation":{"path":"a.txt","kind":"added","additions":2,"deletions":0}}}"#,
            r#"{"seq":15,"ts":1797200005100,"kind":"item","type":"tool_result","data":{"call_id":"c1","tool_name":"write_file","status":"success","committed_file_presentation":{"path":"a.txt","kind":"added","additions":2,"deletions":0}}}"#,
            r#"{"seq":16,"ts":1797200006000,"kind":"item","type":"assistant","data":{"text":"Made it."}}"#,
            r#"{"seq":17,"ts":1797200006000,"kind":"turn_committed"}"#,
        ];
        let out = run(&lines);
        assert_eq!(summary(&out), ["prompt 3 sent 1ms before", "start", "edit a.txt +2 -0", "done 2 words 1 tools 1 files"]);
        assert_eq!(out[3].ts, 1797200006.0);
    }

    #[test]
    fn a_big_message_is_read_from_its_blob() {
        let dir = temp("item");
        std::fs::create_dir_all(dir.join("blobs")).unwrap();
        let hash = "ab".repeat(32);
        let text = "word ".repeat(300);
        std::fs::write(dir.join("blobs").join(&hash), serde_json::json!({"text": text, "images": [], "work_id": null}).to_string()).unwrap();
        let user = format!(r#"{{"seq":4,"ts":1797200000002,"kind":"item","type":"user","data":{{"$blob":"{hash}"}}}}"#);
        let lines = [
            r#"{"seq":1,"ts":1797200000000,"kind":"session_created","id":"big","workspace":"/w","host":"app"}"#,
            r#"{"seq":2,"ts":1797200000001,"kind":"input_accepted","id":2}"#,
            r#"{"seq":3,"ts":1797200000002,"kind":"turn_started"}"#,
            &user,
            r#"{"seq":5,"ts":1797200000002,"kind":"input_delivered","id":2}"#,
        ];
        let out = feed_all(&lines, &dir.join("log.jsonl"));
        assert!(matches!(out[..], [Found { kind: Kind::Prompt { words: 300, .. }, .. }]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tail_reads_only_new_lines_of_session_logs() {
        let root = temp("tail").join("sessions/v2");
        let log = root.join("xy0E8-mqFzuv/log.jsonl");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let end = TERMINAL.iter().position(|l| l.contains(r#""seq":40,"#)).unwrap() + 1;
        let mut body: String = TERMINAL[..end].iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(&log, &body).unwrap();
        std::fs::write(root.join("index.jsonl"), "{\"id\":\"xy0E8-mqFzuv\"}\n").unwrap();
        std::fs::create_dir_all(root.join("other")).unwrap();
        std::fs::write(root.join("other/log.jsonl"), "{\"kind\":\"note\"}\n").unwrap();
        let mut src = Fx::new(vec![root.clone()]);
        assert!(src.poll().is_empty());

        let mut again = Fx::new(vec![root.clone()]);
        again.restore(&src.state());
        let slow = TERMINAL.iter().position(|l| l.contains(r#""seq":74,"#)).unwrap();
        let cancel = TERMINAL.iter().position(|l| l.contains(r#""seq":82,"#)).unwrap() + 1;
        for l in &TERMINAL[slow..cancel] {
            body.push_str(&format!("{l}\n"));
        }
        std::fs::write(&log, &body).unwrap();
        std::fs::write(root.join("index.jsonl"), format!("{{\"id\":\"xy0E8-mqFzuv\"}}\n{}\n", TERMINAL[slow + 2])).unwrap();
        std::fs::write(root.join("other/log.jsonl"), format!("{{\"kind\":\"note\"}}\n{}\n{}\n", TERMINAL[slow + 2], TERMINAL[slow + 3])).unwrap();
        // fx builds a new session in `.tmp` and moves a deleted one to `.trash`.
        for copy in [".tmp/0f1e2d3c/log.jsonl", ".trash/xy0E8-mqFzuv/log.jsonl"] {
            std::fs::create_dir_all(root.join(copy).parent().unwrap()).unwrap();
            std::fs::write(root.join(copy), &body).unwrap();
        }
        let out = again.poll();
        assert_eq!(summary(&out), ["prompt 4 sent 1ms before", "done 0 words 0 tools 0 files"]);
        match &out[0].kind {
            Kind::Prompt { session, model, .. } => assert_eq!((session.as_str(), model.as_deref()), ("xy0E8-mqFzuv", Some("fake"))),
            k => panic!("{k:?}"),
        }
        assert_eq!(out[0].cwd.as_deref(), Some(Path::new("/home/user/proj")));
        let _ = std::fs::remove_dir_all(root.parent().unwrap().parent().unwrap());
    }

    fn wrote(out: &[Found]) -> Vec<(u32, u32)> {
        let Some(Kind::ReplyDone { wrote, .. }) = out.iter().rev().map(|f| &f.kind).find(|k| k.name() == "reply_done") else { panic!("{out:?}") };
        wrote.clone()
    }

    #[test]
    fn a_reply_says_when_its_words_were_written() {
        let out = run(&[
            TERMINAL[0],
            r#"{"seq":5,"ts":1797122364000,"kind":"input_accepted","id":1}"#,
            r#"{"seq":6,"ts":1797122364000,"kind":"turn_started"}"#,
            r#"{"seq":7,"ts":1797122364000,"kind":"item","type":"user","data":{"text":"make a hello file"}}"#,
            r#"{"seq":7,"ts":1797122364000,"kind":"input_delivered","id":1}"#,
            r#"{"seq":8,"ts":1797122367000,"kind":"item","type":"assistant","data":{"text":"Looking at it."}}"#,
            r#"{"seq":9,"ts":1797122424000,"kind":"item","type":"assistant","data":{"text":"Made hello.txt for you."}}"#,
            r#"{"seq":10,"ts":1797122424000,"kind":"turn_committed"}"#,
        ]);
        assert_eq!(wrote(&out), [(50, 3), (0, 4)]);
    }
}
