use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Map, Value};

use super::t3code::{self, T3Code};
use super::tail::{Cuts, Part};
use super::{tail, uri_path, work, words, Found, Source, Tail, Written};
use crate::event::{App, Kind};
use crate::parse::strip_reminders;
use crate::secret::prompt_hash;
use crate::{prompt_shape, prompt_stats};

const TRANSCRIPT: &str = ".system_generated/logs/transcript.jsonl";
const PSEUDO_TOOLS: [&str; 4] = ["finish", "manage_task", "schedule", "send_message"];
const HISTORY_TAIL: u64 = 512 * 1024;
const HISTORY_SLACK: f64 = 3.0;
// Steps wait this long before they are read, so the prompt history and subagent markers that are
// written just after a transcript line are there when it is classified.
const SETTLE: f64 = 5.0;
const STALE_WAKE: f64 = 300.0;
// Set on a line that showed up while the reader was already watching its file, to when it was read.
const SEEN: &str = "_kairos_seen";
const OFFSET: &str = "_kairos_offset";
// Antigravity leaves the middle out of a long text in the transcript. The file next to it has the same steps whole.
const CUT: &str = "<truncated ";
const WHOLE: &str = "transcript_full.jsonl";

// The 1.x IDE's encrypted .pb conversations are skipped; it only gets transcripts once it moves to the 2.0 format.
pub fn default_roots() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else { return Vec::new() };
    ["antigravity", "antigravity-cli", "antigravity-ide"].iter().map(|p| home.join(".gemini").join(p)).collect()
}

pub(crate) fn list(root: &Path, files: &mut Vec<PathBuf>) {
    for e in fs::read_dir(root.join("brain")).into_iter().flatten().flatten() {
        let p = e.path().join(TRANSCRIPT);
        if p.is_file() {
            files.push(p);
        }
    }
}

// brain/<conversation>/.system_generated/logs/transcript.jsonl
pub(crate) fn wants(root: &Path, p: &Path) -> bool {
    p.strip_prefix(root.join("brain")).is_ok_and(|rest| rest.components().count() == 4 && rest.ends_with(TRANSCRIPT))
}

pub(crate) fn ts(e: &Value) -> Option<f64> {
    let s = e.get("created_at")?.as_str()?;
    let d = chrono::DateTime::parse_from_rfc3339(s).ok()?;
    Some(d.timestamp_millis() as f64 / 1000.0)
}

fn fill_in(transcript: &Path, mut cut: Vec<&mut Value>) {
    if cut.is_empty() {
        return;
    }
    let Ok(f) = fs::File::open(transcript.with_file_name(WHOLE)) else { return };
    for line in BufReader::new(f).split(b'\n').map_while(Result::ok) {
        let Ok(whole) = serde_json::from_slice::<Value>(&line) else { continue };
        let same = |e: &&mut Value| ["step_index", "created_at", "type", "status"].iter().all(|k| e.get(k) == whole.get(k));
        let Some(i) = cut.iter().position(same) else { continue };
        let e = cut.remove(i);
        for k in ["content", "tool_calls"] {
            if let Some(v) = whole.get(k) {
                e[k] = v.clone();
            }
        }
        if cut.is_empty() {
            return;
        }
    }
}

fn is_cut(e: &Value) -> bool {
    e.to_string().contains(CUT)
}

fn request(content: &str) -> &str {
    let Some(i) = content.find("<USER_REQUEST>") else { return content };
    let rest = &content[i + "<USER_REQUEST>".len()..];
    let end = rest.rfind("</USER_REQUEST>").or_else(|| rest.find("<ADDITIONAL_METADATA>")).unwrap_or(rest.len());
    &rest[..end]
}

// The app notes the images sent with a prompt after its words, and newer versions list them as `media`.
fn has_image(e: &Value, content: &str) -> bool {
    let noted = content.rfind("</USER_REQUEST>").is_some_and(|i| {
        content[i..].split("The user has uploaded ").skip(1).any(|rest| rest.trim_start_matches(|c: char| c.is_ascii_digit()).starts_with(" image"))
    });
    let media = e.get("media").and_then(Value::as_array).into_iter().flatten();
    noted || media.filter_map(|m| m.get("mime_type")?.as_str()).any(|t| t.starts_with("image/"))
}

// A voice handoff is written by the app's voice agent. It quotes the conversation as `[time] user: "words"` (what the
// person said, the same lines the app saves in voice_chats/<conversation>.json) and `[time] talker: "words"` (the voice
// agent). Only the person's lines count. A line that doesn't parse, like one cut by the transcript, adds nothing.
fn spoken_words(req: &str) -> Option<usize> {
    let req = req.trim_start();
    if !["<talker_agent_context>", "<voice_instructions>"].iter().any(|tag| req.starts_with(tag)) {
        return None;
    }
    let said = |line: &str| -> Option<usize> {
        let (stamp, rest) = line.strip_prefix('[')?.split_once("] ")?;
        chrono::DateTime::parse_from_rfc3339(stamp).ok()?;
        Some(words(rest.strip_prefix("user: \"")?.strip_suffix('"')?))
    };
    Some(req.lines().filter_map(|l| said(l.trim_end())).sum())
}

// "The user changed setting `Model Selection` from A to B. ..." The person's own words come first and may quote anything.
pub(crate) fn selected_model(content: &str) -> Option<String> {
    const SAID: &str = "changed setting `Model Selection` from ";
    let after = content.rfind("</USER_REQUEST>").map_or(content, |i| &content[i..]);
    let rest = &after[after.find(SAID)? + SAID.len()..];
    let rest = &rest[rest.find(" to ")? + 4..];
    let end = [rest.find(". "), rest.find('\n')].into_iter().flatten().min().unwrap_or(rest.len());
    let m = rest[..end].trim().trim_end_matches('.');
    (!m.is_empty()).then(|| m.to_string())
}

struct Summary {
    workspace: Option<PathBuf>,
    parent: bool,
}

fn summary(root: &Path, id: &str) -> Option<Summary> {
    let db = root.join("conversation_summaries.db");
    if !db.is_file() {
        return None;
    }
    let c = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    c.busy_timeout(Duration::from_millis(500)).ok()?;
    let (uris, parent): (Option<String>, Option<String>) = c
        .query_row(
            "SELECT workspace_uris, parent_conversation_id FROM conversation_summaries WHERE conversation_id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()?;
    let uris: Vec<String> = uris.and_then(|u| serde_json::from_str(&u).ok()).unwrap_or_default();
    Some(Summary {
        workspace: uris.iter().find_map(|u| uri_path(u)),
        parent: parent.is_some_and(|p| !p.is_empty()),
    })
}

// The app shortens long titles to 25 characters. Only a complete title can identify the open project.
pub fn desktop_folder(title: &str) -> Option<PathBuf> {
    titled_folder(&dirs::home_dir()?.join(".gemini/antigravity"), title)
}

fn titled_folder(root: &Path, title: &str) -> Option<PathBuf> {
    let body = title.strip_suffix(" - Antigravity")?;
    let db = root.join("conversation_summaries.db");
    let c = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    c.busy_timeout(Duration::ZERO).ok()?;
    // Either part may contain " - ", and a title can repeat in other projects. Only one local folder may complete the title.
    let mut stmt = c.prepare(
        "SELECT DISTINCT title, workspace_uris FROM conversation_summaries
         WHERE title <> '' AND substr(?1, 1, length(title) + 3) = title || ' - '"
    ).ok()?;
    let mut rows = stmt.query([body]).ok()?;
    let mut found: Option<PathBuf> = None;
    while let Some(row) = rows.next().ok()? {
        let topic: String = row.get(0).ok()?;
        let uris: String = row.get(1).ok()?;
        let name = body.strip_prefix(&topic)?.strip_prefix(" - ")?;
        let uris: Vec<String> = serde_json::from_str(&uris).ok()?;
        if !uris.iter().any(|u| uri_path(u).is_none_or(|p| p.file_name().is_some_and(|n| n == name))) {
            continue;
        }
        let [uri] = uris.as_slice() else { return None };
        if !uri.starts_with("file:///") || uri.starts_with("file:////") {
            return None;
        }
        let folder = uri_path(uri)?;
        if found.as_ref().is_some_and(|f| *f != folder) {
            return None;
        }
        found = Some(folder);
    }
    found
}

fn spawned(root: &Path, id: &str) -> bool {
    let name = format!("{id}.json");
    fs::read_dir(root.join("brain"))
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| e.path().join(".system_generated/subagents").join(&name).is_file())
}

fn workspace_from_cache(root: &Path, id: &str) -> Option<PathBuf> {
    let text = fs::read_to_string(root.join("cache/last_conversations.json")).ok()?;
    let map: Map<String, Value> = serde_json::from_str(&text).ok()?;
    map.iter().find(|(_, v)| v.as_str() == Some(id)).and_then(|(k, _)| uri_path(k))
}

fn last_lines(path: &Path) -> Option<String> {
    let mut f = fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(HISTORY_TAIL))).ok()?;
    let mut buf = Vec::new();
    f.take(HISTORY_TAIL).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8(buf).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
}

fn history(root: &Path) -> Option<Vec<Value>> {
    Some(last_lines(&root.join("history.jsonl"))?.lines().filter_map(|l| serde_json::from_str(l).ok()).collect())
}

fn desktop_log() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    let dir = dirs::home_dir()?.join("Library/Logs/Antigravity");
    #[cfg(not(target_os = "macos"))]
    let dir = dirs::config_dir()?.join("Antigravity/logs");
    Some(dir.join("language_server.log"))
}

// The IDE can share the app's transcript folder. The app's own log names the sending window
// for each prompt, with a local clock and a conversation id. Neither the line nor the window id is saved.
// Each line vouches for one prompt, `used` holding its time and that prompt's second.
fn from_desktop(log: &Path, id: &str, ts: f64, used: &mut BTreeMap<String, i64>) -> bool {
    let Some(lines) = last_lines(log) else { return false };
    let Some(at) = chrono::DateTime::from_timestamp(ts as i64, 0) else { return false };
    let stamp = |t: chrono::DateTime<chrono::Utc>| t.with_timezone(&chrono::Local).format("I%m%d %H:%M:%S").to_string();
    let second = stamp(at);
    let suffix = format!("\" for root_conversation_id=\"{id}\"");
    let by = ts as i64;
    let mut near = None;
    for line in lines.lines().rev() {
        let Some(line) = line.strip_suffix(&suffix) else { continue };
        let line = line.strip_prefix("ERROR: logging before google.Init: ").unwrap_or(line);
        let Some((prefix, window)) = line.split_once("] Recorded user message sender window \"") else { continue };
        if !prefix.contains(" agentbrowser.go:") || window.is_empty() || window.contains('"') {
            continue;
        }
        let Some((time, rest)) = prefix.split_once('.') else { continue };
        let Some((micros, _)) = rest.split_once(' ') else { continue };
        if micros.len() != 6 || !micros.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let sent = format!("{time}.{micros}");
        if used.get(&sent).is_some_and(|&other| other != by) {
            continue;
        }
        if time == second {
            used.insert(sent, by);
            return true;
        }
        // The transcript drops fractional seconds. Allow 100 ms for the two writes to straddle a second.
        if (micros >= "900000" && at.checked_sub_signed(chrono::Duration::seconds(1)).is_some_and(|t| time == stamp(t)))
            || (micros < "100000" && at.checked_add_signed(chrono::Duration::seconds(1)).is_some_and(|t| time == stamp(t)))
        {
            near.get_or_insert(sent);
        }
    }
    near.map(|sent| used.insert(sent, by)).is_some()
}

fn workspace_from_history(root: &Path, id: &str) -> Option<PathBuf> {
    history(root)?.iter().rev().find_map(|row| {
        if row.get("conversationId").and_then(Value::as_str) != Some(id) {
            return None;
        }
        row.get("workspace").and_then(Value::as_str).and_then(uri_path)
    })
}

// The folder a conversation was opened in, from the same three places `Conv::refresh` looks.
pub(crate) fn workspace(root: &Path, id: &str) -> Option<PathBuf> {
    summary(root, id).and_then(|s| s.workspace).or_else(|| workspace_from_cache(root, id)).or_else(|| workspace_from_history(root, id))
}

// The transcript cuts the middle out of a long prompt and drops a byte order mark the history keeps.
fn same_text(req: &str, line: &str) -> bool {
    let clean = |s: &str| s.replace('\u{feff}', " ").split_whitespace().collect::<Vec<_>>().join(" ");
    let line = clean(line);
    clean(req) == line || req.split_once(&format!("\n{CUT}")).is_some_and(|(head, _)| !head.trim().is_empty() && line.starts_with(&clean(head)))
}

// `agy -p` runs never reach the CLI's prompt history; prompts typed into the TUI land there within a second or two. One
// typed while the agent works waits in agy's queue, so its line can be much older than the transcript's. Such a line has
// to name the conversation and have the same text, and be newer than the first one that vouched there.
// Each line vouches for one prompt. One that names no conversation began a new one, and `firsts` has those already used,
// with whether the text was the same. Returns when the line was written, in milliseconds.
fn typed(c: &Conv, ts: f64, req: &str, firsts: &mut HashMap<i64, bool>) -> Option<i64> {
    let mut best: Option<((bool, bool), i64, bool)> = None;
    for row in history(&c.root)? {
        let Some(at) = row.get("timestamp").and_then(Value::as_f64) else { continue };
        let named = row.get("conversationId").and_then(Value::as_str);
        let (ms, late) = (at as i64, ts - at / 1000.0);
        let near = late.abs() <= HISTORY_SLACK;
        let queued = late > 0.0 && named.is_some() && c.vouched.first().is_some_and(|first| ms > *first);
        if named.is_some_and(|id| id != c.id) || c.vouched.contains(&ms) || !(near || queued) {
            continue;
        }
        let same = same_text(req, row.get("display").and_then(Value::as_str).unwrap_or(""));
        let used = named.is_none() && firsts.get(&ms).is_some_and(|exact| *exact || !same);
        let rank = (same, near);
        if !used && (same || near) && best.is_none_or(|(r, ..)| rank > r) {
            best = Some((rank, ms, named.is_none()));
        }
    }
    let ((same, _), ms, first) = best?;
    if first {
        firsts.insert(ms, same);
    }
    Some(ms)
}

fn newest_log(root: &Path, prefix: &str) -> Option<PathBuf> {
    fs::read_dir(root.join("log"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(prefix)))
        .max()
}

// Each run logs "Language server version: X" near its top to cli.log (a link to its newest run's log). The apps run agy
// too since 2.x; before that the app logged to language_server.log in its settings folder. T3 Code's runs each log to
// log/acp-server-<started>.log. That is the version running when the prompt is read, the prompt's own unless it waited
// in the transcript for kairosd to start.
fn version(root: &Path) -> Option<String> {
    const MARK: &str = "Language server version: ";
    let mut logs = vec![root.join("cli.log")];
    match root.file_name()?.to_str()? {
        "antigravity-cli" => logs.extend(newest_log(root, "cli-")),
        "antigravity" => logs.extend(desktop_log()),
        "antigravity-acp" => logs.extend(newest_log(root, "acp-server-")),
        _ => return None,
    }
    logs.into_iter().find_map(|log| {
        let mut head = Vec::new();
        fs::File::open(log).ok()?.take(4096).read_to_end(&mut head).ok()?;
        let text = String::from_utf8_lossy(&head);
        text[text.find(MARK)? + MARK.len()..].split_whitespace().next().map(str::to_string)
    })
}

#[derive(Default)]
struct Conv {
    known: bool,
    root: PathBuf,
    id: String,
    sub: bool,
    cwd: Option<PathBuf>,
    model: Option<String>,
    armed: bool,
    open: bool,
    last_ts: f64,
    reply_words: usize,
    written: Written,
    tools: usize,
    files: BTreeSet<String>,
    turn_model: Option<String>,
    pending: Vec<Value>,
    // When the lines a kairosd before this one held were read, by where they are.
    seen: BTreeMap<u64, f64>,
    // From the latest planner response until the steps that answer it arrive: the files it asked to write, with the
    // lines a write adds when that's known, and its commands.
    writes: VecDeque<(String, Option<u32>)>,
    commands: VecDeque<String>,
    // Where that response is in the transcript. A command line is never saved, only where to read it again.
    asked_at: u64,
    t3_prompt: Option<f64>,
    // Subagents this turn started that haven't messaged back yet. The parent stops while they work and a message from
    // one wakes it, so the turn goes on until they all have.
    waiting: BTreeSet<String>,
    // The last turn came from a typed prompt. A background command or subagent can wake the agent after its reply, and
    // the steps it takes then belong to that turn, from the message that woke it.
    resumable: bool,
    woke: Option<f64>,
    // The history lines that vouched for its prompts, by when they were written.
    vouched: BTreeSet<i64>,
    // The desktop app's log lines that did.
    app_sends: BTreeMap<String, i64>,
    // When the newest step read was from. A transcript written again from its start has the older ones once more.
    read_to: f64,
}

impl Conv {
    fn kept(&self) -> bool {
        self.open || self.resumable || !self.pending.is_empty() || self.t3_prompt.is_some() || !self.vouched.is_empty() || !self.writes.is_empty() || !self.commands.is_empty()
    }

    fn save(&self) -> Value {
        let seen: BTreeMap<u64, f64> = self.pending.iter().filter_map(|e| Some((e.get(OFFSET)?.as_u64()?, e.get(SEEN)?.as_f64()?))).collect();
        json!({
            "seen": seen,
            "cwd": self.cwd.as_ref().map(|c| c.to_string_lossy()), "armed": self.armed, "open": self.open, "last_ts": self.last_ts,
            "reply_words": self.reply_words, "written": self.written, "tools": self.tools, "files": self.files, "turn_model": self.turn_model,
            "writes": self.writes, "waiting": self.waiting, "t3_prompt": self.t3_prompt, "resumable": self.resumable, "woke": self.woke,
            "vouched": self.vouched, "app_sends": self.app_sends, "read_to": self.read_to, "commands": self.commands.len(), "asked_at": self.asked_at,
        })
    }

    // Not `known` yet: init() runs when its next line arrives and fills in the id and root.
    fn load(path: &Path, v: &Value) -> Conv {
        let strings = |k: &str| -> Vec<String> {
            v.get(k).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
        };
        let asked_at = v.get("asked_at").and_then(Value::as_u64).unwrap_or(0);
        let left = v.get("commands").and_then(Value::as_u64).unwrap_or(0) as usize;
        let mut asked = if left > 0 { tail::line_at(path, asked_at) } else { None };
        fill_in(path, asked.iter_mut().filter(|e| is_cut(e)).collect());
        let mut commands: VecDeque<String> = asked.iter().flat_map(tool_calls).filter_map(command_line).collect();
        commands.drain(..commands.len().saturating_sub(left));
        Conv {
            commands,
            asked_at,
            seen: v.get("seen").and_then(|s| serde_json::from_value(s.clone()).ok()).unwrap_or_default(),
            read_to: v.get("read_to").and_then(Value::as_f64).unwrap_or(0.0),
            cwd: v.get("cwd").and_then(Value::as_str).map(PathBuf::from),
            armed: v.get("armed").and_then(Value::as_bool).unwrap_or(false),
            open: v.get("open").and_then(Value::as_bool).unwrap_or(false),
            last_ts: v.get("last_ts").and_then(Value::as_f64).unwrap_or(0.0),
            reply_words: v.get("reply_words").and_then(Value::as_u64).unwrap_or(0) as usize,
            written: v.get("written").and_then(|w| serde_json::from_value(w.clone()).ok()).unwrap_or_default(),
            tools: v.get("tools").and_then(Value::as_u64).unwrap_or(0) as usize,
            files: strings("files").into_iter().collect(),
            turn_model: v.get("turn_model").and_then(Value::as_str).map(str::to_string),
            writes: v
                .get("writes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|w| Some((w.get(0)?.as_str()?.to_string(), w.get(1).and_then(Value::as_u64).map(|n| n as u32))))
                .collect(),
            waiting: strings("waiting").into_iter().collect(),
            t3_prompt: v.get("t3_prompt").and_then(Value::as_f64),
            resumable: v.get("resumable").and_then(Value::as_bool).unwrap_or(false),
            woke: v.get("woke").and_then(Value::as_f64),
            vouched: v.get("vouched").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_i64).collect(),
            app_sends: v.get("app_sends").and_then(|a| serde_json::from_value(a.clone()).ok()).unwrap_or_default(),
            ..Conv::default()
        }
    }

    fn init(&mut self, path: &Path, wsl: bool) {
        self.known = true;
        let mut up = path.ancestors();
        self.id = up.nth(3).and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        self.root = up.nth(1).map(Path::to_path_buf).unwrap_or_default();
        self.refresh(wsl);
    }

    // Subagents are their own conversations whose first USER_INPUT is the parent's delegated task.
    // The markers can appear a moment after the transcript, so look again before every prompt.
    fn refresh(&mut self, wsl: bool) {
        if self.root.as_os_str().is_empty() || self.sub {
            return;
        }
        let s = if wsl { None } else { summary(&self.root, &self.id) };
        self.sub = s.as_ref().is_some_and(|s| s.parent) || spawned(&self.root, &self.id);
        if self.cwd.is_none() {
            self.cwd = s
                .and_then(|s| s.workspace)
                .or_else(|| workspace_from_cache(&self.root, &self.id))
                .or_else(|| workspace_from_history(&self.root, &self.id));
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
                session: self.id.clone(),
                reply_words: self.reply_words,
                tools: self.tools,
                files_changed: self.files.len(),
                model: self.turn_model.clone().or_else(|| self.model.clone()),
                wrote: self.written.list(ts, self.reply_words),
            },
        });
    }

    // Projects for conversations no index knows: the first working directory or absolute path a tool names.
    fn guess_cwd(&mut self, call: &Value, wsl: bool) {
        if self.cwd.is_some() {
            return;
        }
        let arg = |k: &str| arg(call, k).as_deref().and_then(uri_path);
        let found = arg("Cwd").or_else(|| arg("DirectoryPath")).or_else(|| {
            ["TargetFile", "AbsolutePath", "Path"].iter().find_map(|k| arg(k)).and_then(|p| p.parent().map(Path::to_path_buf))
        });
        let absolute = |p: &Path| if wsl { p.to_str().is_some_and(|s| s.starts_with('/')) } else { p.is_absolute() };
        if let Some(p) = found.filter(|p| absolute(p) && !p.components().any(|c| c.as_os_str() == ".gemini" || c.as_os_str() == "antigravity-acp")) {
            self.cwd = Some(p);
        }
    }
}

const DIFF_FOR: &str = "The following changes were made by the ";

// A tool call's argument. The 2.x app and the 1.5 CLI write each one as JSON, so a string arrives quoted.
fn arg(call: &Value, k: &str) -> Option<String> {
    let v = call.get("args")?.get(k)?;
    let Some(raw) = v.as_str() else { return Some(v.to_string()) };
    Some(if raw.starts_with('"') { serde_json::from_str(raw).unwrap_or_else(|_| raw.to_string()) } else { raw.to_string() })
}

fn tool_calls(e: &Value) -> impl Iterator<Item = &Value> {
    e.get("tool_calls").and_then(Value::as_array).into_iter().flatten()
}

fn command_line(call: &Value) -> Option<String> {
    if call.get("name").and_then(Value::as_str) != Some("run_command") {
        return None;
    }
    let line = arg(call, "CommandLine").unwrap_or_default();
    Some(match arg(call, "Cwd") {
        Some(dir) => format!("cd {} && {line}", work::shell_join([dir.as_str()])),
        None => line,
    })
}

// "Made 1 replacement in /w/p/a.rs starting at line 4 (+4/-0 lines)."
fn replaced(line: &str) -> Option<(&str, (u32, u32))> {
    let rest = line.strip_prefix("Made ")?;
    let (_, rest) = rest.split_once(" in ")?;
    let (path, rest) = rest.rsplit_once(" starting at line ")?;
    let (_, counts) = rest.split_once("(+")?;
    let (added, rest) = counts.split_once("/-")?;
    let (removed, _) = rest.split_once(" lines)")?;
    Some((path, (added.parse().ok()?, removed.parse().ok()?)))
}

// A step that edits a file shows the diff; a new file's content, and every command line, only appear in the planner response
// before the step. The 2.x app and the 1.5 CLI answer every tool with a GENERIC step: an edit says where and how many lines,
// a write and a command only that they happened, in the order they were asked for.
fn agent_work(c: &mut Conv, e: &Value, ts: f64, out: &mut Vec<Found>) {
    let content = e.get("content").and_then(Value::as_str).unwrap_or("");
    match e.get("type").and_then(Value::as_str) {
        Some("PLANNER_RESPONSE") => {
            c.writes.clear();
            c.commands = tool_calls(e).filter_map(command_line).collect();
            c.asked_at = e.get(OFFSET).and_then(Value::as_u64).unwrap_or(0);
            for call in tool_calls(e) {
                let arg = |k: &str| arg(call, k);
                let set = |k: &str| arg(k).is_some_and(|v| v == "true");
                let write = |file: Option<String>, body: Option<String>, lines: &dyn Fn(u32) -> Option<u32>| {
                    let file = file.as_deref().and_then(uri_path)?;
                    Some((file.to_string_lossy().into_owned(), lines(work::line_count(&body?))))
                };
                let pending = match call.get("name").and_then(Value::as_str) {
                    // The IDE's write_to_file overwrites unless told not to, the newer write_file only when told to.
                    Some("write_to_file") => {
                        let overwrite = arg("Overwrite").is_none_or(|o| o != "false");
                        write(arg("TargetFile"), arg("CodeContent"), &|n| (!overwrite).then_some(n))
                    }
                    Some("write_file") => {
                        let overwrite = set("Overwrite");
                        write(arg("Path"), arg("Content"), &|n| (!overwrite).then_some(n))
                    }
                    _ => None,
                };
                c.writes.extend(pending);
            }
        }
        Some("CODE_ACTION") => {
            let mut lines = content.lines();
            while let Some(l) = lines.next() {
                if let Some(rest) = l.strip_prefix(DIFF_FOR) {
                    let Some((_, path)) = rest.split_once(" tool to: ") else { return };
                    let diff: Vec<&str> = lines.by_ref().skip_while(|l| !l.contains("[diff_block_start]")).skip(1).take_while(|l| !l.contains("[diff_block_end]")).collect();
                    work::edit(ts, c.cwd.as_deref(), &c.id, path.trim(), work::hunk_counts(diff.into_iter().skip_while(|l| !l.starts_with("@@"))), out);
                    return;
                }
                if let Some(rest) = l.strip_prefix("Created file ") {
                    created(c, rest, ts, out);
                    return;
                }
            }
        }
        Some("RUN_COMMAND") => {
            if let Some(cmd) = c.commands.pop_front().filter(|cmd| cmd.contains("commit")) {
                let succeeded = content.lines().any(|l| l.trim() == "The command completed successfully.");
                work::commits(ts, c.cwd.as_deref(), &c.id, &cmd, content, succeeded, out);
            }
        }
        Some("GENERIC") => {
            let Some(first) = content.lines().find(|l| !l.starts_with("Created At: ") && !l.starts_with("Completed At: ")) else { return };
            // "subagent:" or "subagents:", and agy 2.x pads the JSON with two spaces after each colon.
            if first.starts_with("Created the following subagent") {
                for rest in content.split("\"conversationId\":").skip(1) {
                    if let Some(id) = rest.trim_start().strip_prefix('"').and_then(|r| r.split('"').next()) {
                        c.waiting.insert(id.to_string());
                    }
                }
            } else if let Some((path, counts)) = replaced(first) {
                work::edit(ts, c.cwd.as_deref(), &c.id, path, counts, out);
            } else if let Some(rest) = first.strip_prefix("Created file") {
                created(c, rest.trim(), ts, out);
            } else if first.starts_with("Command exited with code") {
                if let Some(cmd) = c.commands.pop_front().filter(|cmd| cmd.contains("commit")) {
                    work::commits(ts, c.cwd.as_deref(), &c.id, &cmd, content, first.starts_with("Command exited with code 0."), out);
                }
            }
        }
        _ => {}
    }
}

// A write is done: "Created file file:///w/p/a.rs" names it, a bare "Created file." is the next one asked for.
fn created(c: &mut Conv, rest: &str, ts: f64, out: &mut Vec<Found>) {
    let rest = rest.trim().trim_end_matches('.');
    let at = if rest.is_empty() {
        (!c.writes.is_empty()).then_some(0)
    } else {
        let named = rest.split_whitespace().next().and_then(uri_path).map(|p| p.to_string_lossy().into_owned());
        named.and_then(|path| c.writes.iter().position(|w| w.0 == path))
    };
    match at.and_then(|i| c.writes.remove(i)) {
        Some((path, Some(n))) => work::edit(ts, c.cwd.as_deref(), &c.id, &path, (n, 0), out),
        // What an overwrite replaced is unknown, so no lines, but the save of this file was still the agent's.
        Some((path, None)) => {
            let kind = Kind::AgentEdit { session: c.id.clone(), path, added: 0, removed: 0 };
            out.push(Found { ts, cwd: c.cwd.clone(), kind });
        }
        None => {}
    }
}

// "The subagent <role> subagent (<type>) with id \"<id>\" encountered an error and has either stopped or failed to start
// execution: <why>"
fn failed_subagent(message: &str) -> Option<&str> {
    let (_, rest) = message.split_once(" content=The subagent ")?;
    let (id, rest) = rest.split_once(" with id \"")?.1.split_once('"')?;
    rest.starts_with(" encountered an error and has either stopped").then_some(id)
}

fn feed(c: &mut Conv, e: &Value, t3: Option<&mut T3Code>, wsl: bool, firsts: &mut HashMap<i64, bool>, out: &mut Vec<Found>) {
    let Some(created) = ts(e) else { return };
    let source = e.get("source").and_then(Value::as_str).unwrap_or("");
    let ty = e.get("type").and_then(Value::as_str).unwrap_or("");
    // A model step is stamped with when it began, but its line is written once the model is done with it, which for a
    // long answer is much later. When the reader saw the line arrive, that is closer to when the reply was done.
    let seen = (source == "MODEL" && ty == "PLANNER_RESPONSE").then(|| e.get(SEEN).and_then(Value::as_f64)).flatten();
    let ts = seen.map_or(created, |s| s.max(created));
    let done = e.get("status").and_then(Value::as_str) == Some("DONE");
    if source == "MODEL" && done {
        agent_work(c, e, ts, out);
    }
    if source == "USER_EXPLICIT" && ty == "USER_INPUT" {
        if !done {
            return;
        }
        c.refresh(wsl);
        let last = c.last_ts;
        c.close(last.min(ts), out);
        c.waiting.clear();
        c.resumable = false;
        c.woke = None;
        let content = e.get("content").and_then(Value::as_str).unwrap_or("");
        if let Some(m) = selected_model(content) {
            c.model = Some(m);
        }
        if c.sub {
            return;
        }
        let desktop = t3.is_none() && !wsl && c.root.ends_with("antigravity") && desktop_log().is_some_and(|p| from_desktop(&p, &c.id, ts, &mut c.app_sends));
        let mut req = request(content);
        let mut sent = None;
        if !desktop && c.root.join("history.jsonl").is_file() {
            let Some(ms) = typed(c, ts, req, firsts) else { return };
            c.vouched.insert(ms);
            sent = Some(ms as f64 / 1000.0).filter(|at| *at < ts - HISTORY_SLACK);
        }
        if let Some(t3) = t3 {
            req = t3code::unwrap_prompt(req);
            if t3code::woke_thread(req) {
                return;
            }
            let before = c.t3_prompt.replace(ts);
            // Steps are stamped to the second, T3 Code's messages to the millisecond.
            if t3.typed(&c.id, before.map(|b| b + 1.0), ts + 1.0) == Some(false) {
                return;
            }
        }
        let voice = spoken_words(req);
        let ((words, pasted), shape) = match voice {
            Some(spoken) => ((spoken, false), None),
            None => (prompt_stats(req), Some(prompt_shape(req))),
        };
        // T3 Code sends a sentence of its own with a file and no words.
        if words == 0 && voice.is_none() && !has_image(e, content) && strip_reminders(req).trim().is_empty() {
            return;
        }
        c.armed = true;
        c.open = true;
        c.resumable = true;
        c.last_ts = ts;
        c.reply_words = 0;
        c.written.clear();
        c.tools = 0;
        c.files.clear();
        c.turn_model = None;
        out.push(Found {
            ts,
            cwd: c.cwd.clone(),
            kind: Kind::Prompt {
                words, pasted, model: c.model.clone(), session: c.id.clone(), shape, version: version(&c.root),
                via: desktop.then_some(App::AntigravityApp), permissions: None, text_hash: prompt_hash(&c.id, req), sent,
                sent_from: None,
            },
        });
        return;
    }
    if source == "SYSTEM" && ty == "SYSTEM_MESSAGE" {
        let content = e.get("content").and_then(Value::as_str).unwrap_or("");
        for message in content.split("[Message] ").skip(1) {
            let Some(sender) = message.split_once(" sender=").and_then(|(_, rest)| rest.split_whitespace().next()) else { continue };
            // A subagent that answered without send_message is reported by agy itself.
            if sender == "system" {
                if let Some((id, _)) = message.split_once(" content=Subagent ").and_then(|(_, s)| s.split_once(" has gone idle.")) {
                    c.waiting.remove(id);
                }
                if let Some(id) = failed_subagent(message) {
                    c.waiting.remove(id);
                }
                if message.contains(" content=[Notice] All your subagents and background tasks have been stopped") {
                    c.waiting.clear();
                }
            } else {
                c.waiting.remove(sender);
            }
            if !c.open && c.resumable {
                c.woke = Some(ts);
            }
        }
        return;
    }
    if source != "MODEL" {
        return;
    }
    if !c.open {
        let Some(at) = c.woke.take() else { return };
        // The agent answers a wake-up within seconds, so a step long after one it never answered wasn't woken by it.
        let at = if created - at > STALE_WAKE { created } else { at };
        c.open = true;
        c.reply_words = 0;
        c.written.clear();
        c.tools = 0;
        c.files.clear();
        c.turn_model = None;
        out.push(Found { ts: at, cwd: c.cwd.clone(), kind: Kind::AgentStart { session: c.id.clone() } });
    }
    c.last_ts = ts;
    if ty != "PLANNER_RESPONSE" {
        return;
    }
    if let Some(m) = e.get("model").and_then(Value::as_str).filter(|m| !m.is_empty()) {
        c.turn_model = Some(m.to_string());
    }
    let n = e.get("content").and_then(Value::as_str).map_or(0, words);
    c.reply_words += n;
    c.written.add(ts, n);
    let calls: Vec<&Value> = tool_calls(e).collect();
    let mut finished = calls.is_empty();
    for call in calls {
        let name = call.get("name").and_then(Value::as_str).unwrap_or("");
        c.guess_cwd(call, wsl);
        if name == "finish" {
            finished = true;
        }
        if PSEUDO_TOOLS.contains(&name) {
            continue;
        }
        if c.armed {
            c.armed = false;
            out.push(Found { ts, cwd: c.cwd.clone(), kind: Kind::AgentStart { session: c.id.clone() } });
        }
        c.tools += 1;
        let key = match name {
            "write_to_file" | "replace_file_content" | "multi_replace_file_content" => "TargetFile",
            "edit_file" | "write_file" => "Path",
            _ => continue,
        };
        if let Some(p) = arg(call, key) {
            c.files.insert(p);
        }
    }
    if finished && done && c.waiting.is_empty() {
        c.close(ts, out);
    }
}

pub struct Antigravity {
    tail: Tail,
    convs: HashMap<PathBuf, Conv>,
    models: HashMap<PathBuf, String>,
    firsts: HashMap<i64, bool>,
    watching: bool,
    t3: Option<T3Code>,
    wsl: bool,
    cut: Option<f64>,
    cuts: Cuts,
    /// How many milliseconds the clock the transcripts go by is ahead of this device's.
    ahead: Arc<AtomicI64>,
}

impl Antigravity {
    pub fn new(roots: Vec<PathBuf>) -> Antigravity {
        Antigravity::on_remote(roots, Arc::default())
    }

    pub fn in_wsl(roots: Vec<PathBuf>) -> Antigravity {
        Antigravity { wsl: true, ..Antigravity::new(roots) }
    }

    pub fn on_remote(roots: Vec<PathBuf>, ahead: Arc<AtomicI64>) -> Antigravity {
        Antigravity { tail: Tail::with(roots, list, wants).telling(), convs: HashMap::new(), models: HashMap::new(), firsts: HashMap::new(), watching: false, t3: None, wsl: false, cut: None, cuts: Cuts::default(), ahead }
    }

    /// Antigravity run by T3 Code, whose store says which prompts a person typed.
    pub fn t3code(roots: Vec<PathBuf>, dbs: Vec<PathBuf>) -> Antigravity {
        let tail = Tail::with(roots, t3code::list_antigravity, t3code::wants_antigravity).telling();
        Antigravity { tail, convs: HashMap::new(), models: HashMap::new(), firsts: HashMap::new(), watching: false, t3: Some(T3Code::new(dbs)), wsl: false, cut: None, cuts: Cuts::default(), ahead: Arc::default() }
    }

    fn poll_at(&mut self, now: f64) -> Vec<Found> {
        let convs = &mut self.convs;
        // Lines from the first poll were written any time while kairosd was not running.
        let seen = self.watching.then_some(now);
        let cuts = &mut self.cuts;
        self.tail.poll_lines_at(|path, line, at, part| {
            if let Ok(mut e) = serde_json::from_str::<Value>(line) {
                let c = convs.entry(path.to_path_buf()).or_default();
                if cuts.begins(path, part) {
                    // A step still held is read again with the rest.
                    c.pending.clear();
                    cuts.set(path, if let (Part::Again(polled), true) = (part, c.read_to == 0.0) { polled } else { c.read_to });
                }
                if ts(&e).is_some_and(|t| cuts.old(path, t)) {
                    return;
                }
                if let Some(o) = e.as_object_mut() {
                    if let Some(seen) = c.seen.remove(&at).or(seen) {
                        o.insert(SEEN.to_string(), json!(seen));
                    }
                    o.insert(OFFSET.to_string(), json!(at));
                }
                c.pending.push(e);
            }
        });
        self.cuts.polled();
        // The last line of a transcript was written when the file was.
        if !self.watching {
            for (path, c) in convs.iter_mut() {
                if let (Some(e), Some(at)) = (c.pending.last_mut().filter(|e| e.get(SEEN).is_none()), self.tail.ended(path).filter(|at| *at <= now)) {
                    e[SEEN] = json!(at);
                }
            }
        }
        self.watching = true;
        let ready = now - SETTLE;
        let mut out = Vec::new();
        let t3 = &mut self.t3;
        let wsl = self.wsl;
        for (path, c) in self.convs.iter_mut().filter(|(_, c)| !c.pending.is_empty()) {
            if !c.known {
                c.model = self.models.get(path).cloned();
                c.init(path, wsl);
            }
            c.pending.sort_by_key(|e| e.get("step_index").and_then(Value::as_i64).unwrap_or(i64::MAX));
            // Several lines read at once can't have been done after the step that follows them began.
            for i in 1..c.pending.len() {
                if let (Some(next), Some(seen)) = (ts(&c.pending[i]), c.pending[i - 1].get(SEEN).and_then(Value::as_f64)) {
                    c.pending[i - 1][SEEN] = json!(seen.min(next));
                }
            }
            let mut n = c.pending.iter().position(|e| ts(e).is_some_and(|t| t > ready)).unwrap_or(c.pending.len());
            // Steps aren't always written in order, and a restart reads again from the first held line in the file, so
            // nothing written after it is read yet.
            let offset = |e: &Value| e.get(OFFSET).and_then(Value::as_u64);
            while let Some(held) = c.pending[n..].iter().filter_map(offset).min() {
                let Some(later) = c.pending[..n].iter().position(|e| offset(e).is_some_and(|at| at > held)) else { break };
                n = later;
            }
            let mut steps: Vec<Value> = c.pending.drain(..n).collect();
            fill_in(path, steps.iter_mut().filter(|e| is_cut(e)).collect());
            for e in &steps {
                c.read_to = ts(e).map_or(c.read_to, |t| t.max(c.read_to));
                feed(c, e, t3.as_mut(), wsl, &mut self.firsts, &mut out);
            }
            if let Some(m) = &c.model {
                self.models.insert(path.clone(), m.clone());
            }
        }
        if self.tail.walked() {
            self.convs.retain(|p, _| p.exists());
            self.models.retain(|p, _| p.exists());
        }
        if let Some(t) = self.cut {
            out.retain(|f| f.ts > t);
        }
        out.sort_by(|a, b| a.ts.total_cmp(&b.ts));
        out
    }
}

impl Source for Antigravity {
    fn health(&mut self) -> super::Health {
        self.tail.health()
    }

    fn name(&self) -> &'static str {
        if self.t3.is_some() {
            "t3code_antigravity"
        } else {
            "antigravity"
        }
    }

    fn harness(&self) -> &'static str {
        "antigravity"
    }

    fn poll(&mut self) -> Vec<Found> {
        self.poll_at(tail::now() + self.ahead.load(Ordering::Relaxed) as f64 / 1000.0)
    }

    fn state(&self) -> Value {
        let models: Map<String, Value> =
            self.models.iter().map(|(p, m)| (p.to_string_lossy().into_owned(), json!(m))).collect();
        let mut state = self.tail.state();
        let held = |c: &Conv| c.pending.iter().filter_map(|e| e.get(OFFSET).and_then(Value::as_u64)).min();
        tail::read_again_from(&mut state, self.convs.iter().filter_map(|(p, c)| Some((p.as_path(), held(c)?))));
        state["models"] = Value::Object(models);
        let convs: Map<String, Value> = self
            .convs
            .iter()
            .filter(|(_, c)| c.kept())
            .map(|(p, c)| (p.to_string_lossy().into_owned(), c.save()))
            .collect();
        state["convs"] = Value::Object(convs);
        state["firsts"] = json!(self.firsts);
        state
    }

    fn start_at(&mut self, t: f64) {
        self.tail.start_at(t);
        self.cut = Some(t);
    }

    fn restore(&mut self, state: &Value) {
        self.tail.restore(state);
        for (p, m) in state.get("models").and_then(Value::as_object).into_iter().flatten() {
            if let Some(m) = m.as_str() {
                self.models.insert(PathBuf::from(p), m.to_string());
            }
        }
        for (p, c) in state.get("convs").and_then(Value::as_object).into_iter().flatten() {
            let path = PathBuf::from(p);
            let conv = Conv::load(&path, c);
            self.convs.insert(path, conv);
        }
        self.firsts = state.get("firsts").and_then(|f| serde_json::from_value(f.clone()).ok()).unwrap_or_default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(lines: &[&str]) -> Vec<Found> {
        let mut c = Conv { id: "c1".into(), cwd: Some(PathBuf::from("/w/p")), ..Conv::default() };
        let mut out = Vec::new();
        for l in lines {
            feed(&mut c, &serde_json::from_str(l).unwrap(), None, false, &mut HashMap::new(), &mut out);
        }
        out
    }

    fn names(out: &[Found]) -> Vec<&'static str> {
        out.iter().map(|f| f.kind.name()).collect()
    }

    const USER: &str = r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-19T10:00:00Z","content":"<USER_REQUEST>\nplease fix the failing parser test now\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-11-19T12:00:00+02:00.\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nThe user changed setting `Model Selection` from Gemini 3.6 Flash to Gemini 3.8 Flash (High). Use it from now on.\n</USER_SETTINGS_CHANGE>"}"#;
    const SYS: &str = r#"{"step_index":1,"source":"SYSTEM","type":"EPHEMERAL_MESSAGE","status":"DONE","created_at":"2026-11-19T10:00:01Z","content":"background note"}"#;
    const PLAN: &str = r#"{"step_index":2,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-19T10:00:05Z","content":"Looking at it.","thinking":"lots of private thoughts here","tool_calls":[{"name":"view_file","args":{"AbsolutePath":"/w/p/a.rs"}},{"name":"replace_file_content","args":{"TargetFile":"/w/p/a.rs"}},{"name":"manage_task","args":{}}]}"#;
    const VIEW: &str = r#"{"step_index":3,"source":"MODEL","type":"VIEW_FILE","status":"DONE","created_at":"2026-11-19T10:00:06Z"}"#;
    const DONE: &str = r#"{"step_index":4,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-19T10:01:00Z","content":"Fixed it in a.rs.","model":"gemini-3.8-flash-high"}"#;

    #[test]
    fn a_turn_becomes_prompt_start_done() {
        let out = run(&[USER, SYS, PLAN, VIEW, DONE]);
        assert_eq!(names(&out), ["prompt", "agent_start", "reply_done"]);
        assert_eq!(out[0].cwd.as_deref(), Some(Path::new("/w/p")));
        match &out[0].kind {
            Kind::Prompt { words, pasted, model, session, shape, .. } => {
                assert_eq!((*words, *pasted, session.as_str()), (7, false, "c1"));
                assert_eq!(shape.as_ref().map(|s| (s.lines, s.sentences)), Some((1, 1)));
                assert_eq!(model.as_deref(), Some("Gemini 3.8 Flash (High)"));
            }
            k => panic!("{k:?}"),
        }
        assert_eq!(out[1].ts - out[0].ts, 5.0);
        match &out[2].kind {
            Kind::ReplyDone { reply_words, tools, files_changed, model, .. } => {
                assert_eq!((*reply_words, *tools, *files_changed), (7, 2, 1));
                assert_eq!(model.as_deref(), Some("gemini-3.8-flash-high"));
            }
            k => panic!("{k:?}"),
        }
        assert_eq!(out[2].ts - out[0].ts, 60.0);
    }

    #[test]
    fn finish_tool_ends_the_turn() {
        let fin = DONE.replace(r#""model":"gemini-3.8-flash-high""#, r#""tool_calls":[{"name":"finish","args":{}}]"#);
        let out = run(&[USER, PLAN, &fin]);
        assert_eq!(names(&out), ["prompt", "agent_start", "reply_done"]);
        assert!(matches!(&out[2].kind, Kind::ReplyDone { tools: 2, .. }));
    }

    #[test]
    fn prompt_typed_mid_turn_closes_the_running_turn() {
        let next = USER.replace(r#""step_index":0"#, r#""step_index":5"#).replace("10:00:00", "10:00:30");
        let out = run(&[USER, PLAN, VIEW, &next]);
        assert_eq!(names(&out), ["prompt", "agent_start", "reply_done", "prompt"]);
        assert_eq!(out[2].ts, out[0].ts + 6.0);
    }

    #[test]
    fn interrupted_and_running_steps_never_close_a_turn() {
        let running = DONE.replace(r#""status":"DONE""#, r#""status":"RUNNING""#);
        let out = run(&[USER, PLAN, &running]);
        assert_eq!(names(&out), ["prompt", "agent_start"]);
    }

    #[test]
    fn system_lines_and_bare_metadata_are_not_prompts() {
        let meta = r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-19T10:00:00Z","content":"<USER_REQUEST>\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nlocal time\n</ADDITIONAL_METADATA>"}"#;
        assert!(run(&[SYS, meta, PLAN, DONE]).is_empty());
    }

    #[test]
    fn an_image_sent_without_text_is_a_prompt_with_no_words() {
        let empty = USER.replace("please fix the failing parser test now", "");
        let noted = empty.replace(r"<ADDITIONAL_METADATA>\n", r"<ADDITIONAL_METADATA>\nThe user has uploaded 1 image(s):\n- /b/media__1.png\n");
        let listed = empty.replace(r#""content""#, r#""media":[{"mime_type":"image/png","uri":"file:///b/media__1.png"}],"content""#);
        for user in [noted, listed] {
            let out = run(&[&user, PLAN, DONE]);
            assert_eq!(names(&out), ["prompt", "agent_start", "reply_done"]);
            assert!(matches!(&out[0].kind, Kind::Prompt { words: 0, pasted: false, .. }));
        }
        assert!(run(&[&empty.replace(r#""content""#, r#""media":[{"mime_type":"audio/wav","uri":"x"}],"content""#), PLAN, DONE]).is_empty());
    }

    fn write(p: &Path, text: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    #[test]
    fn only_the_desktop_sender_for_this_prompt_names_the_app() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("language_server.log");
        let at = chrono::Local::now();
        let ts = at.timestamp() as f64;
        let line = format!(
            "{}.269468    1660 agentbrowser.go:817] Recorded user message sender window \"win\" for root_conversation_id=\"c1\"",
            at.format("I%m%d %H:%M:%S")
        );
        let named = |id: &str, ts: f64| from_desktop(&log, id, ts, &mut BTreeMap::new());
        assert!(!named("c1", ts));
        write(&log, &format!("ERROR: logging before google.Init: {line}\r\n"));
        assert!(named("c1", ts));
        assert!(!named("c2", ts));
        assert!(!named("c1", ts + 60.0));
        write(&log, &line.replace("\"win\"", "\"\""));
        assert!(!named("c1", ts));
        write(&log, &line);
        assert!(named("c1", ts));
        assert!(!named("c1", ts - 1.0));
        assert!(!named("c1", ts + 1.0));
        write(&log, &line.replace(".269468", ".999980"));
        assert!(named("c1", ts + 1.0));
        assert!(!named("c1", ts + 2.0));
        write(&log, &line.replace(".269468", ".000012"));
        assert!(named("c1", ts - 1.0));
        assert!(!named("c1", ts - 2.0));
        write(&log, &line.replace(".269468", ".invalid"));
        assert!(!named("c1", ts));

        // Sent from the app just before a second ended, then a prompt from the IDE a second later.
        write(&log, &line.replace(".269468", ".950000"));
        let mut used = BTreeMap::new();
        assert!(from_desktop(&log, "c1", ts, &mut used));
        assert!(!from_desktop(&log, "c1", ts + 1.0, &mut used), "that line already named its prompt");
        assert!(from_desktop(&log, "c1", ts, &mut used), "which keeps it when read again");
    }

    #[test]
    fn the_app_window_needs_a_complete_title_and_one_matching_local_folder() {
        let dir = tempfile::tempdir().unwrap();
        let db = Connection::open(dir.path().join("conversation_summaries.db")).unwrap();
        db.execute_batch(
            "CREATE TABLE conversation_summaries(title TEXT, workspace_uris TEXT);
             INSERT INTO conversation_summaries VALUES
             ('ok', '[\"file:///home/test/a%20b\"]'),
             ('a', '[\"file:///home/test/b%20-%20c\"]'),
             ('two', '[\"file:///home/test/project\",\"file:///home/test/other\"]'),
             ('remote', '[\"file://host/share/project\"]'),
             ('win', '[\"file:///C%3A/src/project\"]'),
             ('Fix', '[\"file:///home/test/alpha\"]'),
             ('Fix', '[\"file:///home/test/beta\"]'),
             ('web', '[\"vscode-remote://ssh-remote/srv/site\"]'),
             ('web', '[\"file:///home/test/site\"]');"
        ).unwrap();
        let folder = |title| titled_folder(dir.path(), title);
        assert_eq!(folder("ok - a b - Antigravity"), Some(PathBuf::from("/home/test/a b")));
        assert_eq!(folder("a - b - c - Antigravity"), Some(PathBuf::from("/home/test/b - c")));
        db.execute("INSERT INTO conversation_summaries VALUES ('a - b', '[\"file:///other/c\"]')", []).unwrap();
        assert_eq!(folder("a - b - c - Antigravity"), None);
        assert_eq!(folder("win - project - Antigravity"), Some(PathBuf::from("C:/src/project")));
        assert_eq!(folder("Fix - beta - Antigravity"), Some(PathBuf::from("/home/test/beta")));
        assert_eq!(folder("web - site - Antigravity"), None, "the remote window may be the one in front");
        for title in ["Antigravity", "ok - my project - Antig...", "ok - other - Antigravity", "two - project - Antigravity", "remote - project - Antigravity"] {
            assert_eq!(folder(title), None, "{title}");
        }
        db.execute("INSERT INTO conversation_summaries VALUES ('ok', '[\"file:///other/a%20b\"]')", []).unwrap();
        assert_eq!(folder("ok - a b - Antigravity"), None);
    }

    #[test]
    fn the_ide_reads_its_version_from_agys_log() {
        let dir = std::env::temp_dir().join(format!("kairos-agy-version-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("antigravity");
        write(&root.join("cli.log"), "Log file created at: 2026/11/25 20:06:29\nI1125 20:06:29.120000      12 server.go:2711] Language server version: 2.35.1\n");
        assert_eq!(version(&root).as_deref(), Some("2.35.1"));
        let cli = dir.join("antigravity-cli");
        write(&cli.join("log/cli-20261224_140000.log"), "Language server version: 1.6.3\n");
        write(&cli.join("log/cli-20261224_150000.log"), "Language server version: 1.6.4\n");
        assert_eq!(version(&cli).as_deref(), Some("1.6.4"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_appends_skips_subagents_headless_runs_and_partial_lines_and_resumes() {
        let dir = std::env::temp_dir().join(format!("kairos-agy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("antigravity-cli");
        let main = root.join("brain/c1").join(TRANSCRIPT);
        let sub = root.join("brain/s1").join(TRANSCRIPT);
        write(&main, &format!("{USER}\n"));
        write(&root.join("cache/last_conversations.json"), r#"{"/w/p":"c1"}"#);
        write(&root.join("cli.log"), "Log file created at: 2026/11/22 20:32:04\nI1122 20:32:04.585758      66 server.go:2711] Language server version: 1.5.14\n");
        let mut src = Antigravity::new(vec![root.clone()]);
        assert!(src.poll().is_empty());

        let p2 = USER.replace(r#""step_index":0"#, r#""step_index":5"#).replace("10:00:00", "10:05:00");
        let plan = PLAN.replace(r#""step_index":2"#, r#""step_index":6"#).replace("10:00:05", "10:05:05");
        let done = DONE.replace(r#""step_index":4"#, r#""step_index":7"#).replace("10:01:00", "10:06:00");
        let half = &done[..40];
        write(&main, &format!("{USER}\n{p2}\n{plan}\n{half}"));
        write(&root.join("brain/c1/.system_generated/subagents/s1.json"), r#"{"conversationId":"s1"}"#);
        write(&sub, &format!("{USER}\n{PLAN}\n{DONE}\n"));
        let headless = p2.replace("10:05:00", "10:07:00");
        write(&root.join("brain/h1").join(TRANSCRIPT), &format!("{headless}\n{plan}\n{done}\n"));
        write(
            &root.join("history.jsonl"),
            "{\"display\":\"x\",\"timestamp\":1795082701000,\"workspace\":\"/w/p\",\"conversationId\":\"c1\"}\n\
             {\"display\":\"y\",\"timestamp\":1795082940000,\"workspace\":\"/w/p\"}\n",
        );
        let out = src.poll();
        assert_eq!(names(&out), ["prompt", "agent_start"]);
        assert_eq!(out[0].cwd.as_deref(), Some(Path::new("/w/p")));
        assert!(matches!(&out[0].kind, Kind::Prompt { session, version: Some(v), .. } if session == "c1" && v == "1.5.14"));

        write(&main, &format!("{USER}\n{p2}\n{plan}\n{done}\n"));
        let out = src.poll();
        assert_eq!(names(&out), ["reply_done"]);
        assert!(matches!(&out[0].kind, Kind::ReplyDone { model: Some(m), .. } if m == "gemini-3.8-flash-high"));

        let mut again = Antigravity::new(vec![root.clone()]);
        again.restore(&src.state());
        let p3 = r#"{"step_index":9,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-19T10:09:00Z","content":"<USER_REQUEST>now add a test</USER_REQUEST>"}"#;
        write(&main, &format!("{USER}\n{p2}\n{plan}\n{done}\n{p3}\n"));
        let out = again.poll();
        assert_eq!(names(&out), ["prompt"]);
        assert!(matches!(&out[0].kind, Kind::Prompt { words: 4, model: Some(m), .. } if m == "Gemini 3.8 Flash (High)"));
        let _ = fs::remove_dir_all(&dir);
    }

    fn at(sec: u32) -> String {
        format!("2026-11-19T10:{:02}:{:02}Z", sec / 60, sec % 60)
    }

    fn asked(idx: u32, sec: u32, text: &str) -> String {
        json!({ "step_index": idx, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE", "created_at": at(sec),
            "content": format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nlocal time\n</ADDITIONAL_METADATA>") })
        .to_string()
    }

    fn answered(idx: u32, sec: u32) -> String {
        DONE.replace(r#""step_index":4"#, &format!(r#""step_index":{idx}"#)).replace("2026-11-19T10:01:00Z", &at(sec))
    }

    const TEN: i64 = 1_795_082_400;

    fn line(sec: i64, id: Option<&str>, text: &str) -> String {
        let mut row = json!({ "display": text, "timestamp": (TEN + sec) * 1000 + 400, "workspace": "/w/p" });
        if let Some(id) = id {
            row["conversationId"] = json!(id);
        }
        row.to_string()
    }

    // Each prompt counted, by its conversation, when agy handed it over and when it was sent if that was long before.
    // With `restart`, kairosd restarts after every transcript line.
    fn counted(history: &[String], convs: &[(&str, Vec<String>)], restart: bool) -> Vec<(String, i64, Option<i64>)> {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("antigravity-cli");
        write(&root.join("history.jsonl"), &(history.join("\n") + "\n"));
        let path = |id: &str| root.join("brain").join(id).join(TRANSCRIPT);
        convs.iter().for_each(|(id, _)| write(&path(id), ""));
        let mut src = Antigravity::new(vec![root.clone()]);
        assert!(src.poll().is_empty());
        let mut out = Vec::new();
        for (id, lines) in convs {
            for n in 1..=lines.len() {
                write(&path(id), &(lines[..n].join("\n") + "\n"));
                out.extend(src.poll());
                if restart {
                    let state = src.state();
                    src = Antigravity::new(vec![root.clone()]);
                    src.restore(&state);
                }
            }
        }
        out.iter()
            .filter_map(|f| match &f.kind {
                Kind::Prompt { session, sent, .. } => Some((session.clone(), f.ts as i64 - TEN, sent.map(|s| s as i64 - TEN))),
                _ => None,
            })
            .collect()
    }

    fn c1(ts: i64, sent: Option<i64>) -> (String, i64, Option<i64>) {
        ("c1".to_string(), ts, sent)
    }

    #[test]
    fn a_prompt_that_waited_in_agys_queue_counts_from_when_it_was_sent() {
        let long = "word ".repeat(900);
        let cut = format!("{}\n<truncated 2600 bytes>\n{}", &long[..1000], &long[3600..]);
        // The last one was sent past the queue, before the one typed ahead of it.
        let history = [line(0, None, "fix it"), line(20, Some("c1"), "and the docs"), line(30, Some("c1"), &long), line(210, Some("c1"), "then lint"), line(220, Some("c1"), "stop")];
        let steps = vec![
            asked(0, 0, "fix it"), answered(1, 100), asked(2, 133, "and the docs"), answered(3, 150), asked(4, 151, &cut), answered(5, 215),
            asked(6, 220, "stop"), answered(7, 240), asked(8, 241, "then lint"), answered(9, 250),
        ];
        let want = [c1(0, None), c1(133, Some(20)), c1(151, Some(30)), c1(220, None), c1(241, Some(210))];
        for restart in [false, true] {
            assert_eq!(counted(&history, &[("c1", steps.clone())], restart), want, "restart {restart}");
        }
    }

    #[test]
    fn an_old_history_line_never_vouches_for_a_programs_prompt() {
        let history = [
            line(-900, Some("c1"), "continue"), line(0, None, "fix it"), line(20, Some("c1"), "continue"), line(30, Some("c1"), "and the docs"),
        ];
        let c = vec![
            asked(0, 0, "fix it"), answered(1, 50), asked(2, 51, "continue"), answered(3, 80), asked(4, 81, "continue"), answered(5, 90),
            asked(6, 91, "check the build"), answered(7, 100),
        ];
        // In a conversation nobody typed in, and in one that only has an older line.
        let other = vec![asked(0, 60, "and the docs"), answered(1, 70)];
        for restart in [false, true] {
            let got = counted(&history, &[("c1", c.clone()), ("h1", other.clone())], restart);
            assert_eq!(got, [c1(0, None), c1(51, Some(20))], "restart {restart}");
        }
        assert!(counted(&[line(-900, Some("c1"), "continue")], &[("c1", vec![asked(0, 0, "continue")])], false).is_empty());
    }

    #[test]
    fn a_history_line_vouches_for_one_prompt() {
        let run = |history: &[String], convs: &[(&str, Vec<String>)]| counted(history, convs, false);
        // `agy -p` in the same seconds as a prompt typed in another conversation.
        let named = [line(0, Some("c1"), "hi")];
        assert_eq!(run(&named, &[("h1", vec![asked(0, 1, "hi")]), ("c1", vec![asked(4, 0, "hi")])]), [c1(0, None)]);
        let first = [line(0, None, "hi")];
        assert_eq!(run(&first, &[("c1", vec![asked(0, 0, "hi")]), ("h1", vec![asked(0, 1, "hi")])]), [c1(0, None)]);
        assert_eq!(run(&first, &[("c1", vec![asked(0, 0, "hi")]), ("h1", vec![asked(0, 1, "check the build")])]), [c1(0, None)]);
        assert_eq!(run(&first, &[("c1", vec![asked(0, 0, "hi"), asked(1, 1, "hi")])]), [c1(0, None)]);
        // A command agy turns into other words still counts.
        assert_eq!(run(&[line(0, None, "/review")], &[("c1", vec![asked(0, 0, "look at every change")])]), [c1(0, None)]);
    }

    #[test]
    fn t3_code_threads_count_only_what_was_typed_in_the_app_without_t3s_wrapper() {
        let dir = std::env::temp_dir().join(format!("kairos-agy-t3-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("providers/antigravity");
        let acp = root.join("h1/antigravity-acp");
        let main = acp.join("brain/c1").join(TRANSCRIPT);
        let other = acp.join("brain/c2").join(TRANSCRIPT);
        write(&main, "");
        write(&other, "");
        write(&acp.join("cache/last_conversations.json"), r#"{"/w/p":"c1"}"#);
        write(&acp.join("log/acp-server-20261107_045000-1.log"), "Language server version: 1.5.24\n");
        write(&acp.join("log/acp-server-20261107_050000-2.log"), "I1107 05:00:00.120000 1 server.go:2711] Language server version: 1.5.25\n");
        // T3 Code stamps each message at .5 past the second Antigravity's step has.
        let mut s = super::super::t3code::tests::store("agy");
        s.thread("p1", "c1");
        s.message("p1", 10, "user", "web", "");
        s.message("p1", 30, "agent", "mcp", "");
        // Typed while a delegated task was ending, and handed over after the wake-up, which has no message.
        s.message("p1", 40, "user", "web", "");
        s.message("p1", 50, "user", "web", "");
        s.thread("p2", "c2");
        s.message("p2", 60, "user", "web", "");
        let mut src = Antigravity::t3code(vec![root.clone()], vec![s.path.clone()]);
        assert_eq!(src.name(), "t3code_antigravity");
        assert!(src.poll().is_empty());

        let prompt = |idx: u32, at: u32, req: &str| {
            json!({ "step_index": idx, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE", "created_at": format!("2026-11-07T05:00:{at:02}Z"),
                "content": format!("<USER_REQUEST>{req}</USER_REQUEST>\n<ADDITIONAL_METADATA>\nlocal time\n</ADDITIONAL_METADATA>") })
            .to_string()
        };
        let lines = [
            prompt(0, 10, "\n<t3_code_instructions>\n## T3 Code interaction mode: Default\nmany words of instructions\n</t3_code_instructions>\n\n<user_request>\nfix the parser test\n</user_request><runtime_info>In case you're asked: T3 Code.</runtime_info>\n"),
            prompt(1, 30, "\ncheck the build\n"),
            prompt(2, 40, "\nDelegated task node:delegated-task:x [completed]: done\n"),
            prompt(3, 41, "\nand the docs\n"),
            prompt(4, 50, "\nnow add a test\n<runtime_info>In case you're asked: T3 Code.</runtime_info>\n"),
        ];
        write(&main, &(lines.join("\n") + "\n"));
        // With no prompt before it, a wake-up would pass for the message typed before it.
        write(&other, &(prompt(0, 70, "\nDelegated task node:delegated-task:y [completed]: done\n") + "\n"));
        let out: Vec<Found> = src.poll().into_iter().filter(|f| f.kind.name() == "prompt").collect();
        let got: Vec<(f64, usize, Option<String>)> = out
            .iter()
            .map(|f| match &f.kind {
                Kind::Prompt { words, version, .. } => (f.ts, *words, version.clone()),
                k => panic!("{k:?}"),
            })
            .collect();
        let v = Some("1.5.25".to_string());
        assert_eq!(got, [(1_794_027_610.0, 4, v.clone()), (1_794_027_641.0, 3, v.clone()), (1_794_027_650.0, 4, v)]);
        assert!(out.iter().all(|f| f.cwd.as_deref() == Some(Path::new("/w/p"))));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_prompt_quoting_the_end_tag_keeps_its_words_and_a_skipped_one_still_picks_the_model() {
        let content = "<USER_REQUEST>what does </USER_REQUEST> mean</USER_REQUEST>\n<ADDITIONAL_METADATA>t</ADDITIONAL_METADATA>";
        assert_eq!(request(content), "what does </USER_REQUEST> mean");
        let mut c = Conv { id: "s1".into(), sub: true, ..Conv::default() };
        let mut out = Vec::new();
        feed(&mut c, &serde_json::from_str(USER).unwrap(), None, false, &mut HashMap::new(), &mut out);
        assert!(out.is_empty());
        assert_eq!(c.model.as_deref(), Some("Gemini 3.8 Flash (High)"));
    }

    fn voice(spoken: &[&str]) -> String {
        let mut lines = String::from("<talker_agent_context>\n");
        for (i, said) in spoken.iter().enumerate() {
            lines += &format!("[2026-11-18T02:00:{:02}-08:00] talker: \"the voice agent talks on and on about the plan for the day\"\n", i * 2);
            lines += &format!("[2026-11-18T02:00:{:02}-08:00] user: \"{said}\"\n", i * 2 + 1);
        }
        lines += "Hand off: please fix the failing parser test and then run every other check we have in this repo\n</talker_agent_context>";
        USER.replace("please fix the failing parser test now", &lines.replace('\n', "\\n").replace('"', "\\\""))
    }

    #[test]
    fn a_voice_handoff_counts_what_the_person_said_and_never_the_voice_agents_text() {
        let spoken = voice(&["fix the parser", "and run the tests please"]);
        let out = run(&[&spoken, PLAN, DONE]);
        assert_eq!(names(&out), ["prompt", "agent_start", "reply_done"]);
        match &out[0].kind {
            Kind::Prompt { words, pasted, shape, .. } => {
                assert_eq!((*words, *pasted, shape.is_none()), (8, false, true));
            }
            k => panic!("{k:?}"),
        }
        let silent = run(&[&voice(&[]), PLAN, DONE]);
        assert_eq!(names(&silent), ["prompt", "agent_start", "reply_done"]);
        assert!(matches!(&silent[0].kind, Kind::Prompt { words: 0, .. }));
        let cut = "<talker_agent_context>\n[2026-11-18T02:00:01-08:00] user: \"one two <truncated 9 bytes>\n[late] user: \"no\"\nuser: \"no\"\n[2026-11-18T02:00:02-08:00] user: \"three\"";
        assert_eq!(spoken_words(cut), Some(1));
        let typed = USER.replace("please fix the failing parser test now", "why does <talker_agent_context> show up in my prompt");
        assert!(matches!(&run(&[&typed])[0].kind, Kind::Prompt { words: 8, shape: Some(_), .. }));
    }

    #[test]
    fn a_voice_handoff_read_before_a_restart_keeps_its_spoken_words() {
        let lines = [voice(&["fix the parser", "and run the tests please"]), PLAN.to_string(), DONE.to_string()];
        let dir = std::env::temp_dir().join(format!("kairos-agy-voice-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("antigravity");
        let main = root.join("brain/c1").join(TRANSCRIPT);
        write(&main, "");
        write(&root.join("cache/last_conversations.json"), r#"{"/w/p":"c1"}"#);
        let mut src = Antigravity::new(vec![root.clone()]);
        assert!(src.poll().is_empty());
        let text = |n: usize| lines[..n].iter().map(|l| format!("{l}\n")).collect::<String>();
        write(&main, &text(1));
        let mut out = src.poll();
        let mut src2 = Antigravity::new(vec![root.clone()]);
        src2.restore(&src.state());
        write(&main, &text(3));
        out.extend(src2.poll());
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(names(&out), ["prompt", "agent_start", "reply_done"]);
        assert!(matches!(&out[0].kind, Kind::Prompt { words: 8, shape: None, .. }));
    }

    #[test]
    fn a_turn_open_at_a_restart_goes_on_where_it_was() {
        let lines = [USER, PLAN, VIEW, DONE];
        let read = |name: &str, cut: usize| {
            let dir = std::env::temp_dir().join(format!("kairos-agy-restart-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            let root = dir.join("antigravity-cli");
            let main = root.join("brain/c1").join(TRANSCRIPT);
            write(&main, "");
            write(&root.join("cache/last_conversations.json"), r#"{"/w/p":"c1"}"#);
            let mut src = Antigravity::new(vec![root.clone()]);
            assert!(src.poll().is_empty());
            let text = |range: &[&str]| range.iter().map(|l| format!("{l}\n")).collect::<String>();
            write(&main, &text(&lines[..cut]));
            let mut out = src.poll();
            let mut src2 = Antigravity::new(vec![root.clone()]);
            src2.restore(&src.state());
            write(&main, &text(&lines));
            out.extend(src2.poll());
            let _ = fs::remove_dir_all(&dir);
            out
        };
        let whole = read("whole", lines.len());
        assert_eq!(names(&whole), ["prompt", "agent_start", "reply_done"]);
        for cut in 1..lines.len() {
            let out = read(&cut.to_string(), cut);
            assert_eq!(names(&out), names(&whole), "cut after {cut}");
            let Kind::ReplyDone { reply_words, tools, files_changed, .. } = &out.last().unwrap().kind else { panic!("{out:?}") };
            assert_eq!((*reply_words, *tools, *files_changed), (7, 2, 1), "cut after {cut}");
        }
    }

    #[test]
    fn a_prompt_held_at_a_restart_is_reported_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("antigravity-cli");
        let main = root.join("brain/c1").join(TRANSCRIPT);
        write(&main, "");
        write(&root.join("cache/last_conversations.json"), r#"{"/w/p":"c1"}"#);
        let t = ts(&serde_json::from_str(USER).unwrap()).unwrap();

        let mut src = Antigravity::new(vec![root.clone()]);
        assert!(src.poll_at(t).is_empty());
        write(&main, &format!("{USER}\n"));
        assert!(src.poll_at(t + 1.0).is_empty());
        let saved = src.state();
        assert_eq!(names(&src.poll_at(t + SETTLE + 1.0)), ["prompt"]);
        assert!(src.poll_at(t + SETTLE + 2.0).is_empty());

        let mut again = Antigravity::new(vec![root.clone()]);
        again.restore(&saved);
        assert!(again.poll_at(t + 2.0).is_empty());
        assert_eq!(names(&again.poll_at(t + SETTLE + 1.0)), ["prompt"]);
        assert!(again.poll_at(t + SETTLE + 2.0).is_empty());

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("antigravity-cli");
        let main = root.join("brain/c1").join(TRANSCRIPT);
        write(&main, "");
        write(&root.join("cache/last_conversations.json"), r#"{"/w/p":"c1"}"#);
        let earlier = USER.replace("10:00:00", "09:59:00");
        let later = USER.replace(r#""step_index":0"#, r#""step_index":1"#);
        let mut src = Antigravity::new(vec![root.clone()]);
        assert!(src.poll_at(t).is_empty());
        write(&main, &format!("{earlier}\n{later}\n"));
        assert_eq!(names(&src.poll_at(t + 1.0)), ["prompt"]);
        let saved = src.state();
        assert_eq!(names(&src.poll_at(t + SETTLE + 1.0)), ["reply_done", "prompt"]);
        assert!(src.poll_at(t + SETTLE + 2.0).is_empty());

        let mut again = Antigravity::new(vec![root]);
        again.restore(&saved);
        let out = again.poll_at(t + SETTLE + 1.0);
        assert_eq!(names(&out), ["reply_done", "prompt"]);
        assert_eq!(out[1].ts, t);
        assert!(again.poll_at(t + SETTLE + 2.0).is_empty());
    }

    #[test]
    fn steps_out_of_file_order_are_not_read_twice_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("antigravity-cli");
        let main = root.join("brain/c1").join(TRANSCRIPT);
        write(&main, "");
        write(&root.join("cache/last_conversations.json"), r#"{"/w/p":"c1"}"#);
        let t = ts(&serde_json::from_str(USER).unwrap()).unwrap();

        let mut src = Antigravity::new(vec![root.clone()]);
        assert!(src.poll_at(t).is_empty());
        // agy writes a planner response after the result of a tool it asked for.
        write(&main, &format!("{USER}\n{VIEW}\n{PLAN}\n"));
        let mut out = src.poll_at(t + SETTLE + 5.5);
        let saved = src.state();

        let mut again = Antigravity::new(vec![root]);
        again.restore(&saved);
        write(&main, &format!("{USER}\n{VIEW}\n{PLAN}\n{DONE}\n"));
        out.extend(again.poll_at(t + 100.0));
        assert_eq!(names(&out), ["prompt", "agent_start", "reply_done"]);
        let Kind::ReplyDone { reply_words, tools, .. } = &out[2].kind else { panic!("{out:?}") };
        assert_eq!((*reply_words, *tools), (7, 2));
    }

    #[test]
    fn a_saved_conversation_keeps_its_turn_but_none_of_its_text() {
        let c = Conv {
            cwd: Some(PathBuf::from("/w/p")),
            open: true,
            tools: 2,
            pending: vec![serde_json::from_str(PLAN).unwrap()],
            writes: VecDeque::from([("/w/p/a.rs".to_string(), Some(3)), ("/w/p/b.rs".to_string(), None)]),
            commands: VecDeque::from(["git commit".to_string()]),
            waiting: BTreeSet::from(["s1".to_string()]),
            t3_prompt: Some(1_794_027_610.0),
            ..Conv::default()
        };
        let back = Conv::load(Path::new("/nowhere"), &c.save());
        assert_eq!(back.t3_prompt, c.t3_prompt);
        assert_eq!((back.open, back.tools, back.cwd.as_deref()), (true, 2, Some(Path::new("/w/p"))));
        assert!(back.pending.is_empty() && back.commands.is_empty());
        assert_eq!((back.writes, back.waiting), (c.writes, c.waiting));
    }

    #[test]
    fn a_reply_read_as_it_arrives_is_done_when_its_line_showed_up() {
        let dir = std::env::temp_dir().join(format!("kairos-agy-seen-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("antigravity-cli");
        let main = root.join("brain/c1").join(TRANSCRIPT);
        write(&main, "");
        write(&root.join("cache/last_conversations.json"), r#"{"/w/p":"c1"}"#);
        let mut src = Antigravity::new(vec![root.clone()]);
        assert!(src.poll().is_empty());
        let now = chrono::Utc::now().timestamp() as f64;
        let at = |ago: f64| chrono::DateTime::from_timestamp((now - ago) as i64, 0).unwrap().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let user = USER.replace("2026-11-19T10:00:00Z", &at(120.0));
        let plan = PLAN.replace("2026-11-19T10:00:05Z", &at(115.0));
        // The model began its closing answer 100 s ago, and the line is written once the answer is done.
        let done = DONE.replace("2026-11-19T10:01:00Z", &at(100.0));
        write(&main, &format!("{user}\n{plan}\n{done}\n"));
        let out = src.poll();
        assert_eq!(names(&out), ["prompt", "agent_start", "reply_done"]);
        assert!(out[2].ts >= now - 2.0, "reply_done at {} for a line read at {now}", out[2].ts);
        // Read in the same poll, the step after it began at once, so that's as late as the answer can have been done.
        assert_eq!(out[1].ts, now - 100.0);

        // What was written while kairosd was not running was done by the last write to the file.
        fs::File::options().write(true).open(&main).unwrap().set_modified(std::time::UNIX_EPOCH + Duration::from_secs_f64(now - 60.0)).unwrap();
        let mut fresh = Antigravity::new(vec![root.clone()]);
        fresh.restore(&json!({ "since": now - 200.0, "files": { (main.to_string_lossy().to_string()): 0 } }));
        let out = fresh.poll();
        assert_eq!(names(&out), ["prompt", "agent_start", "reply_done"]);
        assert_eq!(out[2].ts, now - 60.0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reply_on_a_machine_with_another_clock_is_done_by_that_clock() {
        let dir = std::env::temp_dir().join(format!("kairos-agy-clock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("antigravity-cli");
        let main = root.join("brain/c1").join(TRANSCRIPT);
        for ahead in [600.0, -600.0] {
            write(&main, "");
            write(&root.join("cache/last_conversations.json"), r#"{"/w/p":"c1"}"#);
            let mut src = Antigravity::on_remote(vec![root.clone()], Arc::new(AtomicI64::new(ahead as i64 * 1000)));
            assert!(src.poll().is_empty());
            let there = chrono::Utc::now().timestamp() as f64 + ahead;
            let at = |ago: f64| chrono::DateTime::from_timestamp((there - ago) as i64, 0).unwrap().format("%Y-%m-%dT%H:%M:%SZ").to_string();
            write(&main, &format!("{}\n{}\n", USER.replace("2026-11-19T10:00:00Z", &at(120.0)), DONE.replace("2026-11-19T10:01:00Z", &at(100.0))));
            let out = src.poll();
            assert_eq!(names(&out).last(), Some(&"reply_done"));
            assert!((out.last().unwrap().ts - there).abs() < 3.0, "{ahead}: done at {}, read at {there}", out.last().unwrap().ts);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    fn planner(idx: i64, calls: &str) -> String {
        format!(
            r#"{{"step_index":{idx},"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-19T10:00:05Z","content":"","tool_calls":{calls}}}"#
        )
    }

    fn step(idx: i64, ty: &str, status: &str, content: &str) -> String {
        format!(
            r#"{{"step_index":{idx},"source":"MODEL","type":"{ty}","status":"{status}","created_at":"2026-11-19T10:00:06Z","content":{content:?}}}"#
        )
    }

    const STAMP: &str = "Created At: 2026-11-19T10:00:05+00:00\nCompleted At: 2026-11-19T10:00:06+00:00\n";

    fn diff_step(idx: i64, tool: &str, path: &str, body: &str) -> String {
        step(idx, "CODE_ACTION", "DONE", &format!("{STAMP}The following changes were made by the {tool} tool to: {path}\n[diff_block_start]\n{body}[diff_block_end]\n\nPlease note that the above snippet only shows the MODIFIED lines."))
    }

    fn command_step(idx: i64, status: &str, output: &str) -> String {
        step(idx, "RUN_COMMAND", "DONE", &format!("{STAMP}\n\t\t\t\tThe command {status}\n\t\t\t\tOutput:\n\t\t\t\t{}", output.replace('\n', "\n\t\t\t\t")))
    }

    fn work(out: &[Found]) -> Vec<String> {
        out.iter()
            .filter_map(|f| match &f.kind {
                Kind::AgentEdit { session, path, added, removed } => Some(format!("{session} {path} +{added} -{removed}")),
                Kind::AgentCommit { session, sha } => Some(format!("{session} commit {} in {}", sha.as_deref().unwrap_or("-"), f.cwd.as_ref().unwrap().display().to_string().replace('\\', "/"))),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn edits_count_the_diff_and_new_files_their_content() {
        let hunks = "@@ -1,3 +1,3 @@\n keep\n-old\n+new\n keep\n@@ -20 +20,2 @@\n x\n+y\n";
        let out = run(&[
            USER,
            &planner(2, r#"[{"name":"replace_file_content","args":{"TargetFile":"/w/p/a.rs"}}]"#),
            &diff_step(3, "replace_file_content", "/w/p/a.rs", hunks),
            &planner(4, r#"[{"name":"write_to_file","args":{"TargetFile":"/w/p/new.rs","CodeContent":"1\n2\n3\n","Overwrite":"false"}}]"#),
            &step(5, "CODE_ACTION", "DONE", &format!("{STAMP}Created file file:///w/p/new.rs\nIf relevant, proactively run terminal commands.")),
            &planner(6, r#"[{"name":"write_to_file","args":{"TargetFile":"/w/p/over.rs","CodeContent":"1\n","Overwrite":"true"}}]"#),
            &step(7, "CODE_ACTION", "DONE", &format!("{STAMP}Created file file:///w/p/over.rs\n")),
            DONE,
        ]);
        assert_eq!(work(&out), ["c1 /w/p/a.rs +2 -1", "c1 /w/p/new.rs +3 -0", "c1 /w/p/over.rs +0 -0"], "what a write replaced isn't known");
        assert_eq!(names(&out).iter().filter(|n| !n.starts_with("agent_")).count(), 2);
    }

    #[test]
    fn the_2x_app_and_1_5_cli_quote_their_arguments_and_answer_every_tool_with_a_generic_step() {
        let q = |s: &str| serde_json::to_string(s).unwrap();
        let writes = json!([
            { "name": "write_file", "args": { "Content": q("1\n2\n3\n"), "Path": q("/w/p/geo.py") } },
            { "name": "write_file", "args": { "Content": q("a\n"), "Path": q("/w/p/list.txt") } },
            { "name": "write_file", "args": { "Content": q("x\n"), "Path": q("/w/p/old.txt"), "Overwrite": "true" } },
        ]);
        let edit = json!([{ "name": "edit_file", "args": { "Path": q("/w/p/geo.py"), "Replacement": q("b"), "Target": q("a") } }]);
        let commands = json!([
            { "name": "run_command", "args": { "CommandLine": q("git status"), "IsDaemon": "false" } },
            { "name": "run_command", "args": { "CommandLine": q("git add -A && git commit -m 'add geo'"), "Cwd": q("/w/p/sub") } },
        ]);
        let generic = |idx: i64, text: &str| step(idx, "GENERIC", "DONE", &format!("{STAMP}{STAMP}{text}"));
        let out = run(&[
            USER,
            &planner(2, &writes.to_string()),
            &generic(3, "Created file."),
            &generic(4, "Created file."),
            &generic(5, "Created file."),
            &planner(6, &edit.to_string()),
            &generic(7, "Made 1 replacement in /w/p/geo.py starting at line 4 (+4/-1 lines)."),
            &planner(8, &commands.to_string()),
            &generic(9, "Command exited with code 0.\n\nCommand output:\n[main fffffff] not a commit\n"),
            &generic(10, "Command exited with code 0.\n\nCommand output:\n[main abc1234] add geo\n 1 file changed\n"),
            DONE,
        ]);
        assert_eq!(work(&out), ["c1 /w/p/geo.py +3 -0", "c1 /w/p/list.txt +1 -0", "c1 /w/p/old.txt +0 -0", "c1 /w/p/geo.py +4 -1", "c1 commit abc1234 in /w/p/sub"]);
        let files = out.iter().find_map(|f| match f.kind {
            Kind::ReplyDone { files_changed, .. } => Some(files_changed),
            _ => None,
        });
        assert_eq!(files, Some(3));
    }

    #[test]
    fn a_turn_that_started_a_subagent_goes_on_until_the_subagent_messages_back() {
        let invoke = json!([{ "name": "invoke_subagent", "args": { "Prompt": "\"add a docstring\"", "Role": "\"Code Editor\"" } }]);
        let created = step(3, "GENERIC", "DONE", &format!("{STAMP}Created the following subagent:\n{{\n  \"conversationId\": \"sub-1\"\n}}\nThe subagent will send you a message when it has completed its task."));
        let waits = r#"{"step_index":4,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-19T10:00:10Z","content":"Started subagent `sub-1`."}"#;
        let other = r#"{"step_index":5,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-11-19T10:00:20Z","content":"<SYSTEM_MESSAGE>\nReminder: work efficiently.\n</SYSTEM_MESSAGE>"}"#;
        let message = r#"{"step_index":6,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-11-19T10:00:40Z","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=2026-11-19T10:00:40Z sender=sub-1 priority=MESSAGE_PRIORITY_HIGH content=Added it.\n</SYSTEM_MESSAGE>"}"#;
        let ends = |lines: &[&str]| -> Vec<f64> { run(lines).iter().filter(|f| f.kind.name() == "reply_done").map(|f| f.ts).collect() };
        let done = ts(&serde_json::from_str(DONE).unwrap()).unwrap();
        assert_eq!(ends(&[USER, &planner(2, &invoke.to_string()), &created, waits, other, message, DONE]), [done]);
        let idle = message.replace("sender=sub-1", "sender=system").replace("content=Added it.", "content=Subagent sub-1 has gone idle. This was the subagent's most recent response: Added it.");
        assert_eq!(ends(&[USER, &created, waits, &idle, DONE]), [done]);
        assert!(ends(&[USER, &created, waits, &idle.replace("sub-1", "sub-2"), DONE]).is_empty());
        assert!(ends(&[USER, &created, waits, &idle.replace("sender=system", "sender=other"), DONE]).is_empty());
        let waited = ts(&serde_json::from_str(waits).unwrap()).unwrap();
        assert_eq!(ends(&[USER, &planner(2, &invoke.to_string()), waits]), [waited], "a subagent that never started holds nothing up");
    }

    #[test]
    fn a_turn_waits_for_every_subagent_however_agy_pads_the_ids() {
        let message = |idx: i64, at: &str, sender: &str| {
            format!(r#"{{"step_index":{idx},"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-11-19T10:00:{at}Z","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=2026-11-19T10:00:{at}Z sender={sender} priority=MESSAGE_PRIORITY_HIGH content=Done.\n</SYSTEM_MESSAGE>"}}"#)
        };
        let waits = r#"{"step_index":4,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-19T10:00:10Z","content":"Waiting for them."}"#;
        let ends = |created: &str| -> Vec<f64> {
            let lines = [USER, &planner(2, r#"[{"name":"invoke_subagent","args":{}}]"#), created, waits, &message(5, "20", "sub-1"), &message(6, "30", "sub-2"), DONE];
            run(&lines).iter().filter(|f| f.kind.name() == "reply_done").map(|f| f.ts).collect()
        };
        let done = ts(&serde_json::from_str(DONE).unwrap()).unwrap();
        let one = step(3, "GENERIC", "DONE", &format!("{STAMP}Created the following subagent:\n{{\n  \"conversationId\":  \"sub-2\",\n  \"logAbsoluteUri\":  \"file:///x\"\n}}"));
        assert_eq!(ends(&one), [done]);
        let two = step(3, "GENERIC", "DONE", &format!("{STAMP}Created the following subagents:\n[{{\"conversationId\":  \"sub-1\"}}, {{\"conversationId\": \"sub-2\"}}]"));
        assert_eq!(ends(&two), [done]);
    }

    #[test]
    fn a_subagent_that_failed_or_was_stopped_holds_nothing_up() {
        let created = step(3, "GENERIC", "DONE", &format!("{STAMP}Created the following subagent:\n{{\n  \"conversationId\": \"sub-1\"\n}}"));
        let waits = r#"{"step_index":4,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-19T10:00:10Z","content":"Waiting for it."}"#;
        let system = |content: &str| {
            let message = format!("<SYSTEM_MESSAGE>\n[Message] timestamp=2026-11-19T10:00:40Z sender=system priority=MESSAGE_PRIORITY_HIGH content={content}\n</SYSTEM_MESSAGE>");
            json!({ "step_index": 5, "source": "SYSTEM", "type": "SYSTEM_MESSAGE", "status": "DONE", "created_at": "2026-11-19T10:00:40Z", "content": message }).to_string()
        };
        let ends = |message: &str| -> usize { run(&[USER, &created, waits, message, DONE]).iter().filter(|f| f.kind.name() == "reply_done").count() };
        let failed = |id: &str| system(&format!(r#"The subagent Reviewer subagent (code_reviewer) with id "{id}" encountered an error and has either stopped or failed to start execution: RESOURCE_EXHAUSTED (code 429): Individual quota reached."#));
        assert_eq!(ends(&failed("sub-1")), 1);
        assert_eq!(ends(&failed("sub-2")), 0);
        let stopped = system("[Notice] All your subagents and background tasks have been stopped due to server restart. If you want a subagent to continue working, it needs to be revived by sending it a new message.");
        assert_eq!(ends(&stopped), 1);
        assert_eq!(ends(&system("Reminder about your subagents.")), 0);
    }

    #[test]
    fn a_step_long_after_an_unanswered_wake_starts_when_it_began() {
        let waits = r#"{"step_index":4,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-19T10:00:10Z","content":"I will check back."}"#;
        let wake = r#"{"step_index":5,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-11-19T10:00:40Z","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=2026-11-19T10:00:40Z sender=c1/task-1 priority=MESSAGE_PRIORITY_HIGH content=Task finished.\n</SYSTEM_MESSAGE>"}"#;
        let late = r#"{"step_index":6,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-19T10:30:00Z","content":"Back now."}"#;
        let at = |l: &str| ts(&serde_json::from_str(l).unwrap()).unwrap();
        let out = run(&[USER, waits, wake, late]);
        assert_eq!(names(&out), ["prompt", "reply_done", "agent_start", "reply_done"]);
        assert_eq!(out[2].ts, at(late));
    }

    #[test]
    fn a_background_command_that_wakes_the_agent_after_its_reply_resumes_the_turn() {
        let background = step(3, "RUN_COMMAND", "DONE", &format!("{STAMP}Command is running as a background task with task id: c1/task-1."));
        let waits = r#"{"step_index":4,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-19T10:00:10Z","content":"The build is running, I will check back."}"#;
        let wake = r#"{"step_index":5,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-11-19T10:00:40Z","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=2026-11-19T10:00:40Z sender=c1/task-1 priority=MESSAGE_PRIORITY_HIGH content=Task finished.\n</SYSTEM_MESSAGE>"}"#;
        let check = r#"{"step_index":6,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-19T10:00:45Z","content":"","tool_calls":[{"name":"view_file","args":{"AbsolutePath":"/w/p/a.rs"}}]}"#;
        let at = |l: &str| ts(&serde_json::from_str(l).unwrap()).unwrap();
        let out = run(&[USER, &planner(2, r#"[{"name":"run_command","args":{"CommandLine":"cargo build"}}]"#), &background, waits, wake, check, DONE]);
        assert_eq!(names(&out), ["prompt", "agent_start", "reply_done", "agent_start", "reply_done"]);
        assert_eq!([out[2].ts, out[3].ts, out[4].ts], [at(waits), at(wake), at(DONE)]);
        let Kind::ReplyDone { reply_words, tools, .. } = out[4].kind else { panic!() };
        assert_eq!((reply_words, tools), (4, 1), "the resumed part is its own reply");

        assert_eq!(names(&run(&[USER, &background, waits, wake])), ["prompt", "reply_done"], "a wake-up the model doesn't answer is nothing");
        let untyped = run(&[&background, waits, wake, check, DONE]);
        assert!(untyped.is_empty(), "no typed turn to resume: {:?}", names(&untyped));

        let late = |l: &str, at: &str| l.replace("2026-11-19T10:00:", &format!("2026-11-19T{at}:"));
        let (wake2, check2, done2) = (late(wake, "10:30"), late(check, "10:30"), late(DONE, "10:31"));
        let out = run(&[USER, &background, waits, wake, &wake2, &check2, &done2]);
        assert_eq!(names(&out), ["prompt", "reply_done", "agent_start", "reply_done"]);
        assert_eq!(out[2].ts, at(&wake2), "a wake-up the model didn't answer doesn't start the turn");

        let planned = planner(2, r#"[{"name":"run_command","args":{"CommandLine":"cargo build"}}]"#);
        let done = DONE.replace(r#""step_index":4"#, r#""step_index":7"#);
        let lines = [USER, &planned, &background, waits, wake, check, &done];
        let read = |cut: usize| {
            let dir = std::env::temp_dir().join(format!("kairos-agy-wake-{cut}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            let root = dir.join("antigravity-cli");
            let main = root.join("brain/c1").join(TRANSCRIPT);
            write(&main, "");
            write(&root.join("cache/last_conversations.json"), r#"{"/w/p":"c1"}"#);
            let mut src = Antigravity::new(vec![root.clone()]);
            assert!(src.poll().is_empty());
            let text = |range: &[&str]| range.iter().map(|l| format!("{l}\n")).collect::<String>();
            write(&main, &text(&lines[..cut]));
            let mut out = src.poll();
            let mut src2 = Antigravity::new(vec![root.clone()]);
            src2.restore(&src.state());
            write(&main, &text(&lines));
            out.extend(src2.poll());
            let _ = fs::remove_dir_all(&dir);
            names(&out)
        };
        for cut in 1..=lines.len() {
            assert_eq!(read(cut), ["prompt", "agent_start", "reply_done", "agent_start", "reply_done"], "restart after line {cut}");
        }
    }

    #[test]
    fn failed_edits_other_commands_and_failed_commits_make_nothing() {
        let hunks = "@@ -1 +1 @@\n-a\n+b\n";
        let out = run(&[
            USER,
            &planner(2, r#"[{"name":"replace_file_content","args":{"TargetFile":"/w/p/a.rs"}}]"#),
            &step(3, "CODE_ACTION", "ERROR", "target content not found"),
            &diff_step(4, "replace_file_content", "/w/p/a.rs", hunks).replace(r#""status":"DONE""#, r#""status":"RUNNING""#),
            &planner(5, r#"[{"name":"run_command","args":{"CommandLine":"git status"}},{"name":"run_command","args":{"CommandLine":"git commit -m x"}}]"#),
            &command_step(6, "completed successfully.", "[main fffffff] not a commit"),
            &command_step(7, "exited with code 1", "nothing to commit, working tree clean"),
            DONE,
        ]);
        assert!(work(&out).is_empty(), "{:?}", work(&out));
    }

    #[test]
    fn a_commit_is_a_run_command_whose_output_printed_a_sha() {
        let out = run(&[
            USER,
            &planner(2, r#"[{"name":"run_command","args":{"CommandLine":"git add -A"}},{"name":"run_command","args":{"CommandLine":"cd sub && git commit -m 'fix it'"}}]"#),
            &command_step(3, "completed successfully.", ""),
            &command_step(4, "completed successfully.", "[main abc1234] fix it\n 1 file changed"),
            DONE,
        ]);
        assert_eq!(work(&out), ["c1 commit abc1234 in /w/p/sub"]);
    }

    #[test]
    fn subagent_conversations_count_for_their_work() {
        let mut c = Conv { id: "sub1".into(), cwd: Some(PathBuf::from("/w/p")), sub: true, ..Conv::default() };
        let mut out = Vec::new();
        for l in [diff_step(3, "replace_file_content", "/w/p/a.rs", "@@ -1 +1 @@\n-a\n+b\n")] {
            feed(&mut c, &serde_json::from_str(&l).unwrap(), None, false, &mut HashMap::new(), &mut out);
        }
        assert_eq!(work(&out), ["sub1 /w/p/a.rs +1 -1"]);
    }

    #[test]
    fn in_wsl_skips_summary_and_gets_workspace_from_logs_and_tool_calls() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("antigravity-cli");
        let main = root.join("brain/c1").join(TRANSCRIPT);
        let no_index = root.join("brain/c2").join(TRANSCRIPT);
        write(&main, "");
        write(&no_index, "");
        let db = Connection::open(root.join("conversation_summaries.db")).unwrap();
        db.execute_batch(
            "CREATE TABLE conversation_summaries(conversation_id TEXT, workspace_uris TEXT, parent_conversation_id TEXT);
             INSERT INTO conversation_summaries VALUES ('c1', '[\"file:///wrong/db\"]', 'p0');",
        )
        .unwrap();
        drop(db);
        write(
            &root.join("history.jsonl"),
            "{\"display\":\"x\",\"timestamp\":1795082400000,\"workspace\":\"/home/ada/app\",\"conversationId\":\"c1\"}\n\
             {\"display\":\"y\",\"timestamp\":1795082400000}\n",
        );
        let mut src = Antigravity::in_wsl(vec![root.clone()]);
        assert!(src.poll().is_empty());
        let saved = src.state();
        let mut again = Antigravity::in_wsl(vec![root]);
        again.restore(&saved);
        let user = USER.replace("please fix the failing parser test now", "check");
        let plan = PLAN.replace("/w/p/a.rs", "/home/ada/other/a.rs");
        write(&main, &format!("{user}\n{DONE}\n"));
        write(&no_index, &format!("{user}\n{plan}\n{DONE}\n"));
        let out = again.poll();
        let c1: Vec<&Found> = out.iter().filter(|f| f.kind.session() == Some("c1")).collect();
        let c2: Vec<&Found> = out.iter().filter(|f| f.kind.session() == Some("c2")).collect();
        assert_eq!(c1.iter().map(|f| f.kind.name()).collect::<Vec<_>>(), ["prompt", "reply_done"]);
        assert_eq!(c1[0].cwd.as_deref(), Some(Path::new("/home/ada/app")));
        assert_eq!(c2.iter().map(|f| f.kind.name()).collect::<Vec<_>>(), ["prompt", "agent_start", "reply_done"]);
        assert_eq!(c2[1].cwd.as_deref(), Some(Path::new("/home/ada/other")));
        assert_eq!(c2[2].cwd.as_deref(), Some(Path::new("/home/ada/other")));

        let call = &serde_json::from_str::<Value>(&plan).unwrap()["tool_calls"][0];
        let mut conv = Conv::default();
        conv.guess_cwd(call, true);
        assert_eq!(conv.cwd.as_deref(), Some(Path::new("/home/ada/other")));
        #[cfg(windows)]
        {
            let mut native = Conv::default();
            native.guess_cwd(call, false);
            assert!(native.cwd.is_none());
        }
    }

    #[test]
    fn start_at_reads_new_prompts_and_skips_earlier_ones_in_the_same_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("antigravity-cli");
        let main = root.join("brain/c1").join(TRANSCRIPT);
        let now = tail::now().floor();
        let t = now - 60.0;
        let at = |s: f64| chrono::DateTime::from_timestamp(s as i64, 0).unwrap().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let old_user = USER.replace("2026-11-19T10:00:00Z", &at(t - 60.0));
        let held_done = DONE.replace("2026-11-19T10:01:00Z", &at(t - 1.0));
        let new_user = USER.replace(r#""step_index":0"#, r#""step_index":5"#).replace("2026-11-19T10:00:00Z", &at(t + 10.0));
        let new_plan = PLAN.replace(r#""step_index":2"#, r#""step_index":6"#).replace("2026-11-19T10:00:05Z", &at(t + 15.0));
        let new_done = DONE.replace(r#""step_index":4"#, r#""step_index":7"#).replace("2026-11-19T10:01:00Z", &at(t + 20.0));
        write(&main, &format!("{old_user}\n{held_done}\n{new_user}\n{new_plan}\n{new_done}\n"));
        write(&root.join("cache/last_conversations.json"), r#"{"/home/ada/app":"c1"}"#);
        let mut src = Antigravity::in_wsl(vec![root]);
        src.start_at(t);
        assert!(src.poll_at(t + 1.0).is_empty());
        let out = src.poll_at(t + 30.0);
        assert_eq!(names(&out), ["prompt", "agent_start", "reply_done"]);
        assert_eq!(out[0].ts, t + 10.0);
        assert_eq!(out[0].cwd.as_deref(), Some(Path::new("/home/ada/app")));
    }

    fn wrote(out: &[Found]) -> Vec<(u32, u32)> {
        let Some(Kind::ReplyDone { wrote, .. }) = out.iter().rev().map(|f| &f.kind).find(|k| k.name() == "reply_done") else { panic!("{out:?}") };
        wrote.clone()
    }

    #[test]
    fn a_reply_says_when_its_words_were_written_across_a_save() {
        assert_eq!(wrote(&run(&[USER, PLAN, VIEW, DONE])), [(50, 3), (0, 4)]);
        let mut c = Conv { id: "c1".into(), ..Conv::default() };
        let mut out = Vec::new();
        for l in [USER, PLAN] {
            feed(&mut c, &serde_json::from_str(l).unwrap(), None, false, &mut HashMap::new(), &mut out);
        }
        let mut c = Conv { id: "c1".into(), ..Conv::load(Path::new("/nowhere"), &c.save()) };
        for l in [VIEW, DONE] {
            feed(&mut c, &serde_json::from_str(l).unwrap(), None, false, &mut HashMap::new(), &mut out);
        }
        assert_eq!(wrote(&out), [(50, 3), (0, 4)]);
    }
}
