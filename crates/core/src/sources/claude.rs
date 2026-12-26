use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::claude_history::History;
use super::t3code::{woke_thread, Accounts, T3Code};
use super::tail::{Cuts, Part};
use super::wsl::windows_path;
use super::{string_words, tail, work, words, Found, Source, Tail, Written};
use crate::event::{App, Ask, Kind, Permissions, SentFrom};
use crate::parse::{timestamp, unwrap_pastes, user_line, UserLine};
use crate::project::project_of;
use crate::remote::Remote;
use crate::secret::prompt_hash;
use crate::{prompt_shape, prompt_stats};

pub fn default_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(d) = std::env::var_os("CLAUDE_CONFIG_DIR") {
        roots.push(PathBuf::from(d).join("projects"));
    }
    if let Some(home) = dirs::home_dir() {
        // Listed before it exists: Claude Code may get installed while kairosd is running.
        let main = home.join(".claude").join("projects");
        if !roots.contains(&main) {
            roots.push(main);
        }
        for e in std::fs::read_dir(&home).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with(".claude-") {
                let p = e.path().join("projects");
                if p.is_dir() && !roots.contains(&p) {
                    roots.push(p);
                }
            }
        }
    }
    // Claude desktop's Cowork runs Claude Code with a per-session config dir under here.
    if let Some(p) = dirs::config_dir().map(|c| c.join("Claude").join(COWORK)) {
        if p.is_dir() {
            roots.push(p);
        }
    }
    roots
}

/// The Claude Code config folder `session`'s log is in, when it isn't the one a program started by kairosd looks in. Claude
/// Code is pointed at another with `CLAUDE_CONFIG_DIR`, which its hooks run with and kairosd doesn't.
pub fn other_config_dir(session: &str) -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    let usual = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| home.join(".claude"));
    other_config_dir_in(&home, &usual, session)
}

fn other_config_dir_in(home: &Path, usual: &Path, session: &str) -> Option<PathBuf> {
    if session.is_empty() || session.contains(['/', '\\']) {
        return None;
    }
    let log = format!("{session}.jsonl");
    let named = |e: &std::fs::DirEntry| e.file_name().to_str().is_some_and(|n| n == ".claude" || n.starts_with(".claude-"));
    let holds = |dir: &PathBuf| std::fs::read_dir(dir.join("projects")).into_iter().flatten().flatten().any(|p| p.path().join(&log).is_file());
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(home).ok()?.flatten().filter(named).map(|e| e.path()).filter(|d| d != usual).collect();
    dirs.sort();
    dirs.into_iter().find(holds)
}

const SHOWN_CAP: usize = 2000;
const SEEN_CAP: usize = 2000;
const COWORK: &str = "local-agent-mode-sessions";
// history.jsonl gets a typed prompt about 40 ms after the transcript does.
const PROOF_WAIT: f64 = 10.0;
const HISTORY_LAG: f64 = 1.0;
// An API error can be the last line of a turn. Agents were seen carrying on after one (after `/login`, say) within 40 s.
const ERROR_WAIT: f64 = 60.0;
const REMOTE_KEPT: usize = 16;
// Claude Code deletes a log a month after its last line.
const READ_KEPT: f64 = 60.0 * 86400.0;
// The model answers a wake-up within seconds (6 minutes at the longest in one person's logs), and a skill's text follows its command at once.
const WAKE_WAIT: f64 = 600.0;
const COMMAND_WAIT: f64 = 5.0;

pub(crate) fn skip(p: &Path) -> bool {
    let has = |name: &str| p.components().any(|c| c.as_os_str() == name);
    has(COWORK) && !has(".claude")
}

// Subagent transcripts count for what they edit and commit, never for turns.
fn subagent(p: &Path) -> bool {
    p.components().any(|c| c.as_os_str() == "subagents")
}

// A Cowork session runs in a sandbox folder; the folder the user picked for it (if any) is the project.
fn cowork_folder(p: &Path) -> Option<PathBuf> {
    let dir = p.ancestors().find(|a| {
        a.join(".claude").is_dir() && a.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("local_"))
    })?;
    let text = std::fs::read_to_string(dir.with_extension("json")).ok()?;
    let meta: Value = serde_json::from_str(&text).ok()?;
    meta.get("userSelectedFolders")?.as_array()?.iter().find_map(|f| f.as_str()).map(PathBuf::from)
}

/// Where a folder that a log from another system names is on this device: one in a WSL distro, or on a machine reached
/// over ssh.
pub(crate) type Here = Arc<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>;

// "s1" or "s1/subagents/agent-2", which stay the same when a session's logs move to another project's folder.
fn log_name(log: &Path) -> String {
    let session = log.ancestors().find(|a| a.file_name().is_some_and(|n| n == "subagents")).and_then(Path::parent);
    let folder = session.unwrap_or(log).parent().unwrap_or(log);
    log.strip_prefix(folder).unwrap_or(log).with_extension("").to_string_lossy().into_owned()
}

pub(crate) fn started_name(log: &Path) -> Option<String> {
    log.parent()?.file_name()?.to_str().map(str::to_string)
}

/// The folder a turn is filed under. A log's cwd follows the agent's `cd`, while the window it was typed in stays where
/// the session started, and Claude Code names the log's folder after that start folder: turns are filed there while the
/// cwd is inside it. Not when the start folder has no project (a home, ~/Projects, the Desktop): a terminal there shows
/// none and fits any turn, so the folder the agent moved to names it. `here` says where a folder in the log is on this device.
pub(crate) fn filed_under(started: Option<&str>, cwd: &Path, here: Option<&Here>) -> PathBuf {
    let start = cwd.ancestors().find(|a| started.is_some_and(|s| log_folder_name(a) == s));
    let has_project = |folder: &Path| match here {
        Some(here) => here(&folder.to_string_lossy()).is_some_and(|f| project_of(&f).is_some()),
        None => project_of(folder).is_some(),
    };
    start.filter(|s| has_project(s)).unwrap_or(cwd).to_path_buf()
}

// How Claude Code names a folder's log folder: every UTF-16 unit that isn't an ASCII letter or digit becomes a dash.
pub(crate) fn log_folder_name(folder: &Path) -> String {
    folder.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c.to_string() } else { "-".repeat(c.len_utf16()) }).collect()
}

#[derive(Default)]
struct Turn {
    session: String,
    cwd: Option<PathBuf>,
    folder: Option<PathBuf>,
    started: Option<String>,
    here: Option<Here>,
    armed: bool,
    open: bool,
    last_ts: f64,
    reply_words: usize,
    written: Written,
    tools: usize,
    files: BTreeSet<String>,
    model: Option<String>,
    sub: bool,
    // Where the line being read starts in the log. What a call or command says is never saved, only where to read it again.
    at: u64,
    commands: HashMap<String, (String, u64)>,
    restoring: HashMap<String, u64>,
    asks: HashMap<String, (f64, Option<Ask>, usize)>,
    t3_prompt: Option<f64>,
    error_at: Option<f64>,
    errored: bool,
    // The last turn came from something a person typed. A background task or subagent finishing, or a hook, can wake the
    // agent after its reply, and what it does then is a turn that starts at that message.
    resumable: bool,
    woke: Option<f64>,
    // A slash command a person typed, until the text its skill or command injects shows the agent has work to do.
    command: Option<(f64, Value, String, u64)>,
    // When the last few messages came in over Remote Control. Claude Code notes the text of one queued in the terminal and
    // leaves it out for these.
    remote: Vec<f64>,
}

impl Turn {
    fn new(path: &Path) -> Turn {
        Turn { folder: cowork_folder(path), started: started_name(path), sub: subagent(path), ..Turn::default() }
    }

    fn kept(&self) -> bool {
        self.open || self.resumable || self.errored || self.t3_prompt.is_some() || self.command.is_some() || !self.commands.is_empty() || !self.restoring.is_empty()
    }

    fn save(&self) -> Value {
        let calls: BTreeMap<&String, u64> = self.commands.iter().map(|(id, (_, at))| (id, *at)).chain(self.restoring.iter().map(|(id, at)| (id, *at))).collect();
        json!({
            "session": self.session, "cwd": self.cwd.as_ref().map(|c| c.to_string_lossy()), "armed": self.armed, "last_ts": self.last_ts,
            "reply_words": self.reply_words, "written": self.written, "tools": self.tools, "files": self.files, "model": self.model, "error_at": self.error_at,
            "errored": self.errored,
            "t3_prompt": self.t3_prompt, "open": self.open, "resumable": self.resumable, "woke": self.woke,
            "remote": self.remote, "asks": self.asks, "calls": calls, "command": self.command.as_ref().map(|c| c.3),
        })
    }

    fn load(path: &Path, v: &Value) -> Turn {
        let mut turn = Turn {
            session: v.get("session").and_then(Value::as_str).unwrap_or_default().to_string(),
            cwd: v.get("cwd").and_then(Value::as_str).map(PathBuf::from),
            armed: v.get("armed").and_then(Value::as_bool).unwrap_or(false),
            open: v.get("open").and_then(Value::as_bool).unwrap_or(true),
            resumable: v.get("resumable").and_then(Value::as_bool).unwrap_or(false),
            woke: v.get("woke").and_then(Value::as_f64),
            remote: v.get("remote").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_f64).collect(),
            asks: v.get("asks").and_then(|a| serde_json::from_value(a.clone()).ok()).unwrap_or_default(),
            last_ts: v.get("last_ts").and_then(Value::as_f64).unwrap_or(0.0),
            reply_words: v.get("reply_words").and_then(Value::as_u64).unwrap_or(0) as usize,
            written: v.get("written").and_then(|w| serde_json::from_value(w.clone()).ok()).unwrap_or_default(),
            tools: v.get("tools").and_then(Value::as_u64).unwrap_or(0) as usize,
            files: v.get("files").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect(),
            model: v.get("model").and_then(Value::as_str).map(str::to_string),
            error_at: v.get("error_at").and_then(Value::as_f64),
            errored: v.get("errored").and_then(Value::as_bool).unwrap_or(false),
            t3_prompt: v.get("t3_prompt").and_then(Value::as_f64),
            ..Turn::new(path)
        };
        for (id, at) in v.get("calls").and_then(Value::as_object).into_iter().flatten() {
            let Some((at, e)) = at.as_u64().and_then(|at| Some((at, tail::line_at(path, at)?))) else { continue };
            for b in e.pointer("/message/content").and_then(Value::as_array).into_iter().flatten().filter(|b| b.get("id").and_then(Value::as_str) == Some(id)) {
                turn.at = at;
                turn.shell_call(b);
            }
        }
        if let Some((at, e)) = v.get("command").and_then(Value::as_u64).and_then(|at| Some((at, tail::line_at(path, at)?))) {
            if let (UserLine::Command(text), Some(ts)) = (user_line(&e), timestamp(&e)) {
                turn.command = Some((ts, e, text, at));
            }
        }
        turn
    }

    // A shell call whose result will matter.
    fn shell_call(&mut self, b: &Value) {
        if !matches!(b.get("name").and_then(Value::as_str), Some("Bash" | "PowerShell")) {
            return;
        }
        if let (Some(id), Some(cmd)) = (b.get("id").and_then(Value::as_str), b.pointer("/input/command").and_then(Value::as_str)) {
            if cmd.contains("commit") {
                work::remember(&mut self.commands, id.to_string(), (cmd.to_string(), self.at));
            }
            if cmd.contains("git") && work::restores_files(cmd) {
                work::remember(&mut self.restoring, id.to_string(), self.at);
            }
        }
    }

    fn start(&self) -> Option<PathBuf> {
        Some(filed_under(self.started.as_deref(), self.cwd.as_ref()?, self.here.as_ref()))
    }

    // An open turn that keeps what belongs to the log rather than the turn.
    fn next(&mut self, session: String) -> Turn {
        Turn {
            session,
            cwd: self.cwd.take(),
            folder: self.folder.take(),
            started: self.started.take(),
            here: self.here.take(),
            at: self.at,
            commands: std::mem::take(&mut self.commands),
            restoring: std::mem::take(&mut self.restoring),
            asks: std::mem::take(&mut self.asks),
            t3_prompt: self.t3_prompt,
            remote: std::mem::take(&mut self.remote),
            resumable: self.resumable,
            open: true,
            ..Turn::default()
        }
    }

    fn close(&mut self, ts: f64, out: &mut Vec<Found>) {
        let ts = self.error_at.take().map_or(ts, |at| at.min(ts));
        self.errored = false;
        if !self.open {
            return;
        }
        self.open = false;
        self.armed = false;
        out.push(Found {
            ts,
            cwd: self.start(),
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
}

// Claude Code writes a session's lines again, same uuid and time, into the file of a session it continues in the
// background or forks with `--fork-session`, and moves a session's file when it enters a worktree. So the uuids of
// lines that reported something are kept, and a line read again sets up its turn but reports nothing.
#[derive(Default)]
struct Seen {
    order: VecDeque<String>,
    ids: HashSet<String>,
}

impl Seen {
    fn add(&mut self, id: &str) {
        if self.ids.insert(id.to_string()) {
            self.order.push_back(id.to_string());
        }
        while self.order.len() > SEEN_CAP {
            if let Some(old) = self.order.pop_front() {
                self.ids.remove(&old);
            }
        }
    }
}

pub struct Claude {
    tail: Tail,
    turns: HashMap<PathBuf, Turn>,
    // A log's lines, where each starts and whether it's an old one read again, from a prompt on until history.jsonl has
    // what it says about that prompt.
    held: HashMap<PathBuf, VecDeque<(u64, Value, bool)>>,
    // The newest line read from each log, by its name in the project's folder. A log that was written again or moved has
    // the older ones once more, and a program that writes one again can give them new uuids.
    read: HashMap<String, f64>,
    cuts: Cuts,
    history: History,
    accounts: Accounts,
    t3: T3Code,
    seen: Seen,
    here: Option<Here>,
    // Set by `start_at`: the first poll reads whole files, of which only what's newer is reported.
    cut: Option<f64>,
}

impl Claude {
    pub fn new(roots: Vec<PathBuf>) -> Claude {
        Claude { accounts: Accounts::new("claudeAgent"), ..Claude::with_t3(roots, T3Code::new(super::t3code::default_dbs())) }
    }

    /// Claude Code inside the WSL distro at `distro`: T3 Code on Windows starts its sessions on Windows.
    pub fn in_wsl(roots: Vec<PathBuf>, distro: PathBuf) -> Claude {
        Claude { here: Some(Arc::new(move |p| windows_path(&distro, p))), ..Claude::without_t3(roots) }
    }

    /// Claude Code on the machine `r`, read from the copy of its logs kept here.
    pub fn on_remote(roots: Vec<PathBuf>, r: Remote) -> Claude {
        Claude { here: Some(Arc::new(move |p| r.local(p))), ..Claude::without_t3(roots) }
    }

    pub fn without_t3(roots: Vec<PathBuf>) -> Claude {
        Claude::with_t3(roots, T3Code::new(Vec::new()))
    }

    pub(super) fn with_t3(roots: Vec<PathBuf>, t3: T3Code) -> Claude {
        Claude {
            history: History::new(&roots),
            tail: Tail::new(roots, "jsonl", skip).telling(),
            read: HashMap::new(),
            cuts: Cuts::default(),
            turns: HashMap::new(),
            held: HashMap::new(),
            accounts: Accounts::none(),
            t3,
            seen: Seen::default(),
            here: None,
            cut: None,
        }
    }

    fn poll_at(&mut self, now: f64) -> Vec<Found> {
        let mut out = Vec::new();
        for home in self.accounts.changed() {
            if self.tail.join(home.join("projects")) {
                self.history.join(&home);
            }
        }
        let (turns, held, last, t3, seen, here) = (&mut self.turns, &mut self.held, &mut self.read, &mut self.t3, &mut self.seen, &self.here);
        let cuts = &mut self.cuts;
        self.tail.poll_lines_at(|path, line, at, part| {
            let Ok(e) = serde_json::from_str::<Value>(line) else { return };
            // `/branch` copies a session's lines into a new one, each saying what it was forked from. Skipping them
            // also covers copies of lines reported too long ago to still be in `seen`.
            if e.get("forkedFrom").is_some() {
                return;
            }
            let turn = turns.entry(path.to_path_buf()).or_insert_with(|| Turn { here: here.clone(), ..Turn::new(path) });
            if cuts.begins(path, part) {
                // A line still held is read again with the rest.
                held.remove(path);
                cuts.set(path, last.get(&log_name(path)).copied().unwrap_or(if let Part::Again(polled) = part { polled } else { 0.0 }));
            }
            let old = timestamp(&e).is_some_and(|ts| cuts.old(path, ts));
            // From before Kairos, so not even its turn is known.
            if old && !last.contains_key(&log_name(path)) {
                return;
            }
            if let Some(lines) = held.get_mut(path) {
                lines.push_back((at, e, old));
            } else if !old && (sdk_prompt(turn, &e).is_some() || just_typed(turn, &e, now).is_some()) {
                held.insert(path.to_path_buf(), VecDeque::from([(at, e, old)]));
            } else {
                read(turn, path, &e, (at, old), false, t3, (last, seen), &mut out);
            }
        });
        self.cuts.polled();
        self.turns.retain(|p, _| p.exists());
        self.held.retain(|p, _| p.exists());
        // After the transcripts, so a prompt just read finds its history line.
        self.history.refresh();
        let (turns, history, last, t3, seen, here) = (&mut self.turns, &self.history, &mut self.read, &mut self.t3, &mut self.seen, &self.here);
        for (path, lines) in &mut self.held {
            let turn = turns.entry(path.clone()).or_insert_with(|| Turn { here: here.clone(), ..Turn::new(path) });
            while let Some((at, e, old)) = lines.pop_front() {
                if just_typed(turn, &e, now).is_some_and(|(session, ts)| !history.typed(session, ts)) {
                    lines.push_front((at, e, old));
                    break;
                }
                let typed = match sdk_prompt(turn, &e) {
                    Some((session, ts)) => match history.typed(session, ts) {
                        false if now - ts < PROOF_WAIT => {
                            lines.push_front((at, e, old));
                            break;
                        }
                        typed => typed,
                    },
                    None => false,
                };
                read(turn, path, &e, (at, old), typed, t3, (last, seen), &mut out);
            }
        }
        self.held.retain(|_, lines| !lines.is_empty());
        self.read.retain(|_, ts| now - *ts < READ_KEPT);
        for turn in self.turns.values_mut() {
            if let Some(at) = turn.error_at.filter(|at| now - at >= ERROR_WAIT) {
                turn.close(at, &mut out);
                turn.errored = true;
            }
        }
        self.history.attach(&mut out);
        if let Some(t) = self.cut.take() {
            out.retain(|f| f.ts > t);
        }
        out.sort_by(|a, b| a.ts.total_cmp(&b.ts));
        out
    }
}

#[allow(clippy::too_many_arguments)]
fn read(turn: &mut Turn, path: &Path, e: &Value, (at, old): (u64, bool), typed: bool, t3: &mut T3Code, (last, seen): (&mut HashMap<String, f64>, &mut Seen), out: &mut Vec<Found>) {
    let id = e.get("uuid").and_then(Value::as_str);
    let from = out.len();
    turn.at = at;
    feed(turn, e, typed, t3, out);
    if let Some(ts) = timestamp(e) {
        let to = last.entry(log_name(path)).or_insert(ts);
        *to = to.max(ts);
    }
    match id {
        _ if old => out.truncate(from),
        Some(id) if seen.ids.contains(id) => out.truncate(from),
        Some(id) if out.len() > from => seen.add(id),
        _ => {}
    }
}

fn sdk(e: &Value) -> bool {
    e.get("entrypoint").and_then(Value::as_str).is_some_and(|p| p.starts_with("sdk"))
}

// sdk-cli (`claude -p`), sdk-ts and sdk-py mark sessions programs drive, but a person can set `CLAUDE_CODE_ENTRYPOINT`
// on a session they type in.
fn sdk_prompt<'a>(turn: &Turn, e: &'a Value) -> Option<(&'a str, f64)> {
    if !sdk(e) {
        return None;
    }
    prompt_line(turn, e)
}

// A prompt from Claude Code's own prompt box that's too new for its history line, which says what was pasted, to be there.
fn just_typed<'a>(turn: &Turn, e: &'a Value, now: f64) -> Option<(&'a str, f64)> {
    if e.get("entrypoint").and_then(Value::as_str) != Some("cli") {
        return None;
    }
    prompt_line(turn, e).filter(|(_, ts)| (0.0..HISTORY_LAG).contains(&(now - ts)))
}

fn prompt_line<'a>(turn: &Turn, e: &'a Value) -> Option<(&'a str, f64)> {
    if turn.sub || e.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    if !matches!(user_line(e), UserLine::Prompt(_)) {
        return None;
    }
    Some((e.get("sessionId").and_then(Value::as_str).unwrap_or_default(), timestamp(e)?))
}

// Whether T3 Code's store says a person typed the prompt T3 Code handed to Claude Code on this line. `None` off T3 Code or
// when the store doesn't show it.
fn t3_typed(turn: &mut Turn, e: &Value, text: &str, ts: f64, t3: &mut T3Code) -> Option<bool> {
    if e.get("entrypoint").and_then(Value::as_str) != Some("t3-code") {
        return None;
    }
    if woke_thread(text) {
        return Some(false);
    }
    let session = e.get("sessionId").and_then(Value::as_str).unwrap_or_default();
    let before = turn.t3_prompt.replace(ts);
    t3.typed(session, before, ts)
}

// Edit tools (and shell commands, as `bashEditDiff`) put the patch in `toolUseResult`; a commit is a Bash call whose own output printed the sha.
fn agent_work(turn: &mut Turn, e: &Value, ts: f64, cwd: Option<&Path>, out: &mut Vec<Found>) {
    let ty = e.get("type").and_then(Value::as_str);
    let blocks = e.pointer("/message/content").and_then(Value::as_array).into_iter().flatten();
    let session = e.get("sessionId").and_then(Value::as_str).unwrap_or(&turn.session).to_string();
    for b in blocks {
        match (ty, b.get("type").and_then(Value::as_str)) {
            (Some("assistant"), Some("tool_use")) => turn.shell_call(b),
            (Some("user"), Some("tool_result")) => {
                let failed = b.get("is_error").and_then(Value::as_bool) == Some(true);
                let result = e.get("toolUseResult");
                let id = b.get("tool_use_id").and_then(Value::as_str);
                let restored = id.is_some_and(|id| turn.restoring.remove(id).is_some());
                // changedFiles/moreFiles carry no hunks, so those paths have no counts.
                let shell_edits = result.filter(|_| !restored).and_then(|r| r.pointer("/bashEditDiff/files")).and_then(Value::as_array).into_iter().flatten();
                for f in shell_edits {
                    if let (Some(path), Some(hunks)) = (f.get("filePath").and_then(Value::as_str), f.get("hunks").and_then(Value::as_array)) {
                        let lines = hunks.iter().flat_map(|h| h.get("lines").and_then(Value::as_array).into_iter().flatten()).filter_map(Value::as_str);
                        work::edit(ts, cwd, &session, path, work::hunk_counts(lines), out);
                    }
                }
                if let Some((cmd, _)) = id.and_then(|id| turn.commands.remove(id)) {
                    let stdout = result.and_then(|r| r.get("stdout")).and_then(Value::as_str);
                    let text = stdout.map(str::to_string).or_else(|| failed.then(|| result_text(b)).flatten());
                    let ended = result.is_some_and(|r| r.get("interrupted").and_then(Value::as_bool) != Some(true) && r.get("backgroundTaskId").is_none());
                    work::commits(ts, cwd, &session, &cmd, text.as_deref().unwrap_or(""), !failed && ended, out);
                } else if let (false, Some(r)) = (failed, result.filter(|r| r.is_object())) {
                    let Some(path) = r.get("filePath").and_then(Value::as_str) else { continue };
                    let counts = match r.get("structuredPatch").and_then(Value::as_array) {
                        Some(hunks) if !hunks.is_empty() => work::hunk_counts(
                            hunks.iter().flat_map(|h| h.get("lines").and_then(Value::as_array).into_iter().flatten()).filter_map(Value::as_str),
                        ),
                        Some(_) if r.get("type").and_then(Value::as_str) == Some("create") => {
                            (r.get("content").and_then(Value::as_str).map_or(0, work::line_count), 0)
                        }
                        _ => continue,
                    };
                    work::edit(ts, cwd, &session, path, counts, out);
                }
            }
            _ => {}
        }
    }
}

// A program that runs Claude Code can let a call through by itself, and unless it says so Claude Code writes it down as the
// person's (`decisionClassification` in the Agent SDK). Nobody reads a prompt and answers it this fast.
const ANSWER_MIN: f64 = 0.5;

// The person answering the agent: the tool_use is the ask, the tool_result with its id is the answer. Questions and plans are
// asks themselves; any other tool call counts only if the person was shown a permission prompt for it (`config` decided it).
fn answered(turn: &mut Turn, e: &Value, ts: f64, t3: &T3Code, out: &mut Vec<Found>) {
    if sdk(e) && !turn.open {
        return;
    }
    let ty = e.get("type").and_then(Value::as_str);
    let session = e.get("sessionId").and_then(Value::as_str).unwrap_or(&turn.session).to_string();
    let source = e.pointer("/permissionDecision/source").and_then(Value::as_str);
    let blocks = e.pointer("/message/content").and_then(Value::as_array).into_iter().flatten();
    for b in blocks {
        match (ty, b.get("type").and_then(Value::as_str)) {
            (Some("assistant"), Some("tool_use")) => {
                let Some(id) = b.get("id").and_then(Value::as_str) else { continue };
                let ask = match b.get("name").and_then(Value::as_str) {
                    Some("AskUserQuestion") => Some(Ask::Question),
                    Some("ExitPlanMode") => Some(Ask::Plan),
                    _ => None,
                };
                let shown = b.get("input").map_or(0, |i| shown_words(b.get("name").and_then(Value::as_str), i));
                work::remember(&mut turn.asks, id.to_string(), (ts, ask, shown));
            }
            (Some("user"), Some("tool_result")) => {
                let Some(id) = b.get("tool_use_id").and_then(Value::as_str) else { continue };
                let Some((asked, ask, shown_words)) = turn.asks.remove(id) else { continue };
                if ts - asked < ANSWER_MIN {
                    continue;
                }
                let user = source.map(|s| s.starts_with("user_"));
                let why = match (ask, user) {
                    (Some(_), Some(false)) | (None, Some(false) | None) => continue,
                    (Some(why), _) => why,
                    (None, Some(true)) => Ask::Permission,
                };
                let in_t3 = e.get("entrypoint").and_then(Value::as_str) == Some("t3-code");
                if in_t3 && why != Ask::Question && t3.asked(id) == Some(false) {
                    continue;
                }
                let answer_words = match why {
                    Ask::Question => e.pointer("/toolUseResult/answers").map_or(0, |a| string_words(a, usize::MAX)),
                    _ => result_text(b).map_or(0, |t| typed_rejection(&t)),
                };
                let kind = Kind::Answered { session: session.clone(), asked, why, shown_words, answer_words };
                out.push(Found { ts, cwd: turn.start(), kind });
            }
            _ => {}
        }
    }
}

// What the agent put in front of the person: every question, header and option of a question, the plan, or whatever a
// permission prompt shows of the call (capped; a prompt for a long file write is not read in full).
fn shown_words(tool: Option<&str>, input: &Value) -> usize {
    let text = |v: Option<&Value>| v.and_then(Value::as_str).map_or(0, words);
    match tool {
        Some("AskUserQuestion") => input
            .get("questions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|q| {
                let options = q.get("options").and_then(Value::as_array).into_iter().flatten();
                text(q.get("question")) + text(q.get("header")) + options.map(|o| text(o.get("label")) + text(o.get("description"))).sum::<usize>()
            })
            .sum(),
        Some("ExitPlanMode") => text(input.get("plan")),
        _ => string_words(input, SHOWN_CAP),
    }
}

// What the person typed while turning down a plan or a tool call.
fn typed_rejection(result: &str) -> usize {
    let said = result.strip_prefix("The user doesn't want to").and_then(|r| r.split_once("the user said:\n"));
    said.map_or(0, |(_, said)| words(said.split("\n\nNote: The user").next().unwrap_or_default()))
}

fn result_text(block: &Value) -> Option<String> {
    match block.get("content")? {
        Value::String(s) => Some(s.clone()),
        Value::Array(a) => Some(a.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n")),
        _ => None,
    }
}

fn feed(turn: &mut Turn, e: &Value, typed: bool, t3: &mut T3Code, out: &mut Vec<Found>) {
    let sidechain = turn.sub || e.get("isSidechain").and_then(Value::as_bool) == Some(true);
    let Some(ts) = timestamp(e) else { return };
    let cwd = match e.get("cwd").and_then(Value::as_str) {
        Some(c) => Some(turn.folder.clone().unwrap_or_else(|| PathBuf::from(c))),
        None => turn.cwd.clone(),
    };
    agent_work(turn, e, ts, cwd.as_deref(), out);
    if sidechain {
        return;
    }
    // Read while running, the turn is closed by now. Catching up reads the error and the carry-on in one poll.
    if let Some(at) = turn.error_at.filter(|at| ts - at >= ERROR_WAIT) {
        turn.close(at, out);
        turn.errored = true;
    }
    turn.cwd = cwd;
    answered(turn, e, ts, t3, out);
    let ty = e.get("type").and_then(Value::as_str).unwrap_or("");
    if ty == "queue-operation" && e.get("operation").and_then(Value::as_str) == Some("enqueue") && e.get("content").is_none() {
        turn.remote.push(ts);
        turn.remote.drain(..turn.remote.len().saturating_sub(REMOTE_KEPT));
        return;
    }
    match user_line(e) {
        UserLine::Prompt(text) => {
            let last = turn.last_ts;
            turn.close(last.min(ts), out);
            turn.woke = None;
            turn.command = None;
            if sdk(e) && !typed && sent_from(turn, e, ts).is_none() {
                turn.resumable = false;
                return;
            }
            if t3_typed(turn, e, &text, ts, t3) == Some(false) {
                if woke_thread(&text) {
                    wake(turn, ts);
                } else {
                    turn.resumable = false;
                }
                return;
            }
            start(turn, e, &text, ts, ts, out);
            return;
        }
        UserLine::Interrupt => {
            turn.close(ts, out);
            turn.woke = None;
            turn.command = None;
            return;
        }
        UserLine::Wake => wake(turn, ts),
        UserLine::Command(text) => {
            turn.command = (!turn.open && !sdk(e) && e.get("entrypoint").and_then(Value::as_str) != Some("t3-code")).then(|| (ts, e.clone(), text, turn.at));
        }
        UserLine::Injected => match turn.command.take().filter(|c| ts - c.0 <= COMMAND_WAIT) {
            Some((at, c, text, _)) => start(turn, &c, &text, at, ts, out),
            None => wake(turn, ts),
        },
        UserLine::Other => {}
    }
    if ty == "attachment" {
        if let Some((text, human)) = queued_prompt(e) {
            let store = t3_typed(turn, e, &text, ts, t3);
            if store == Some(false) || (!human && store != Some(true)) {
                turn.errored = false;
                return;
            }
            out.push(prompt(turn, e, &unwrap_pastes(&text), ts, None, "/attachment/origin/kind"));
        }
        return;
    }
    let error = e.get("isApiErrorMessage").and_then(Value::as_bool) == Some(true);
    let synthetic = e.pointer("/message/model").and_then(Value::as_str) == Some("<synthetic>");
    let carried = ty == "assistant" && !error && !synthetic;
    if ty == "assistant" && !turn.open {
        turn.command = None;
        let woke = turn.woke.take().filter(|at| carried && ts - at <= WAKE_WAIT);
        if woke.is_some() || (carried && turn.errored) {
            let session = e.get("sessionId").and_then(Value::as_str).map_or_else(|| std::mem::take(&mut turn.session), str::to_string);
            *turn = turn.next(session);
            out.push(Found { ts: woke.unwrap_or(ts), cwd: turn.start(), kind: Kind::AgentStart { session: turn.session.clone() } });
        }
    }
    if !turn.open {
        return;
    }
    match ty {
        "assistant" => {
            turn.last_ts = ts;
            if error {
                turn.error_at = Some(ts);
                return;
            }
            turn.error_at = None;
            let msg = e.get("message");
            if let Some(m) = msg.and_then(|m| m.get("model")).and_then(Value::as_str) {
                if !m.is_empty() && m != "<synthetic>" {
                    turn.model = Some(m.to_string());
                }
            }
            let blocks = msg.and_then(|m| m.get("content")).and_then(Value::as_array);
            for b in blocks.into_iter().flatten() {
                match b.get("type").and_then(Value::as_str) {
                    Some("tool_use") => {
                        if turn.armed {
                            turn.armed = false;
                            out.push(Found {
                                ts,
                                cwd: turn.start(),
                                kind: Kind::AgentStart { session: turn.session.clone() },
                            });
                        }
                        turn.tools += 1;
                        let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                        if matches!(name, "Edit" | "Write" | "MultiEdit" | "NotebookEdit") {
                            let input = b.get("input");
                            if let Some(p) = ["file_path", "notebook_path"]
                                .iter()
                                .find_map(|k| input.and_then(|i| i.get(*k)).and_then(Value::as_str))
                            {
                                turn.files.insert(p.to_string());
                            }
                        }
                    }
                    Some("text") => {
                        let n = b.get("text").and_then(Value::as_str).map_or(0, words);
                        turn.reply_words += n;
                        turn.written.add(ts, n);
                    }
                    _ => {}
                }
            }
            // Claude Code writes each block of a message on its own line, all with the message's stop_reason, and the
            // thinking comes first: ending the turn there would lose the reply that follows it.
            let thinking_only = blocks.is_some_and(|list| {
                !list.is_empty() && list.iter().all(|b| matches!(b.get("type").and_then(Value::as_str), Some("thinking" | "redacted_thinking")))
            });
            if msg.and_then(|m| m.get("stop_reason")).and_then(Value::as_str) == Some("end_turn") && !thinking_only {
                turn.close(ts, out);
            }
        }
        "user" => turn.last_ts = ts,
        "system" => {
            if matches!(e.get("subtype").and_then(Value::as_str), Some("turn_duration" | "stop_hook_summary")) {
                // Claude Code often ends a turn right after an API error, and the agent can still carry on (after `/login`).
                let errored = turn.error_at.is_some();
                turn.close(ts, out);
                turn.errored = errored;
            }
        }
        _ => {}
    }
}

// A message that wakes the agent after its reply starts a turn when the model answers it, if a person's prompt came before.
fn wake(turn: &mut Turn, ts: f64) {
    turn.command = None;
    if !turn.open && turn.resumable {
        turn.woke = Some(ts);
    }
}

fn prompt(turn: &Turn, e: &Value, text: &str, ts: f64, sent: Option<f64>, origin: &str) -> Found {
    let session = e.get("sessionId").and_then(Value::as_str).unwrap_or_default().to_string();
    let (words, pasted) = prompt_stats(text);
    let shape = Some(prompt_shape(text));
    let text_hash = prompt_hash(&session, text);
    let sent_from = sent_from(turn, e, ts);
    let via = typed_in_desktop(e, origin).filter(|_| sent_from.is_none());
    Found {
        ts,
        cwd: turn.start(),
        kind: Kind::Prompt { words, pasted, model: None, session, shape, version: version(e), via, permissions: permissions(e), text_hash, sent, sent_from },
    }
}

// A prompt a person typed opens a turn; the agent's first tool call says it began.
fn start(turn: &mut Turn, e: &Value, text: &str, ts: f64, seen: f64, out: &mut Vec<Found>) {
    let session = e.get("sessionId").and_then(Value::as_str).unwrap_or_default().to_string();
    *turn = Turn { armed: true, last_ts: seen, resumable: true, ..turn.next(session) };
    out.push(prompt(turn, e, text, ts, sent_at(e, ts), "/origin/kind"));
}

// A prompt typed while the agent was still running gets folded into the running turn.
fn permissions(e: &Value) -> Option<Permissions> {
    Some(match e.get("permissionMode")?.as_str()? {
        "default" => Permissions::Default,
        "acceptEdits" => Permissions::AcceptEdits,
        "plan" => Permissions::Plan,
        "auto" => Permissions::Auto,
        "dontAsk" => Permissions::DontAsk,
        "bypassPermissions" => Permissions::BypassPermissions,
        _ => return None,
    })
}

fn version(e: &Value) -> Option<String> {
    e.get("version").and_then(Value::as_str).map(str::to_string)
}

// A prompt typed while the agent works waits in Claude Code's queue and is logged when it's delivered, with when it was sent.
fn sent_at(e: &Value, ts: f64) -> Option<f64> {
    e.get("sentAtMs").and_then(Value::as_f64).map(|ms| ms / 1000.0).filter(|&s| s < ts)
}

// Claude desktop names itself in `entrypoint` (`-3p` when it runs on a gateway) and marks what a person typed with origin "human".
fn typed_in_desktop(e: &Value, origin: &str) -> Option<App> {
    let desktop = matches!(e.get("entrypoint").and_then(Value::as_str), Some("claude-desktop" | "claude-desktop-3p"));
    (desktop && e.pointer(origin).and_then(Value::as_str) == Some("human")).then_some(App::ClaudeDesktop)
}

// A session the desktop app runs names the Claude app a prompt was sent from. One in a terminal doesn't, but a message
// that came in over Remote Control never runs as a slash command, and one sent while the agent worked was queued without
// its text.
fn sent_from(turn: &Turn, e: &Value, ts: f64) -> Option<SentFrom> {
    let text = |p: &str| e.pointer(p).and_then(Value::as_str);
    match text("/clientPlatform").or_else(|| text("/attachment/clientPlatform")) {
        Some("ios" | "android") => return Some(SentFrom::Phone),
        Some("web_claude_ai") => return Some(SentFrom::Web),
        Some(_) => return None,
        None => {}
    }
    if text("/entrypoint") != Some("cli") {
        return None;
    }
    let remote = if text("/attachment/type") == Some("queued_command") {
        text("/attachment/origin/kind") == Some("human") && turn.remote.iter().any(|at| (at - ts).abs() < 0.01)
    } else {
        text("/origin/kind") == Some("human") && e.get("queueSkipSlashCommands").and_then(Value::as_bool) == Some(true)
    };
    remote.then_some(SentFrom::Other)
}

// A prompt sent while the agent worked, and whether its line says a person typed it. T3 Code's carry no origin, so only
// its store can say. With an image the prompt is a list of blocks.
fn queued_prompt(e: &Value) -> Option<(String, bool)> {
    let a = e.get("attachment")?;
    if a.get("type").and_then(Value::as_str) != Some("queued_command") || a.get("commandMode").and_then(Value::as_str) != Some("prompt") {
        return None;
    }
    let human = match a.pointer("/origin/kind").and_then(Value::as_str) {
        Some("human") => true,
        Some(_) => return None,
        None if e.get("entrypoint").and_then(Value::as_str) == Some("t3-code") => false,
        None => return None,
    };
    let text = match a.get("prompt")? {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" "),
        _ => return None,
    };
    Some((text, human))
}

impl Source for Claude {
    fn health(&mut self) -> super::Health {
        self.tail.health()
    }

    fn harness(&self) -> &'static str {
        "claude-code"
    }

    fn name(&self) -> &'static str {
        "claude_code"
    }

    fn poll(&mut self) -> Vec<Found> {
        self.poll_at(super::tail::now())
    }

    fn state(&self) -> Value {
        let mut state = self.tail.state();
        if let Some(m) = state.as_object_mut() {
            m.insert("seen".into(), json!(self.seen.order));
            m.insert("read".into(), json!(self.read));
            let open: Map<String, Value> =
                self.turns.iter().filter(|(_, t)| t.kept()).map(|(p, t)| (p.to_string_lossy().into_owned(), t.save())).collect();
            m.insert("turns".into(), Value::Object(open));
        }
        tail::read_again_from(&mut state, self.held.iter().filter_map(|(p, lines)| Some((p.as_path(), lines.front()?.0))));
        state
    }

    fn start_at(&mut self, t: f64) {
        self.tail.start_at(t);
        self.cut = Some(t);
        self.t3.read_all();
    }

    fn restore(&mut self, state: &Value) {
        self.tail.restore(state);
        for config in self.tail.joined().iter().filter_map(|r| r.parent()) {
            self.history.join(config);
        }
        for id in state.get("seen").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            self.seen.add(id);
        }
        self.read = state.get("read").and_then(|r| serde_json::from_value(r.clone()).ok()).unwrap_or_default();
        for (p, t) in state.get("turns").and_then(Value::as_object).into_iter().flatten() {
            let path = PathBuf::from(p);
            let turn = Turn { here: self.here.clone(), ..Turn::load(&path, t) };
            self.turns.insert(path, turn);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(lines: &[&str]) -> Vec<Found> {
        let mut t = Turn::default();
        let mut out = Vec::new();
        for l in lines {
            feed(&mut t, &serde_json::from_str(l).unwrap(), false, &mut T3Code::new(Vec::new()), &mut out);
        }
        out
    }

    const P: &str = r#"{"type":"user","sessionId":"s1","cwd":"/w/p","version":"2.1.330","timestamp":"2026-11-19T10:00:00Z","message":{"role":"user","content":"please fix the failing parser test now"}}"#;
    const TOOL: &str = r#"{"type":"assistant","timestamp":"2026-11-19T10:00:05Z","message":{"model":"claude-opus-5-5","stop_reason":"tool_use","content":[{"type":"tool_use","name":"Edit","input":{"file_path":"/w/p/a.rs"}}]}}"#;
    const RES: &str = r#"{"type":"user","timestamp":"2026-11-19T10:00:06Z","message":{"role":"user","content":[{"type":"tool_result","content":"ok"}]}}"#;
    const DONE: &str = r#"{"type":"assistant","timestamp":"2026-11-19T10:01:00Z","message":{"model":"claude-opus-5-5","stop_reason":"end_turn","content":[{"type":"text","text":"Fixed it in a.rs."}]}}"#;
    const DUR: &str = r#"{"type":"system","subtype":"turn_duration","timestamp":"2026-11-19T10:01:01Z"}"#;

    #[test]
    fn a_session_in_another_config_folder_names_that_folder() {
        let home = std::env::temp_dir().join(format!("kairos-claude-dirs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        for (dir, session) in [(".claude", "main"), (".claude-work", "work"), (".claude-old", "old"), (".config", "other")] {
            let project = home.join(dir).join("projects/-w-p");
            std::fs::create_dir_all(&project).unwrap();
            std::fs::write(project.join(format!("{session}.jsonl")), "").unwrap();
        }
        let usual = home.join(".claude");
        assert_eq!(other_config_dir_in(&home, &usual, "work"), Some(home.join(".claude-work")));
        assert_eq!(other_config_dir_in(&home, &usual, "main"), None, "wakatime-cli reads this one anyway");
        assert_eq!(other_config_dir_in(&home, &usual, "other"), None, "not a Claude Code folder");
        assert_eq!(other_config_dir_in(&home, &usual, "gone"), None);
        assert_eq!(other_config_dir_in(&home, &usual, "../../.claude-work/projects/-w-p/work"), None);
        assert_eq!(other_config_dir_in(&home, &home.join(".claude-work"), "main"), Some(usual), "kairosd itself was pointed at another");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_prompt_keeps_the_permission_mode_only_when_it_is_a_known_name() {
        let with = |mode: &str| P.replacen(r#""cwd""#, &format!(r#""permissionMode":"{mode}","cwd""#), 1);
        let mode = |line: &str| match &run(&[line])[0].kind {
            Kind::Prompt { permissions, .. } => *permissions,
            k => panic!("{k:?}"),
        };
        assert_eq!(mode(&with("auto")), Some(Permissions::Auto));
        assert_eq!(mode(&with("bypassPermissions")), Some(Permissions::BypassPermissions));
        assert_eq!(mode(&with("acceptEdits")), Some(Permissions::AcceptEdits));
        assert_eq!(mode(&with("my own words")), None);
        assert_eq!(mode(P), None);
        let line = serde_json::to_string(&crate::event::Event::new(1.0, None, run(&[with("dontAsk").as_str()])[0].kind.clone())).unwrap();
        assert!(line.contains(r#""permissions":"dont_ask""#), "{line}");
    }

    #[test]
    fn a_turn_becomes_prompt_start_done() {
        let out = run(&[P, TOOL, RES, DONE, DUR]);
        let kinds: Vec<&str> = out.iter().map(|f| f.kind.name()).collect();
        assert_eq!(kinds, ["prompt", "agent_start", "reply_done"]);
        assert_eq!(out[0].cwd.as_deref(), Some(Path::new("/w/p")));
        assert!(matches!(&out[0].kind, Kind::Prompt { version: Some(v), .. } if v == "2.1.330"));
        match &out[2].kind {
            Kind::ReplyDone { reply_words, tools, files_changed, model, .. } => {
                assert_eq!((*reply_words, *tools, *files_changed), (4, 1, 1));
                assert_eq!(model.as_deref(), Some("claude-opus-5-5"));
            }
            k => panic!("{k:?}"),
        }
        assert_eq!(out[2].ts - out[0].ts, 60.0);
    }

    #[test]
    fn a_thinking_line_does_not_end_the_turn_before_the_reply_text() {
        let think = r#"{"type":"assistant","timestamp":"2026-11-19T10:00:57Z","message":{"model":"claude-opus-5-5","stop_reason":"end_turn","content":[{"type":"thinking","thinking":"","signature":"x"}]}}"#;
        let text = r#"{"type":"assistant","timestamp":"2026-11-19T10:01:03Z","message":{"model":"claude-opus-5-5","stop_reason":"end_turn","content":[{"type":"text","text":"It was the parser, fixed in a.rs and tested."}]}}"#;
        let out = run(&[P, think, text, DUR]);
        let kinds: Vec<&str> = out.iter().map(|f| f.kind.name()).collect();
        assert_eq!(kinds, ["prompt", "reply_done"]);
        match &out[1].kind {
            Kind::ReplyDone { reply_words, .. } => assert_eq!(*reply_words, 9),
            k => panic!("{k:?}"),
        }
        assert_eq!(out[1].ts - out[0].ts, 63.0, "done when the text came, not the thinking");
        let out = run(&[P, think, DUR]);
        assert_eq!(out.last().map(|f| (f.kind.name(), f.ts - out[0].ts)), Some(("reply_done", 61.0)), "a turn of only thinking ends at turn_duration");
    }

    #[test]
    fn prompt_typed_mid_turn_counts_without_closing_the_turn() {
        let q = r#"{"type":"attachment","sessionId":"s1","timestamp":"2026-11-19T10:00:07Z","attachment":{"type":"queued_command","prompt":"also update the docs please","commandMode":"prompt","origin":{"kind":"human"}}}"#;
        let out = run(&[P, TOOL, RES, q, DONE]);
        let kinds: Vec<&str> = out.iter().map(|f| f.kind.name()).collect();
        assert_eq!(kinds, ["prompt", "agent_start", "prompt", "reply_done"]);
    }

    #[test]
    fn interrupted_turn_closes_when_next_prompt_arrives() {
        let p2 = P.replace("10:00:00", "10:02:00");
        let out = run(&[P, TOOL, RES, &p2]);
        let kinds: Vec<&str> = out.iter().map(|f| f.kind.name()).collect();
        assert_eq!(kinds, ["prompt", "agent_start", "reply_done", "prompt"]);
        assert_eq!(out[2].ts, out[1].ts + 1.0);
    }

    #[test]
    fn esc_closes_the_turn_where_it_was_pressed_and_nothing_left_over_closes_the_next() {
        let int = |text: &str| {
            format!(r#"{{"type":"user","sessionId":"s1","cwd":"/w/p","timestamp":"2026-11-19T10:00:30Z","message":{{"role":"user","content":[{{"type":"text","text":"{text}"}}]}}}}"#)
        };
        let late = DUR.replace("10:01:01", "10:00:31");
        let p2 = P.replace("10:00:00", "10:02:00");
        let tool2 = TOOL.replace("10:00:05", "10:02:05");
        for text in ["[Request interrupted by user]", "[Request interrupted by user for tool use]"] {
            let out = run(&[P, TOOL, RES, &int(text), &late, &p2, &tool2]);
            let kinds: Vec<&str> = out.iter().map(|f| f.kind.name()).collect();
            assert_eq!(kinds, ["prompt", "agent_start", "reply_done", "prompt", "agent_start"], "{text}");
            assert_eq!(out[2].ts - out[0].ts, 30.0);
        }
        let quoted = P.replace("please fix the failing parser test now", "why does it say [Request interrupted by user] here");
        let out = run(&[P, TOOL, &quoted]);
        let kinds: Vec<&str> = out.iter().map(|f| f.kind.name()).collect();
        assert_eq!(kinds, ["prompt", "agent_start", "reply_done", "prompt"], "a prompt that mentions the marker is a prompt");
    }

    #[test]
    fn what_the_vs_code_panel_adds_to_a_prompt_counts_for_nothing() {
        let line = |blocks: &str| {
            format!(r#"{{"type":"user","sessionId":"s1","cwd":"/w/p","timestamp":"2026-11-19T10:00:00Z","message":{{"role":"user","content":[{blocks}]}}}}"#)
        };
        let typed = r#"{"type":"text","text":"please fix the failing parser test now"}"#;
        let opened = r#"{"type":"text","text":"<ide_opened_file>The user opened the file /w/p/src/a.rs in the IDE. This may or may not be related to the current task.</ide_opened_file>"}"#;
        let selected = r#"{"type":"text","text":"<ide_selection>The user selected the lines 3 to 5 from /w/p/src/a.rs:\nfn a() {\n}\n\nThis may or may not be related to the current task.</ide_selection>"}"#;
        let get = |l: &str| match &run(&[l])[0].kind {
            Kind::Prompt { words, shape, text_hash, .. } => (*words, shape.clone(), text_hash.clone()),
            k => panic!("{k:?}"),
        };
        let plain = get(&line(typed));
        assert_eq!(plain.0, 7);
        assert_eq!(get(&line(&format!("{typed},{opened}"))), plain);
        assert_eq!(get(&line(&format!("{typed},{selected}"))), plain);
        assert_eq!(get(&line(&format!("{opened},{typed},{selected}"))), plain);
        let browser = r#"{"type":"text","text":"<browser_instruction>Use the browser tools to check the page the user has open.</browser_instruction>"}"#;
        assert_eq!(get(&line(&format!("{browser},{typed}"))), plain);
        let t3 = r#"{"type":"text","text":"please fix the failing parser test now\n\n<t3_context version=\"1\">\n<context kind=\"terminal\">the last lines of the terminal the person attached</context>\n</t3_context>"}"#;
        assert_eq!(get(&line(t3)).0, 7, "T3 Code's context block");
        let lookalike = r#"{"type":"text","text":"please fix the <t3_contextual> parser test now"}"#;
        assert_eq!(get(&line(lookalike)).0, 7, "only the tag itself");
    }

    #[test]
    fn a_paste_counts_without_the_tags_claude_code_puts_around_it() {
        let text = r#"this is the log, can you look? \n\n<pasted_content id=\"05e3\">\n$ python hello.py\nhello kairos\n</pasted_content id=\"05e3\">\n"#;
        let out = run(&[&P.replace("please fix the failing parser test now", text)]);
        let Kind::Prompt { words, .. } = &out[0].kind else { panic!("{out:?}") };
        assert_eq!(*words, 7 + 5);
        assert_eq!(unwrap_pastes("a \n\n<pasted_content id=\"1f\">\nx\ny\n</pasted_content id=\"1f\">\nb"), "a x\ny\nb");
        let typed = "see <pasted_content id=\"no such\"> here";
        assert_eq!(unwrap_pastes(typed), typed);
    }

    #[test]
    fn tail_skips_history_then_reads_appends() {
        let dir = std::env::temp_dir().join(format!("kairos-claude-src-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("proj")).unwrap();
        let f = dir.join("proj/s1.jsonl");
        std::fs::write(&f, format!("{P}\n{TOOL}\n")).unwrap();
        let mut src = Claude::new(vec![dir.clone()]);
        assert!(src.poll().is_empty());
        let mut text = std::fs::read_to_string(&f).unwrap();
        text.push_str(&format!("{}\n{RES}\n{DONE}", P.replace("10:00:00", "10:05:00")));
        std::fs::write(&f, &text).unwrap();
        let kinds: Vec<&str> = src.poll().iter().map(|f| f.kind.name()).collect();
        assert_eq!(kinds, ["prompt"]);
        std::fs::write(&f, format!("{text}\n")).unwrap();
        let kinds: Vec<&str> = src.poll().iter().map(|f| f.kind.name()).collect();
        assert_eq!(kinds, ["reply_done"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_store_found_late_reads_what_came_after_it_was_last_seen_missing() {
        let dir = std::env::temp_dir().join(format!("kairos-claude-late-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("proj")).unwrap();
        let at_time = |line: &str, ts: &str| line.replace("10:00:00", ts);
        std::fs::write(dir.join("proj/s1.jsonl"), format!("{P}\n{TOOL}\n{RES}\n{DONE}\n{}\n", at_time(P, "10:05:00"))).unwrap();
        let old = dir.join("proj/s2.jsonl");
        let s2 = P.replace("\"s1\"", "\"s2\"");
        std::fs::write(&old, format!("{s2}\n")).unwrap();
        let t = base("10:02:00");
        let then = std::time::UNIX_EPOCH + std::time::Duration::from_secs_f64(t - 60.0);
        std::fs::File::options().write(true).open(&old).unwrap().set_modified(then).unwrap();
        let mut src = Claude::without_t3(vec![dir.clone()]);
        src.start_at(t);
        assert_eq!(at(&src.poll()), [("prompt", base("10:05:00"))], "only what came after, and nothing from the file untouched since");
        append(&old, &[at_time(&s2, "10:06:00")]);
        assert_eq!(at(&src.poll()), [("prompt", base("10:06:00"))]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn tag(line: &str, uuid: &str, session: &str) -> String {
        let mut v: Value = serde_json::from_str(line).unwrap();
        v["uuid"] = json!(uuid);
        v["sessionId"] = json!(session);
        v.to_string()
    }

    fn names(out: &[Found]) -> Vec<(&'static str, Option<&str>)> {
        out.iter().map(|f| (f.kind.name(), f.kind.session())).collect()
    }

    fn append(f: &Path, lines: &[String]) {
        let mut text = std::fs::read_to_string(f).unwrap_or_default();
        lines.iter().for_each(|l| text.push_str(&format!("{l}\n")));
        std::fs::write(f, text).unwrap();
    }

    #[test]
    fn a_turn_open_at_a_restart_goes_on_where_it_was() {
        let lines = [P, TOOL, RES, TOOL, DONE];
        let whole = {
            let dir = std::env::temp_dir().join(format!("kairos-claude-restart-whole-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("-w-p")).unwrap();
            let f = dir.join("-w-p/s1.jsonl");
            std::fs::write(&f, "").unwrap();
            let mut src = Claude::new(vec![dir.clone()]);
            src.poll();
            let tagged: Vec<String> = lines.iter().enumerate().map(|(i, l)| tag(l, &format!("u{i}"), "s1")).collect();
            append(&f, &tagged);
            let out = src.poll();
            let _ = std::fs::remove_dir_all(&dir);
            out
        };
        assert_eq!(names(&whole).len(), 3);
        for cut in 1..lines.len() {
            let dir = std::env::temp_dir().join(format!("kairos-claude-restart-{cut}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("-w-p")).unwrap();
            let f = dir.join("-w-p/s1.jsonl");
            std::fs::write(&f, "").unwrap();
            let mut src = Claude::new(vec![dir.clone()]);
            src.poll();
            let tagged: Vec<String> = lines.iter().enumerate().map(|(i, l)| tag(l, &format!("u{i}"), "s1")).collect();
            append(&f, &tagged[..cut]);
            let mut out = src.poll();
            let state = src.state();
            let mut src = Claude::new(vec![dir.clone()]);
            src.restore(&state);
            append(&f, &tagged[cut..]);
            out.extend(src.poll());
            assert_eq!(names(&out), names(&whole), "cut after {cut}");
            let Kind::ReplyDone { reply_words, tools, files_changed, .. } = &out.last().unwrap().kind else { panic!("{out:?}") };
            assert_eq!((*reply_words, *tools, *files_changed), (4, 2, 1), "cut after {cut}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_question_open_at_a_restart_keeps_when_it_was_asked() {
        let dir = std::env::temp_dir().join(format!("kairos-claude-restart-ask-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("-w-p")).unwrap();
        let f = dir.join("-w-p/s1.jsonl");
        std::fs::write(&f, "").unwrap();
        let mut src = Claude::new(vec![dir.clone()]);
        src.poll();
        let lines: Vec<String> = [P, ASK, ANSWER].iter().enumerate().map(|(i, l)| tag(l, &format!("u{i}"), "s1")).collect();
        append(&f, &lines[..2]);
        src.poll();
        let state = src.state();
        assert!(!state.to_string().contains("Which parser"), "{state}");
        let mut src = Claude::new(vec![dir.clone()]);
        src.restore(&state);
        append(&f, &lines[2..]);
        let got = answers(&src.poll());
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].1, Kind::Answered { session: "s1".into(), asked: base("10:00:10"), why: Ask::Question, shown_words: 16, answer_words: 3 });
    }

    // What Claude Code 2.1 writes: a session sent to the background goes on as a new session whose file starts with
    // every line of the old one (same uuid and timestamp, new sessionId), and a session that enters a worktree has its
    // file moved to that worktree's log folder, in the middle of a turn.
    #[test]
    fn lines_copied_into_a_continued_or_moved_session_are_not_reported_again() {
        let dir = std::env::temp_dir().join(format!("kairos-claude-copies-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("-w-p")).unwrap();
        let a = dir.join("-w-p/s1.jsonl");
        std::fs::write(&a, "").unwrap();
        let mut src = Claude::new(vec![dir.clone()]);
        assert!(src.poll().is_empty());
        let first = [(P, "u1"), (TOOL, "u2"), (RES, "u3"), (DONE, "u4")];
        append(&a, &first.map(|(l, id)| tag(l, id, "s1")));
        let s1 = Some("s1");
        assert_eq!(names(&src.poll()), [("prompt", s1), ("agent_start", s1), ("reply_done", s1)]);

        let b = dir.join("-w-p/s2.jsonl");
        let same_words_later = tag(&P.replace("10:00:00", "10:05:00"), "u5", "s2");
        append(&b, &first.map(|(l, id)| tag(l, id, "s2")));
        append(&b, &[same_words_later]);
        let out = src.poll();
        assert_eq!(names(&out), [("prompt", Some("s2"))], "only the prompt typed after it went to the background");
        assert_eq!(out[0].ts, base("10:05:00"));

        append(&b, &[tag(&TOOL.replace("10:00:05", "10:05:05"), "u6", "s2")]);
        assert_eq!(names(&src.poll()), [("agent_start", Some("s2"))]);
        let moved = dir.join("-w-p--claude-worktrees-x/s2.jsonl");
        std::fs::create_dir_all(moved.parent().unwrap()).unwrap();
        std::fs::rename(&b, &moved).unwrap();
        append(&moved, &[tag(&DONE.replace("10:01:00", "10:06:00"), "u7", "s2")]);
        let out = src.poll();
        assert_eq!(names(&out), [("reply_done", Some("s2"))], "the moved file's turn goes on where it was");
        assert_eq!(out[0].ts, base("10:06:00"));

        // Continued while kairosd was not running.
        let mut again = Claude::new(vec![dir.clone()]);
        again.restore(&src.state());
        append(&dir.join("-w-p/s3.jsonl"), &first.map(|(l, id)| tag(l, id, "s3")));
        assert!(again.poll().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_forked_session_reports_only_what_comes_after_the_fork() {
        let dir = std::env::temp_dir().join(format!("kairos-claude-fork-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("-w-p")).unwrap();
        let mut src = Claude::new(vec![dir.clone()]);
        assert!(src.poll().is_empty());
        // Fresh uuids, so the tag alone keeps the copies out.
        let forked = |l: &str, id: &str, from: &str| {
            let mut v: Value = serde_json::from_str(&tag(l, id, "s9")).unwrap();
            v["forkedFrom"] = json!({"sessionId": "s1", "messageUuid": from});
            v.to_string()
        };
        let f = dir.join("-w-p/s9.jsonl");
        let done = DONE.replace("10:01:00", "10:30:00");
        append(&f, &[forked(P, "f1", "u1"), forked(TOOL, "f2", "u2"), forked(RES, "f3", "u3"), forked(&done, "f4", "u4")]);
        assert!(src.poll().is_empty());
        append(&f, &[tag(&P.replace("10:00:00", "10:31:00"), "f5", "s9")]);
        assert_eq!(names(&src.poll()), [("prompt", Some("s9"))]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_newest_reported_lines_are_kept() {
        let mut seen = Seen::default();
        for i in 0..SEEN_CAP + 5 {
            seen.add(&format!("u{i}"));
        }
        seen.add("u10");
        assert_eq!(seen.order.len(), SEEN_CAP);
        assert!(!seen.ids.contains("u4") && seen.ids.contains("u5") && seen.ids.contains("u10"));
        assert_eq!(seen.ids.len(), SEEN_CAP);
    }

    #[test]
    fn turns_stay_in_the_folder_the_session_started_in_after_a_cd() {
        // The session started in a project (a folder with .git) and the agent moved into p in it.
        let dir = std::env::temp_dir().join(format!("kairos-claude-started-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let w = dir.join("w");
        std::fs::create_dir_all(w.join(".git")).unwrap();
        std::fs::create_dir_all(w.join("p")).unwrap();
        let logs = dir.join("logs").join(log_folder_name(&w));
        std::fs::create_dir_all(&logs).unwrap();
        let f = logs.join("s1.jsonl");
        std::fs::write(&f, "").unwrap();
        let mut src = Claude::new(vec![dir.join("logs")]);
        assert!(src.poll().is_empty());
        let json = |p: &Path| serde_json::to_string(p).unwrap();
        let prompt = P.replace("\"/w/p\"", &json(&w.join("p")));
        let commit = bash("b1", "git commit -m x").replace("\"/w/p\"", &json(&w.join("p")));
        let done = bash_result("b1", "[main abc1234] x\n", false).replace("\"/w/p\"", &json(&w.join("p")));
        let reply = DONE.replace("\"/w/p\"", &json(&w.join("p")));
        let outside = P.replace("/w/p", "/x/y").replace("10:00:00", "10:05:00");
        std::fs::write(&f, format!("{prompt}\n{commit}\n{done}\n{reply}\n{outside}\n")).unwrap();
        let out = src.poll();
        let at: Vec<(&str, Option<&Path>)> = out.iter().map(|f| (f.kind.name(), f.cwd.as_deref())).collect();
        let (p, y) = (w.join("p"), Path::new("/x/y"));
        let (w, p, y) = (Some(w.as_path()), Some(p.as_path()), Some(y));
        assert_eq!(at, [("prompt", w), ("agent_start", w), ("agent_commit", p), ("reply_done", w), ("prompt", y)]);
        let _ = std::fs::remove_dir_all(&dir);

        let p = Some(Path::new("/w/p"));
        assert_eq!(run(&[P])[0].cwd.as_deref(), p, "no log folder name, the cwd as before");

        let dir = std::env::temp_dir().join(format!("kairos-claude-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("-home-ada")).unwrap();
        let f = dir.join("-home-ada/s1.jsonl");
        std::fs::write(&f, "").unwrap();
        let mut src = Claude::new(vec![dir.clone()]);
        assert!(src.poll().is_empty());
        let in_home = P.replace("/w/p", "/home/ada");
        let in_repo = P.replace("/w/p", "/home/ada/app/src").replace("10:00:00", "10:05:00");
        std::fs::write(&f, format!("{in_home}\n{DONE}\n{in_repo}\n")).unwrap();
        let prompts: Vec<_> = src.poll().into_iter().filter(|f| f.kind.name() == "prompt").map(|f| f.cwd).collect();
        assert_eq!(prompts, [Some(PathBuf::from("/home/ada")), Some(PathBuf::from("/home/ada/app/src"))], "a start folder with no project doesn't hold turns");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(log_folder_name(Path::new("/home/cool/Documents/active/obayy.dev")), "-home-cool-Documents-active-obayy-dev");
        assert_eq!(log_folder_name(Path::new("/w/001 Voice é😀")), "-w-001-Voice----");
    }

    #[test]
    fn a_wsl_session_is_filed_by_the_projects_in_its_distro() {
        let dir = std::env::temp_dir().join(format!("kairos-claude-wsl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let distro = dir.join("Ubuntu");
        for repo in ["/home/ada/app", "/home/ada/app/vendor/lib"] {
            std::fs::create_dir_all(windows_path(&distro, repo).unwrap().join(".git")).unwrap();
        }
        let filed = |started: &str, cwd: &str| {
            let logs = dir.join("logs").join(log_folder_name(Path::new(started)));
            std::fs::create_dir_all(&logs).unwrap();
            let f = logs.join("s1.jsonl");
            std::fs::write(&f, "").unwrap();
            let mut src = Claude::in_wsl(vec![dir.join("logs")], distro.clone());
            assert!(src.poll().is_empty());
            std::fs::write(&f, format!("{}\n", P.replace("/w/p", cwd))).unwrap();
            let first = src.poll().remove(0).cwd;
            let saved = src.state();
            let mut again = Claude::in_wsl(vec![dir.join("logs")], distro.clone());
            again.restore(&saved);
            std::fs::write(&f, format!("{}\n{}\n", P.replace("/w/p", cwd), DONE.replace("/w/p", cwd))).unwrap();
            assert_eq!(again.poll().remove(0).cwd, first, "the same after a restart");
            std::fs::remove_file(&f).unwrap();
            first
        };
        assert_eq!(filed("/home/ada/app", "/home/ada/app/vendor/lib"), Some(PathBuf::from("/home/ada/app")), "the window shows app");
        assert_eq!(filed("/home/ada", "/home/ada/app/src"), Some(PathBuf::from("/home/ada/app/src")), "a home has no project");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn desktop_vscode_and_t3_prompts_count_but_sdk_compact_and_sidechains_do_not() {
        for ep in ["claude-desktop", "claude-vscode", "t3-code", "local-agent"] {
            let p = P.replace(r#""type":"user","#, &format!(r#""type":"user","entrypoint":"{ep}","#));
            assert_eq!(run(&[&p, TOOL, RES, DONE]).len(), 3, "{ep}");
        }
        let sdk = P.replace(r#""type":"user","#, r#""type":"user","entrypoint":"sdk-cli","#);
        assert!(run(&[&sdk, TOOL, RES, DONE]).is_empty());
        let compact = P.replace(r#""type":"user","#, r#""type":"user","isCompactSummary":true,"#);
        assert!(run(&[&compact, TOOL, RES, DONE]).is_empty());
        let side = P.replace(r#""type":"user","#, r#""type":"user","isSidechain":true,"#);
        assert!(run(&[&side]).is_empty());
    }

    #[test]
    fn a_prompt_a_person_typed_in_claude_desktop_says_so() {
        let via = |l: &str| match &run(&[l])[0].kind {
            Kind::Prompt { via, .. } => *via,
            k => panic!("{k:?}"),
        };
        let line = |ep: &str, origin: &str| P.replace(r#""type":"user","#, &format!(r#""type":"user","entrypoint":"{ep}",{origin}"#));
        let human = r#""origin":{"kind":"human"},"#;
        assert_eq!(via(&line("claude-desktop", human)), Some(App::ClaudeDesktop));
        assert_eq!(via(&line("claude-desktop-3p", human)), Some(App::ClaudeDesktop));
        assert_eq!(via(&line("claude-desktop", "")), None, "no origin, no say");
        assert_eq!(via(&line("claude-desktop", r#""origin":{"kind":"peer"},"#)), None);
        assert_eq!(via(&line("cli", human)), None);
        let queued = r#"{"type":"attachment","entrypoint":"claude-desktop","sessionId":"s1","timestamp":"2026-11-19T10:00:07Z","attachment":{"type":"queued_command","prompt":"also update the docs please","commandMode":"prompt","origin":{"kind":"human"}}}"#;
        assert_eq!(via(queued), Some(App::ClaudeDesktop));
    }

    #[test]
    fn a_prompt_sent_over_remote_control_says_from_what() {
        let from = |l: &str| match &run(&[l])[0].kind {
            Kind::Prompt { sent_from, via, .. } => (*sent_from, *via),
            k => panic!("{k:?}"),
        };
        let line = |ep: &str, platform: &str| P.replace(r#""type":"user","#, &format!(r#""type":"user","entrypoint":"{ep}","origin":{{"kind":"human"}},"clientPlatform":"{platform}","#));
        for ep in ["cli", "claude-desktop", "sdk-cli"] {
            assert_eq!(from(&line(ep, "ios")), (Some(SentFrom::Phone), None), "{ep}");
            assert_eq!(from(&line(ep, "android")), (Some(SentFrom::Phone), None), "{ep}");
            assert_eq!(from(&line(ep, "web_claude_ai")), (Some(SentFrom::Web), None), "{ep}");
        }
        assert_eq!(from(&line("claude-desktop", "desktop_app")), (None, Some(App::ClaudeDesktop)));
        assert!(run(&[&line("sdk-cli", "desktop_app")]).is_empty(), "a script's");
        let queued = r#"{"type":"attachment","entrypoint":"cli","sessionId":"s1","timestamp":"2026-11-19T10:00:07Z","clientPlatform":"ios","attachment":{"type":"queued_command","prompt":"also update the docs please","commandMode":"prompt","origin":{"kind":"human"}}}"#;
        assert_eq!(from(queued), (Some(SentFrom::Phone), None));
    }

    // Lines of a 2.1.353 session in a terminal with /remote-control on, prompted from claude.ai and from its own keyboard.
    #[test]
    fn a_terminal_session_tells_remote_control_prompts_from_its_own() {
        let enqueue = |ms: &str, content: &str| format!(r#"{{"type":"queue-operation","operation":"enqueue","timestamp":"2026-12-24T01:42:{ms}Z","sessionId":"s1"{content}}}"#);
        let user = |ms: &str, extra: &str| {
            format!(r#"{{"type":"user","message":{{"role":"user","content":"please fix the failing parser test now"}},"timestamp":"2026-12-24T01:42:{ms}Z","origin":{{"kind":"human"}},"promptSource":"queued"{extra},"entrypoint":"cli","cwd":"/w/p","sessionId":"s1"}}"#)
        };
        let mid = |ms: &str| {
            format!(r#"{{"attachment":{{"type":"queued_command","prompt":"also update the docs please","commandMode":"prompt","origin":{{"kind":"human"}},"timestamp":"2026-12-24T01:42:{ms}Z","humanTurn":true}},"type":"attachment","timestamp":"2026-12-24T01:42:{ms}Z","entrypoint":"cli","sessionId":"s1"}}"#)
        };
        let typed = r#","content":"also update the docs please""#;
        let lines = [
            enqueue("00.100", ""),
            user("00.200", r#","queueSkipSlashCommands":true"#),
            enqueue("10.426", ""),
            enqueue("12.738", typed),
            enqueue("13.000", ""),
            mid("10.426"),
            mid("12.743"),
            mid("13.000"),
            enqueue("20.000", typed),
            user("21.000", ""),
        ];
        let out = run(&lines.iter().map(String::as_str).collect::<Vec<_>>());
        let from: Vec<_> = out.iter().filter_map(|f| if let Kind::Prompt { sent_from, .. } = f.kind { Some(sent_from) } else { None }).collect();
        assert_eq!(from, [Some(SentFrom::Other), Some(SentFrom::Other), None, Some(SentFrom::Other), None]);

        let mut turn = Turn::default();
        let feed_one = |turn: &mut Turn, l: &str| {
            let mut out = Vec::new();
            feed(turn, &serde_json::from_str(l).unwrap(), false, &mut T3Code::new(Vec::new()), &mut out);
            out
        };
        feed_one(&mut turn, &lines[2]);
        let mut again = Turn::load(Path::new("/x/s1.jsonl"), &turn.save());
        assert!(matches!(feed_one(&mut again, &lines[5])[0].kind, Kind::Prompt { sent_from: Some(SentFrom::Other), .. }), "over a restart");
    }

    #[test]
    fn t3_code_prompts_count_only_when_its_store_shows_them_typed_in_the_app() {
        let at = |l: &str, s: u32| l.replace("2026-11-19T10:00", "2026-11-07T05:00").replace(r#""type":"#, r#""entrypoint":"t3-code","type":"#).replace(":00Z", &format!(":{s:02}Z"));
        let q = r#"{"type":"attachment","sessionId":"s1","timestamp":"2026-11-19T10:00:00Z","attachment":{"type":"queued_command","prompt":"also update the docs please","commandMode":"prompt","origin":{"kind":"human"}}}"#;
        let lines = [at(P, 11), at(&q, 31)];
        for (first, second, kinds) in [("user", "user", vec!["prompt", "prompt"]), ("agent", "user", vec!["prompt"]), ("user", "agent", vec!["prompt"]), ("agent", "agent", vec![])] {
            let mut s = super::super::t3code::tests::store("claude");
            s.thread("p1", "s1");
            s.message("p1", 10, first, if first == "user" { "web" } else { "mcp" }, "");
            s.message("p1", 30, second, if second == "user" { "web" } else { "mcp" }, "");
            let mut t3 = T3Code::new(vec![s.path.clone()]);
            let (mut t, mut out) = (Turn::default(), Vec::new());
            for l in &lines {
                feed(&mut t, &serde_json::from_str(l).unwrap(), false, &mut t3, &mut out);
            }
            assert_eq!(out.iter().map(|f| f.kind.name()).collect::<Vec<_>>(), kinds, "{first} {second}");
        }
        // A session T3 Code's store does not know stays as it was.
        let s = super::super::t3code::tests::store("claude-other");
        let mut t3 = T3Code::new(vec![s.path.clone()]);
        let (mut t, mut out) = (Turn::default(), Vec::new());
        feed(&mut t, &serde_json::from_str(&lines[0]).unwrap(), false, &mut t3, &mut out);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn a_message_with_only_an_image_from_t3_code_is_a_prompt_with_no_words() {
        const NOTE: &str = r#"[Attached image \"image.png\" is saved at: /home/me/.t3/userdata/attachments/e30a-89de.png]"#;
        let words = |text: &str| {
            let out = run(&[&P.replace("please fix the failing parser test now", text), DONE]);
            assert_eq!(out.iter().map(|f| f.kind.name()).collect::<Vec<_>>(), ["prompt", "reply_done"]);
            if let Kind::Prompt { words, .. } = out[0].kind { words } else { unreachable!() }
        };
        let alone = "[User attached one or more files without additional text. Respond using the conversation context and the attached files.]";
        assert_eq!(words(&format!(r"{alone}\n\n{NOTE}")), 0);
        assert_eq!(words(&format!(r"what is wrong here?\n\n{NOTE}\n\n{NOTE}")), 4);
    }

    #[test]
    fn a_queued_prompt_says_when_it_was_sent() {
        let sent = |extra: &str| -> Option<f64> {
            let line = P.replace(r#""type":"user","#, &format!(r#""type":"user",{extra}"#));
            run(&[&line]).into_iter().find_map(|f| if let Kind::Prompt { sent, .. } = f.kind { Some(sent) } else { None }).unwrap()
        };
        let ts = crate::parse::timestamp(&serde_json::from_str::<Value>(P).unwrap()).unwrap();
        assert_eq!(sent(r#""promptSource":"queued","sentAtMs":1795082390500,"#), Some(1_795_082_390.5));
        assert_eq!(1_795_082_390.5 - ts, -9.5);
        assert_eq!(sent(r#""promptSource":"typed","#), None);
        assert_eq!(sent(r#""promptSource":"typed","sentAtMs":1795082400000,"#), None, "not before it was logged");
    }

    #[test]
    fn a_queued_prompt_in_two_blocks_is_shaped_like_a_typed_one() {
        let blocks = r#"[{"type":"text","text":"please fix the failing"},{"type":"text","text":"parser test now"},{"type":"image","source":{"type":"base64","data":"AAAA"}}]"#;
        let typed = P.replace(r#""please fix the failing parser test now""#, blocks);
        let queued = format!(r#"{{"type":"attachment","sessionId":"s1","timestamp":"2026-11-19T10:00:07Z","attachment":{{"type":"queued_command","prompt":{blocks},"commandMode":"prompt","origin":{{"kind":"human"}}}}}}"#);
        let lines = |l: &str| run(&[l]).into_iter().find_map(|f| match f.kind {
            Kind::Prompt { shape, .. } => shape.map(|s| s.lines),
            _ => None,
        });
        assert_eq!(lines(&typed), Some(1));
        assert_eq!(lines(&queued), Some(1));
    }

    #[test]
    fn a_prompt_t3_code_queued_has_no_origin_and_counts_when_its_store_shows_it_typed() {
        let at = |l: &str, s: u32| l.replace("2026-11-19T10:00", "2026-11-07T05:00").replace(r#""type":"#, r#""entrypoint":"t3-code","type":"#).replace(":00Z", &format!(":{s:02}Z"));
        let q = r#"{"type":"attachment","sessionId":"s1","timestamp":"2026-11-19T10:00:00Z","attachment":{"type":"queued_command","prompt":[{"type":"text","text":"also update the docs please"},{"type":"image","source":{"type":"base64","data":"AAAA"}}],"source_uuid":"u1","delivery_id":"d1","commandMode":"prompt","rowSource":"local"}}"#;
        let lines = [at(P, 11), at(&q, 31)];
        let words = |out: &[Found]| -> Vec<usize> {
            out.iter().filter_map(|f| if let Kind::Prompt { words, .. } = f.kind { Some(words) } else { None }).collect()
        };
        for (second, want) in [("user", vec![7, 5]), ("agent", vec![7])] {
            let mut s = super::super::t3code::tests::store(&format!("claude-queued-{second}"));
            s.thread("p1", "s1");
            s.message("p1", 10, "user", "web", "");
            s.message("p1", 30, second, if second == "user" { "web" } else { "mcp" }, "");
            let mut t3 = T3Code::new(vec![s.path.clone()]);
            let (mut t, mut out) = (Turn::default(), Vec::new());
            for l in &lines {
                feed(&mut t, &serde_json::from_str(l).unwrap(), false, &mut t3, &mut out);
            }
            assert_eq!(words(&out), want, "{second}");
        }
        let s = super::super::t3code::tests::store("claude-queued-unknown");
        let mut t3 = T3Code::new(vec![s.path.clone()]);
        let (mut t, mut out) = (Turn::default(), Vec::new());
        feed(&mut t, &serde_json::from_str(&lines[1]).unwrap(), false, &mut t3, &mut out);
        assert!(out.is_empty(), "with no origin and no word from the store it isn't a prompt");
        let cli = q.replace(r#""rowSource":"local""#, r#""origin":{"kind":"peer"}"#);
        assert!(run(&[P, &cli]).iter().filter(|f| f.kind.name() == "prompt").count() == 1, "another session's message is not a prompt");
        let human = q.replace(r#""rowSource":"local""#, r#""origin":{"kind":"human"}"#);
        assert_eq!(words(&run(&[&human])), [5], "an image prompt counts its text");

        let wake = q.replace(r#"also update the docs please"#, "Delegated task node:delegate-1 finished, here is what it found");
        let feed_all = |name: &str, msgs: &[(u32, &str, &str)], lines: &[String], restart_after: Option<usize>| {
            let mut s = super::super::t3code::tests::store(name);
            s.thread("p1", "s1");
            for (at, by, via) in msgs {
                s.message("p1", *at, by, via, "");
            }
            let mut t3 = T3Code::new(vec![s.path.clone()]);
            let (mut t, mut out) = (Turn::default(), Vec::new());
            for (i, l) in lines.iter().enumerate() {
                feed(&mut t, &serde_json::from_str(l).unwrap(), false, &mut t3, &mut out);
                if restart_after == Some(i) {
                    t = Turn::load(Path::new("/x/s1.jsonl"), &t.save());
                }
            }
            words(&out)
        };
        let typed = [(10, "user", "web"), (30, "user", "web")];
        let lines = [at(P, 11), at(&wake, 31), at(&q, 33)];
        assert_eq!(feed_all("claude-queued-wake", &typed, &lines, None), [7, 5], "T3 Code's wake-up isn't the typed message waiting behind it");
        assert_eq!(feed_all("claude-queued-wake-restart", &typed[..1], &[at(P, 11), at(&wake, 31)], Some(0)), [7], "nor the prompt before a restart");
        let agent_between = [(10, "user", "web"), (20, "agent", "mcp"), (30, "user", "web")];
        for restart in [None, Some(0)] {
            assert_eq!(feed_all("claude-queued-restart", &agent_between, &[at(P, 11), at(&q, 31)], restart), [7], "restart {restart:?}");
        }
    }

    #[test]
    fn cowork_sessions_use_the_picked_folder_and_skip_audit_logs() {
        let dir = std::env::temp_dir().join(format!("kairos-claude-cowork-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let org = dir.join(COWORK).join("acc/org");
        let projects = org.join("local_1/.claude/projects/-sandbox-outputs");
        std::fs::create_dir_all(&projects).unwrap();
        std::fs::write(org.join("local_1.json"), r#"{"cwd":"/sandbox/outputs","userSelectedFolders":["/w/picked"]}"#).unwrap();
        let f = projects.join("s1.jsonl");
        std::fs::write(&f, "").unwrap();
        std::fs::write(org.join("local_1/audit.jsonl"), "").unwrap();
        let mut src = Claude::new(vec![dir.join(COWORK)]);
        assert!(src.poll().is_empty());
        let p = P.replace(r#""cwd":"/w/p""#, r#""cwd":"/sandbox/outputs""#);
        std::fs::write(&f, format!("{p}\n")).unwrap();
        std::fs::write(org.join("local_1/audit.jsonl"), format!("{P}\n")).unwrap();
        let out = src.poll();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].cwd.as_deref(), Some(Path::new("/w/picked")));

        let mut again = Claude::new(vec![dir.join(COWORK)]);
        again.restore(&src.state());
        assert!(again.poll().is_empty());
        std::fs::write(&f, format!("{p}\n{}\n", p.replace("10:00:00", "10:05:00"))).unwrap();
        let out = again.poll();
        assert_eq!(names(&out).iter().map(|n| n.0).collect::<Vec<_>>(), ["reply_done", "prompt"], "the first prompt's turn was still open");
        assert!(out.iter().all(|f| f.cwd.as_deref() == Some(Path::new("/w/picked"))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn result(id: &str, patch: &str) -> String {
        format!(
            r#"{{"type":"user","sessionId":"s1","cwd":"/w/p","timestamp":"2026-11-19T10:00:06Z","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"{id}","content":"done"}}]}},"toolUseResult":{patch}}}"#
        )
    }

    fn bash(id: &str, command: &str) -> String {
        format!(
            r#"{{"type":"assistant","sessionId":"s1","cwd":"/w/p","timestamp":"2026-11-19T10:00:05Z","message":{{"stop_reason":"tool_use","content":[{{"type":"tool_use","id":"{id}","name":"Bash","input":{{"command":{command:?}}}}}]}}}}"#
        )
    }

    fn bash_result(id: &str, stdout: &str, error: bool) -> String {
        let r = if error {
            format!("{stdout:?}")
        } else {
            format!(r#"{{"stdout":{stdout:?},"stderr":"","interrupted":false}}"#)
        };
        format!(
            r#"{{"type":"user","sessionId":"s1","cwd":"/w/p","timestamp":"2026-11-19T10:00:07Z","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"{id}","is_error":{error},"content":{stdout:?}}}]}},"toolUseResult":{r}}}"#
        )
    }

    fn edits(out: &[Found]) -> Vec<(String, u32, u32)> {
        out.iter()
            .filter_map(|f| match &f.kind {
                Kind::AgentEdit { path, added, removed, .. } => Some((path.clone(), *added, *removed)),
                _ => None,
            })
            .collect()
    }

    fn commits(out: &[Found]) -> Vec<(String, Option<String>)> {
        out.iter()
            .filter_map(|f| match &f.kind {
                Kind::AgentCommit { sha, .. } => Some((sha.clone().unwrap_or_default(), f.cwd.as_ref().map(|c| c.to_string_lossy().replace('\\', "/")))),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn edits_count_patch_lines_and_leave_the_turn_alone() {
        let one = r#"{"filePath":"/w/p/a.rs","oldString":"x","newString":"y","structuredPatch":[{"oldStart":1,"oldLines":3,"newStart":1,"newLines":3,"lines":[" keep","-old","+new"," keep"]}],"userModified":false}"#;
        let multi = r#"{"filePath":"/w/p/b.rs","type":"update","structuredPatch":[{"oldStart":1,"oldLines":2,"newStart":1,"newLines":3,"lines":["-a","+b","+c"," d"]},{"oldStart":40,"oldLines":2,"newStart":41,"newLines":1,"lines":[" e","-f","\\ No newline at end of file"]}],"content":"ignored"}"#;
        let create = r#"{"filePath":"/w/p/new.rs","type":"create","structuredPatch":[],"content":"one\ntwo\nthree\n","originalFile":null}"#;
        let same = r#"{"filePath":"/w/p/same.rs","type":"update","structuredPatch":[],"content":"x"}"#;
        let (r1, r2, r3, r4) = (result("e1", one), result("e2", multi), result("e3", create), result("e4", same));
        let out = run(&[P, TOOL, &r1, &r2, &r3, &r4, DONE, DUR]);
        assert_eq!(edits(&out), [("/w/p/a.rs".into(), 1, 1), ("/w/p/b.rs".into(), 2, 2), ("/w/p/new.rs".into(), 3, 0)]);
        assert!(out.iter().all(|f| f.cwd.as_deref() == Some(Path::new("/w/p"))));
        assert!(matches!(&out[2].kind, Kind::AgentEdit { session, .. } if session == "s1"));
        let rest: Vec<&str> = out.iter().filter(|f| !matches!(f.kind, Kind::AgentEdit { .. })).map(|f| f.kind.name()).collect();
        assert_eq!(rest, ["prompt", "agent_start", "reply_done"]);
        match &out.last().unwrap().kind {
            Kind::ReplyDone { tools, files_changed, .. } => assert_eq!((*tools, *files_changed), (1, 1)),
            k => panic!("{k:?}"),
        }
    }

    #[test]
    fn rejected_and_failed_edits_make_nothing() {
        let rejected = r#"{"type":"user","sessionId":"s1","cwd":"/w/p","timestamp":"2026-11-19T10:00:06Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"e1","is_error":true,"content":"The user doesn't want to proceed with this tool use."}]},"toolUseResult":"User rejected tool use"}"#;
        let failed = result("e2", r#""Error: String to replace not found in file.""#).replace(r#""content":"done""#, r#""is_error":true,"content":"x""#);
        let none = result("e3", "null").replace(r#","toolUseResult":null"#, "");
        assert!(edits(&run(&[P, TOOL, rejected, &failed, &none, DONE])).is_empty());
    }

    #[test]
    fn edits_made_outside_a_turn_still_count() {
        let sdk = P.replace(r#""type":"user","#, r#""type":"user","entrypoint":"sdk-cli","#);
        let patch = r#"{"filePath":"/w/p/a.rs","structuredPatch":[{"lines":["+x"]}]}"#;
        let out = run(&[&sdk, &result("e1", patch)]);
        assert_eq!(edits(&out), [("/w/p/a.rs".into(), 1, 0)]);
        assert_eq!(out.len(), 1);
    }

    fn shell_result(id: &str, stdout: &str, error: bool, diff: &str) -> String {
        format!(
            r#"{{"type":"user","sessionId":"s1","cwd":"/w/p","timestamp":"2026-11-19T10:00:07Z","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"{id}","is_error":{error},"content":{stdout:?}}}]}},"toolUseResult":{{"stdout":{stdout:?},"stderr":"","bashEditDiff":{diff}}}}}"#
        )
    }

    const SHELL_DIFF: &str = r#"{"files":[{"filePath":"/w/p/a.rs","hunks":[{"oldStart":1,"oldLines":2,"newStart":1,"newLines":3,"lines":[" keep","-old","+new","+more"]},{"oldStart":9,"oldLines":2,"newStart":10,"newLines":1,"lines":["-gone"," keep"]}]},{"filePath":"/w/p/b.rs","hunks":[{"oldStart":1,"oldLines":1,"newStart":1,"newLines":1,"lines":["-x","+y"]}]},{"filePath":"/w/p/nohunks.rs"}],"moreFiles":2,"changedFiles":["/w/p/a.rs","/w/p/b.rs","/w/p/c.rs","/w/p/d.rs"]}"#;

    #[test]
    fn shell_edits_count_every_file_with_hunks() {
        let edit = result("e1", r#"{"filePath":"/w/p/e.rs","structuredPatch":[{"lines":["+x"]}]}"#);
        let out = run(&[P, &bash("b1", "sed -i s/old/new/ a.rs"), &shell_result("b1", "", false, SHELL_DIFF), &edit, DONE]);
        assert_eq!(edits(&out), [("/w/p/a.rs".into(), 2, 2), ("/w/p/b.rs".into(), 1, 1), ("/w/p/e.rs".into(), 1, 0)]);
    }

    #[test]
    fn shell_edits_count_when_the_command_failed_or_committed() {
        let failed = run(&[P, &bash("b1", "python fix.py"), &shell_result("b1", "boom", true, SHELL_DIFF), DONE]);
        assert_eq!(edits(&failed), [("/w/p/a.rs".into(), 2, 2), ("/w/p/b.rs".into(), 1, 1)]);

        let printed = "[main abc1234] fix\n 2 files changed\n";
        let both = run(&[P, &bash("b1", "sed -i s/old/new/ a.rs && git commit -am fix"), &shell_result("b1", printed, false, SHELL_DIFF), DONE]);
        assert_eq!(edits(&both).len(), 2);
        assert_eq!(commits(&both), [("abc1234".into(), Some("/w/p".into()))]);
    }

    #[test]
    fn lines_git_brings_back_are_not_shell_edits() {
        for cmd in ["git stash pop", "cd /w/p && git -C q checkout -- a.rs", "bash -c 'git reset --hard HEAD~1'"] {
            let out = run(&[P, &bash("b1", cmd), &shell_result("b1", "", false, SHELL_DIFF), DONE]);
            assert!(edits(&out).is_empty(), "{cmd}");
        }
        let printed = "[main abc1234] fix\n";
        let both = run(&[P, &bash("b1", "sed -i s/old/new/ a.rs && git commit -am fix"), &shell_result("b1", printed, false, SHELL_DIFF), DONE]);
        assert_eq!((edits(&both).len(), commits(&both).len()), (2, 1));
        let quoted = run(&[P, &bash("b1", "sed -i s/old/new/ a.rs && git commit -m 'undo git checkout and git stash pop'"), &shell_result("b1", printed, false, SHELL_DIFF), DONE]);
        assert_eq!((edits(&quoted).len(), commits(&quoted).len()), (2, 1));
        let apply = run(&[P, &bash("b1", "git apply fix.patch"), &shell_result("b1", "", false, SHELL_DIFF), DONE]);
        assert_eq!(edits(&apply).len(), 2);
    }

    #[test]
    fn a_commit_is_a_bash_call_whose_output_printed_a_sha() {
        let printed = "[main abc1234] add the thing\n 1 file changed, 1 insertion(+)\n";
        let out = run(&[P, TOOL, &bash("b1", "git add -A && git commit -m 'add the thing'"), &bash_result("b1", printed, false), DONE]);
        assert_eq!(commits(&out), [("abc1234".into(), Some("/w/p".into()))]);
        assert!(matches!(&out.iter().find(|f| f.kind.name() == "agent_commit").unwrap().kind, Kind::AgentCommit { session, .. } if session == "s1"));

        let other = run(&[P, &bash("b1", "git -C ../q commit -m x"), &bash_result("b1", "[feat (root-commit) 0123456789ab] x\n", false)]);
        assert_eq!(commits(&other), [("0123456789ab".into(), Some("/w/p/../q".into()))]);

        let chained = run(&[P, &bash("b1", "cd /w/q && git commit -m x && cargo test"), &bash_result("b1", "[detached HEAD abcdef0] x\n", false)]);
        assert_eq!(commits(&chained), [("abcdef0".into(), Some("/w/q".into()))]);
    }

    #[test]
    fn other_git_commands_and_failed_commits_make_nothing() {
        let printed = "[main abc1234] add the thing\n";
        let status = run(&[P, &bash("b1", "git status"), &bash_result("b1", printed, false)]);
        assert!(commits(&status).is_empty());
        let empty = run(&[P, &bash("b1", "git commit -m x"), &bash_result("b1", "nothing to commit, working tree clean\n", false)]);
        assert!(commits(&empty).is_empty());
        let hook = run(&[P, &bash("b1", "git commit -m x"), &bash_result("b1", "Exit code 1\nhook failed\n", true)]);
        assert!(commits(&hook).is_empty());
        let unmatched = run(&[P, &bash("b1", "git commit -m x"), &bash_result("b2", printed, false)]);
        assert!(commits(&unmatched).is_empty());
        let echoed = run(&[P, &bash("b1", "echo 'git commit'"), &bash_result("b1", printed, false)]);
        assert!(commits(&echoed).is_empty());
    }

    #[test]
    fn a_quiet_commit_counts_only_from_a_command_that_ran_to_its_end() {
        let quiet = |r: &str| run(&[P, &bash("b1", "git commit -qm x && git log --oneline -3"), r]).iter().filter(|f| f.kind.name() == "agent_commit").count();
        let ran = bash_result("b1", "abc1234 x\n", false);
        assert_eq!(quiet(&ran), 1);
        assert_eq!(quiet(&ran.replace(r#""interrupted":false"#, r#""interrupted":true"#)), 0);
        assert_eq!(quiet(&ran.replace(r#""interrupted":false"#, r#""interrupted":false,"backgroundTaskId":"b7""#)), 0);
        assert_eq!(quiet(&bash_result("b1", "Exit code 1\nhook failed\n", true)), 0);
    }

    #[test]
    fn subagent_edits_and_commits_count_but_not_their_turns() {
        let patch = r#"{"filePath":"/w/p/a.rs","structuredPatch":[{"lines":["+x","-y"]}]}"#;
        let side = |l: &str| {
            l.replace(r#""type":"user","#, r#""type":"user","isSidechain":true,"#)
                .replace(r#""type":"assistant","#, r#""type":"assistant","isSidechain":true,"#)
        };
        let out = run(&[
            &side(P),
            &side(TOOL),
            &side(&result("e1", patch)),
            &side(&bash("b1", "git commit -m x")),
            &side(&bash_result("b1", "[main abc1234] x\n", false)),
            &side(DONE),
        ]);
        assert_eq!(edits(&out), [("/w/p/a.rs".into(), 1, 1)]);
        assert_eq!(commits(&out).len(), 1);
        assert_eq!(out.len(), 2);

        let mut t = Turn { sub: true, ..Turn::default() };
        let mut out = Vec::new();
        for l in [P, TOOL, &result("e1", patch), DONE] {
            feed(&mut t, &serde_json::from_str(l).unwrap(), false, &mut T3Code::new(Vec::new()), &mut out);
        }
        assert_eq!(out.len(), 1);
        assert_eq!(edits(&out).len(), 1);
    }

    #[test]
    fn subagent_files_are_followed_for_their_work() {
        let dir = std::env::temp_dir().join(format!("kairos-claude-sub-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sub = dir.join("proj/s1/subagents");
        std::fs::create_dir_all(&sub).unwrap();
        let f = sub.join("agent-a1.jsonl");
        std::fs::write(&f, "").unwrap();
        let mut src = Claude::new(vec![dir.clone()]);
        assert!(src.poll().is_empty());
        let patch = r#"{"filePath":"/w/p/a.rs","structuredPatch":[{"lines":["+x"]}]}"#;
        let line = result("e1", patch).replace(r#""type":"user","#, r#""type":"user","isSidechain":true,"#);
        std::fs::write(&f, format!("{P}\n{line}\n")).unwrap();
        let out = src.poll();
        assert_eq!(edits(&out), [("/w/p/a.rs".into(), 1, 0)]);
        assert_eq!(out.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    const ASK: &str = r#"{"type":"assistant","sessionId":"s1","cwd":"/w/p","timestamp":"2026-11-19T10:00:10Z","message":{"stop_reason":"tool_use","content":[{"type":"tool_use","id":"q1","name":"AskUserQuestion","input":{"questions":[{"question":"Which parser should I fix first?","header":"Parser","multiSelect":false,"options":[{"label":"Lexer","description":"Fix the lexer"},{"label":"Grammar","description":"Fix the grammar rules"}]}]}}]}}"#;
    const ANSWER: &str = r#"{"type":"user","sessionId":"s1","cwd":"/w/p","timestamp":"2026-11-19T10:00:40Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"q1","content":"User has answered your questions"}]},"toolUseResult":{"questions":[],"answers":{"Which parser should I fix first?":"Lexer first please"},"annotations":{}},"permissionDecision":{"decision":"accept","source":"user_temporary","grantScope":"once"}}"#;
    const PLAN: &str = r#"{"type":"assistant","sessionId":"s1","cwd":"/w/p","timestamp":"2026-11-19T10:00:20Z","message":{"stop_reason":"tool_use","content":[{"type":"tool_use","id":"pl1","name":"ExitPlanMode","input":{"plan":"Step one do this. Step two do that.","planFilePath":"/w/p/plan.md"}}]}}"#;
    const PLAN_OK: &str = r#"{"type":"user","sessionId":"s1","cwd":"/w/p","timestamp":"2026-11-19T10:00:50Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"pl1","content":"User has approved your plan"}]},"toolUseResult":{"plan":"x","isAgent":false,"filePath":"/w/p/plan.md"}}"#;

    fn answers(out: &[Found]) -> Vec<(f64, crate::event::Kind)> {
        out.iter().filter(|f| f.kind.name() == "answered").map(|f| (f.ts, f.kind.clone())).collect()
    }

    fn decided(mut record: String, source: &str) -> String {
        record.pop();
        format!(r#"{record},"permissionDecision":{{"decision":"accept","source":"{source}"}}}}"#)
    }

    fn base(ts: &str) -> f64 {
        timestamp(&serde_json::from_str::<Value>(&format!(r#"{{"timestamp":"2026-11-19T{ts}Z"}}"#)).unwrap()).unwrap()
    }

    #[test]
    fn a_question_the_person_answered_counts_what_was_shown_and_typed() {
        let out = run(&[P, TOOL, ASK, ANSWER, DONE]);
        let got = answers(&out);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, base("10:00:40"));
        assert_eq!(
            got[0].1,
            Kind::Answered { session: "s1".into(), asked: base("10:00:10"), why: Ask::Question, shown_words: 16, answer_words: 3 }
        );
        assert_eq!(out.iter().filter(|f| f.kind.name() == "reply_done").count(), 1);
    }

    #[test]
    fn a_plan_is_an_ask_with_or_without_a_permission_decision() {
        let got = answers(&run(&[P, TOOL, PLAN, PLAN_OK, DONE]));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].1, Kind::Answered { session: "s1".into(), asked: base("10:00:20"), why: Ask::Plan, shown_words: 8, answer_words: 0 });
        let rejected = decided(PLAN_OK.to_string(), "user_reject");
        assert_eq!(answers(&run(&[P, TOOL, PLAN, &rejected, DONE])).len(), 1);
    }

    #[test]
    fn what_the_person_typed_turning_something_down_counts() {
        let typed = |f: &Found| matches!(f.kind, Kind::Answered { answer_words, .. } if answer_words == 5);
        let refused = |how: &str| format!(r"The user doesn't want to proceed with this tool use. The tool use was rejected (eg. if it was a file edit, the new_string was NOT written to the file). {how}");
        let said = refused("To tell you how to proceed, the user said:\nkeep the old parser please\n\nNote: The user's next message may contain a correction or preference.");
        let plan = decided(PLAN_OK.replace("User has approved your plan", &said.replace("\n", r"\n")), "user_reject");
        assert!(run(&[P, TOOL, PLAN, &plan, DONE]).iter().any(typed));
        let call = decided(bash_result("p1", &said, true), "user_reject");
        assert!(run(&[P, TOOL, &bash("p1", "cargo test --all"), &call, DONE]).iter().any(typed));
        let silent = decided(bash_result("p1", &refused("STOP what you are doing and wait for the user to tell you how to proceed."), true), "user_reject");
        let got = answers(&run(&[P, TOOL, &bash("p1", "cargo test --all"), &silent, DONE]));
        assert!(matches!(got[0].1, Kind::Answered { answer_words: 0, .. }));
    }

    #[test]
    fn a_permission_prompt_the_person_answered_counts_but_one_config_decided_does_not() {
        let call = bash("p1", "cargo test --all");
        let by_person = decided(bash_result("p1", "ok", false), "user_temporary");
        let got = answers(&run(&[P, TOOL, &call, &by_person, DONE]));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].1, Kind::Answered { session: "s1".into(), asked: base("10:00:05"), why: Ask::Permission, shown_words: 3, answer_words: 0 });
        assert_eq!(got[0].0, base("10:00:07"));

        let by_config = decided(bash_result("p1", "ok", false), "config");
        assert!(answers(&run(&[P, TOOL, &call, &by_config, DONE])).is_empty());
        assert!(answers(&run(&[P, TOOL, &call, &bash_result("p1", "ok", false), DONE])).is_empty());
        let config_question = decided(ANSWER.replace(r#","permissionDecision":{"decision":"accept","source":"user_temporary","grantScope":"once"}"#, ""), "config");
        assert!(answers(&run(&[P, TOOL, ASK, &config_question, DONE])).is_empty());
        let unmatched = decided(bash_result("other", "ok", false), "user_temporary");
        assert!(answers(&run(&[P, TOOL, &call, &unmatched, DONE])).is_empty());
    }

    #[test]
    fn a_call_the_program_running_claude_code_let_through_is_not_an_answer() {
        let call = bash("p1", "cargo test --all");
        let after = |ts: &str| decided(bash_result("p1", "ok", false), "user_temporary").replace("10:00:07Z", ts);
        assert!(answers(&run(&[P, TOOL, &call, &after("10:00:05.040Z"), DONE])).is_empty());
        assert_eq!(answers(&run(&[P, TOOL, &call, &after("10:00:06.200Z"), DONE])).len(), 1);

        // T3 Code keeps every request it showed, so a call that took a while isn't taken for a slow answer.
        let from_t3 = |l: &str| l.replacen(r#"{"type":"#, r#"{"entrypoint":"t3-code","type":"#, 1);
        let s = super::super::t3code::tests::store("claude-asked");
        let count = |s: &super::super::t3code::tests::Store, lines: &[&str]| {
            let (mut t3, mut t, mut out) = (T3Code::new(vec![s.path.clone()]), Turn::default(), Vec::new());
            for l in lines {
                feed(&mut t, &serde_json::from_str(&from_t3(l)).unwrap(), false, &mut t3, &mut out);
            }
            answers(&out).len()
        };
        let slow = after("10:00:30Z");
        assert_eq!(count(&s, &[P, &call, &slow]), 1, "its store has no requests");
        s.request("other", "resolved");
        assert_eq!(count(&s, &[P, &call, &slow]), 0);
        assert_eq!(count(&s, &[P, PLAN, PLAN_OK]), 0, "T3 Code turns every plan down itself");
        assert_eq!(count(&s, &[P, ASK, ANSWER]), 1);
        s.request("p1", "resolved");
        assert_eq!(count(&s, &[P, &call, &slow]), 1);
        s.request("p2", "cancelled");
        assert_eq!(count(&s, &[P, &bash("p2", "ls"), &slow.replace("p1", "p2")]), 0);
    }

    #[test]
    fn answers_in_sidechains_and_untyped_sdk_sessions_are_skipped() {
        let side = |l: &str| {
            l.replace(r#""type":"user","#, r#""type":"user","isSidechain":true,"#)
                .replace(r#""type":"assistant","#, r#""type":"assistant","isSidechain":true,"#)
        };
        assert!(answers(&run(&[P, TOOL, &side(ASK), &side(ANSWER), DONE])).is_empty());
        assert!(answers(&run(&[&sdk(P), &sdk(TOOL), &sdk(ASK), &sdk(ANSWER), &sdk(DONE)])).is_empty());
        let call = sdk(&bash("p1", "ls"));
        assert!(answers(&run(&[&sdk(P), &call, &sdk(&decided(bash_result("p1", "ok", false), "user_temporary")), &sdk(DONE)])).is_empty());
    }

    fn sdk(line: &str) -> String {
        line.replacen(r#"{"type":"#, r#"{"entrypoint":"sdk-cli","type":"#, 1)
    }

    const ERR: &str = r#"{"type":"assistant","timestamp":"2026-11-19T10:00:10Z","isApiErrorMessage":true,"error":"billing_error","message":{"model":"<synthetic>","stop_reason":"stop_sequence","content":[{"type":"text","text":"Credit balance is too low"}]}}"#;

    // A source reading `<dir>/projects`, with Claude Code's history.jsonl next to it.
    fn source(name: &str) -> (PathBuf, PathBuf, Claude) {
        let dir = std::env::temp_dir().join(format!("kairos-claude-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("projects/-w-p")).unwrap();
        let f = dir.join("projects/-w-p/s1.jsonl");
        std::fs::write(&f, "").unwrap();
        let mut src = Claude::without_t3(vec![dir.join("projects")]);
        assert!(src.poll_at(0.0).is_empty());
        (dir, f, src)
    }

    fn at(out: &[Found]) -> Vec<(&'static str, f64)> {
        out.iter().map(|f| (f.kind.name(), f.ts)).collect()
    }

    fn typed_at(dir: &Path, ts: f64) {
        let line = json!({"display": "please fix the failing parser test now", "pastedContents": {}, "timestamp": (ts * 1000.0) as u64 + 40, "project": "/w/p", "sessionId": "s1"});
        append(&dir.join("history.jsonl"), &[line.to_string()]);
    }

    #[test]
    fn a_turn_that_ends_in_an_api_error_closes_at_the_error_a_minute_later() {
        let (dir, f, mut src) = source("api-error");
        append(&f, &[P, TOOL, RES, ERR].map(String::from));
        assert_eq!(at(&src.poll_at(base("10:00:30"))), [("prompt", base("10:00:00")), ("agent_start", base("10:00:05"))]);
        let state = src.state();
        let mut src = Claude::without_t3(vec![dir.join("projects")]);
        src.restore(&state);
        assert!(src.poll_at(base("10:01:09")).is_empty());
        let out = src.poll_at(base("10:01:10"));
        assert_eq!(at(&out), [("reply_done", base("10:00:10"))]);
        let Kind::ReplyDone { reply_words, tools, model, .. } = &out[0].kind else { panic!() };
        assert_eq!((*reply_words, *tools, model.as_deref()), (0, 1, Some("claude-opus-5-5")), "the error is not the reply");
        assert!(src.poll_at(base("10:05:00")).is_empty());
        append(&f, &[sdk(&P.replace("10:00:00", "10:06:00")), DONE.replace("10:01:00", "10:06:30")]);
        assert!(src.poll_at(base("10:06:40")).is_empty(), "a prompt nobody typed doesn't let the agent run again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_agent_that_carries_on_after_an_api_error_keeps_its_turn() {
        let later = TOOL.replace("10:00:05", "10:00:40");
        let out = run(&[P, TOOL, RES, ERR, RES, &later, DONE]);
        assert_eq!(at(&out), [("prompt", base("10:00:00")), ("agent_start", base("10:00:05")), ("reply_done", base("10:01:00"))]);
        let Kind::ReplyDone { reply_words, tools, .. } = &out[2].kind else { panic!() };
        assert_eq!((*reply_words, *tools), (4, 2));
    }

    #[test]
    fn an_api_error_ends_the_turn_at_the_error_whatever_closes_it() {
        let res = RES.replace("10:00:06", "10:00:20");
        let next = P.replace("10:00:00", "10:05:00");
        let done = |out: Vec<Found>| at(&out).into_iter().find(|(k, _)| *k == "reply_done");
        assert_eq!(done(run(&[P, TOOL, ERR, &res, &next])), Some(("reply_done", base("10:00:10"))));
        assert_eq!(done(run(&[P, TOOL, ERR, DUR])), Some(("reply_done", base("10:00:10"))));
        let esc = r#"{"type":"user","timestamp":"2026-11-19T10:00:30Z","message":{"role":"user","content":"[Request interrupted by user]"}}"#;
        assert_eq!(done(run(&[P, TOOL, ERR, esc])), Some(("reply_done", base("10:00:10"))));
    }

    #[test]
    fn an_agent_that_carries_on_after_an_api_error_and_turn_duration_runs_again() {
        let dur = DUR.replace("10:01:01", "10:00:11");
        let later = TOOL.replace("10:00:05", "10:00:50");
        let out = run(&[P, TOOL, RES, ERR, &dur, &later, DONE]);
        let start = [("prompt", base("10:00:00")), ("agent_start", base("10:00:05")), ("reply_done", base("10:00:10"))];
        assert_eq!(at(&out), [&start[..], &[("agent_start", base("10:00:50")), ("reply_done", base("10:01:00"))]].concat());
        let synthetic = r#"{"type":"assistant","timestamp":"2026-11-19T10:00:50Z","message":{"model":"<synthetic>","stop_reason":"stop_sequence","content":[{"type":"text","text":"No response requested."}]}}"#;
        assert_eq!(at(&run(&[P, TOOL, RES, ERR, &dur, synthetic])), start, "a line Claude Code writes itself is not the agent");
    }

    #[test]
    fn a_queued_prompt_t3_code_sent_after_an_api_error_does_not_let_the_agent_run_again() {
        let mut s = super::super::t3code::tests::store("claude-error");
        s.thread("p1", "s1");
        s.message("p1", 10, "user", "web", "");
        s.message("p1", 40, "agent", "mcp", "");
        let mut t3 = T3Code::new(vec![s.path.clone()]);
        let day = |l: &str| l.replace("2026-11-19T10:", "2026-11-07T05:");
        let from_t3 = |l: &str| l.replacen(r#"{"type":"#, r#"{"entrypoint":"t3-code","type":"#, 1);
        let q = r#"{"type":"attachment","sessionId":"s1","timestamp":"2026-11-19T10:00:41Z","attachment":{"type":"queued_command","prompt":"also update the docs please","commandMode":"prompt","origin":{"kind":"human"}}}"#;
        let lines = [
            from_t3(&day(&P.replace("10:00:00", "10:00:11"))),
            day(&TOOL.replace("10:00:05", "10:00:12")),
            day(&ERR.replace("10:00:10", "10:00:15")),
            day(&DUR.replace("10:01:01", "10:00:16")),
            from_t3(&day(q)),
            day(&TOOL.replace("10:00:05", "10:00:45")),
        ];
        let (mut t, mut out) = (Turn::default(), Vec::new());
        for l in &lines {
            feed(&mut t, &serde_json::from_str(l).unwrap(), false, &mut t3, &mut out);
        }
        assert_eq!(out.iter().map(|f| f.kind.name()).collect::<Vec<_>>(), ["prompt", "agent_start", "reply_done"]);
    }

    #[test]
    fn an_agent_that_carries_on_long_after_an_api_error_runs_again() {
        let (dir, f, mut src) = source("api-error-late");
        append(&f, &[P, TOOL, RES, ERR].map(String::from));
        src.poll_at(base("10:00:30"));
        assert_eq!(at(&src.poll_at(base("10:01:30"))), [("reply_done", base("10:00:10"))]);
        let edit = TOOL.replace("10:00:05", "10:02:00").replace("/w/p/a.rs", "/w/p/b.rs");
        let done = DONE.replace("10:01:00", "10:03:00");
        append(&f, &[edit, RES.replace("10:00:06", "10:02:01"), done]);
        let out = src.poll_at(base("10:03:05"));
        assert_eq!(at(&out), [("agent_start", base("10:02:00")), ("reply_done", base("10:03:00"))]);
        let Kind::ReplyDone { reply_words, tools, files_changed, .. } = &out[1].kind else { panic!() };
        assert_eq!((*reply_words, *tools, *files_changed), (4, 1, 1));
        append(&f, &[DONE.replace("10:01:00", "10:04:00")]);
        assert!(src.poll_at(base("10:04:05")).is_empty(), "runs again once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_turn_an_api_error_closed_still_runs_again_after_a_restart() {
        let (dir, f, mut src) = source("api-error-restart");
        append(&f, &[P, TOOL, RES, ERR].map(String::from));
        src.poll_at(base("10:00:30"));
        assert_eq!(at(&src.poll_at(base("10:01:30"))), [("reply_done", base("10:00:10"))]);
        let state = src.state();
        let mut src = Claude::without_t3(vec![dir.join("projects")]);
        src.restore(&state);
        append(&f, &[TOOL.replace("10:00:05", "10:02:00"), DONE.replace("10:01:00", "10:03:00")]);
        assert_eq!(at(&src.poll_at(base("10:03:05"))), [("agent_start", base("10:02:00")), ("reply_done", base("10:03:00"))]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn catching_up_ends_a_turn_at_the_error_like_reading_it_live() {
        let later = TOOL.replace("10:00:05", "10:02:00");
        let out = run(&[P, TOOL, RES, ERR, &later, DONE.replace("10:01:00", "10:03:00").as_str()]);
        let start = [("prompt", base("10:00:00")), ("agent_start", base("10:00:05")), ("reply_done", base("10:00:10"))];
        assert_eq!(at(&out), [&start[..], &[("agent_start", base("10:02:00")), ("reply_done", base("10:03:00"))]].concat());
    }

    #[test]
    fn a_session_marked_sdk_counts_once_history_shows_it_was_typed() {
        let (dir, f, mut src) = source("sdk-typed");
        append(&f, &[sdk(P), sdk(TOOL), sdk(ASK)]);
        assert!(src.poll_at(base("10:00:03")).is_empty(), "held until history shows the prompt");
        typed_at(&dir, base("10:00:00"));
        append(&f, &[sdk(ANSWER), sdk(DONE)]);
        let out = src.poll_at(base("10:01:02"));
        assert_eq!(names(&out).iter().map(|n| n.0).collect::<Vec<_>>(), ["prompt", "agent_start", "answered", "reply_done"]);
        assert!(matches!(&out[0].kind, Kind::Prompt { shape: Some(s), .. } if s.marked.is_some()), "{out:?}");

        let next = P.replace("10:00:00", "10:05:00");
        append(&f, &[sdk(&next)]);
        typed_at(&dir, base("10:05:00"));
        assert_eq!(at(&src.poll_at(base("10:05:01"))), [("prompt", base("10:05:00"))], "a prompt and its history line read together");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_a_program_drives_reports_only_its_edits() {
        let (dir, f, mut src) = source("sdk-script");
        let patch = r#"{"filePath":"/w/p/a.rs","structuredPatch":[{"lines":["+x"]}]}"#;
        append(&f, &[sdk(P), sdk(TOOL), sdk(&result("e1", patch)), sdk(ASK), sdk(ANSWER), sdk(DONE)]);
        assert!(src.poll_at(base("10:00:05")).is_empty());
        let out = src.poll_at(base("10:00:10"));
        assert_eq!(edits(&out), [("/w/p/a.rs".into(), 1, 0)]);
        assert_eq!(out.len(), 1);
        let next = P.replace("10:00:00", "10:05:00");
        append(&f, &[sdk(&next), sdk(&DONE.replace("10:01:00", "10:05:30"))]);
        assert!(src.poll_at(base("10:05:09")).is_empty());
        assert!(src.poll_at(base("10:05:40")).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_permission_prompt_for_a_long_write_shows_at_most_the_cap() {
        let long = "word ".repeat(5000);
        let call = format!(
            r#"{{"type":"assistant","sessionId":"s1","timestamp":"2026-11-19T10:00:05Z","message":{{"stop_reason":"tool_use","content":[{{"type":"tool_use","id":"w1","name":"Write","input":{{"file_path":"/w/p/a.txt","content":"{long}"}}}}]}}}}"#
        );
        let result = decided(result("w1", "null"), "user_temporary");
        let got = answers(&run(&[P, &call, &result, DONE]));
        assert!(matches!(got[0].1, Kind::Answered { shown_words: SHOWN_CAP, .. }), "{got:?}");
    }

    const WAKE: &str = r#"{"type":"user","sessionId":"s1","cwd":"/w/p","timestamp":"2026-11-19T10:05:00Z","origin":{"kind":"task-notification","producer":"session-task"},"message":{"role":"user","content":"<task-notification>\n<task-id>b1</task-id>\n<status>completed</status>\n</task-notification>"}}"#;
    const INT: &str = r#"{"type":"user","timestamp":"2026-11-19T10:05:10Z","message":{"role":"user","content":"[Request interrupted by user]"}}"#;

    fn later(line: &str, from: &str, to: &str) -> String {
        line.replace(&format!("2026-11-19T{from}Z"), &format!("2026-11-19T{to}Z"))
    }

    fn typed_turn() -> Vec<String> {
        [P, TOOL, RES, DONE, DUR].map(String::from).to_vec()
    }

    #[test]
    fn a_task_finishing_after_the_reply_wakes_the_agent_for_a_turn_nobody_typed() {
        let (tool, done) = (later(TOOL, "10:00:05", "10:05:03"), later(DONE, "10:01:00", "10:05:30"));
        let mut lines = typed_turn();
        lines.extend([WAKE.to_string(), tool.clone(), later(RES, "10:00:06", "10:05:04"), done.clone(), DUR.to_string()]);
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let out = run(&lines);
        assert_eq!(
            at(&out),
            [
                ("prompt", base("10:00:00")),
                ("agent_start", base("10:00:05")),
                ("reply_done", base("10:01:00")),
                ("agent_start", base("10:05:00")),
                ("reply_done", base("10:05:30"))
            ]
        );
        let Kind::ReplyDone { reply_words, tools, files_changed, session, .. } = &out[4].kind else { panic!() };
        assert_eq!((*reply_words, *tools, *files_changed, session.as_str()), (4, 1, 1, "s1"), "the wake's turn counts its own work");

        let mid = [P, TOOL, WAKE, RES, &done];
        assert_eq!(names(&run(&mid)).iter().map(|n| n.0).collect::<Vec<_>>(), ["prompt", "agent_start", "reply_done"], "a wake-up in a running turn is that turn");

        assert_eq!(run(&lines[..6]).len(), 3, "a wake-up the model doesn't answer is nothing");
        let slow = later(&tool, "10:05:03", "10:15:30");
        assert_eq!(run(&[P, TOOL, DONE, DUR, WAKE, &slow]).len(), 3, "an answer minutes later isn't the wake-up's");
        assert_eq!(run(&[WAKE, &tool, &done]).len(), 0, "no typed turn before it");
    }

    #[test]
    fn a_wake_up_the_model_answers_starts_the_turn_at_the_newest_one_and_an_interrupt_drops_it() {
        let (tool, done) = (later(TOOL, "10:00:05", "10:07:03"), later(DONE, "10:01:00", "10:07:30"));
        let wake2 = later(WAKE, "10:05:00", "10:07:00");
        let out = run(&[P, TOOL, DONE, DUR, WAKE, &wake2, &tool, &done]);
        assert_eq!(at(&out)[3..], [("agent_start", base("10:07:00")), ("reply_done", base("10:07:30"))]);
        assert_eq!(run(&[P, TOOL, DONE, DUR, WAKE, INT, &tool, &done]).len(), 3);
        let again = later(WAKE, "10:05:00", "10:09:00");
        let tool2 = later(TOOL, "10:00:05", "10:09:02");
        let out = run(&[P, TOOL, DONE, DUR, WAKE, &tool, &done, DUR, &again, &tool2, &later(DONE, "10:01:00", "10:09:20")]);
        assert_eq!(out.iter().filter(|f| f.kind.name() == "prompt").count(), 1, "wake-ups earn no typing");
        assert_eq!(at(&out).iter().filter(|(k, _)| *k == "agent_start").count(), 3);
    }

    #[test]
    fn a_wake_up_after_an_api_error_starts_where_it_woke_and_runs_once() {
        let (tool, done) = (later(TOOL, "10:00:05", "10:05:03"), later(DONE, "10:01:00", "10:05:30"));
        let dur = DUR.replace("10:01:01", "10:00:11");
        let out = run(&[P, TOOL, RES, ERR, &dur, WAKE, &tool, &done]);
        assert_eq!(at(&out)[3..], [("agent_start", base("10:05:00")), ("reply_done", base("10:05:30"))]);
        let error = later(ERR, "10:00:10", "10:05:02");
        let out = run(&[P, TOOL, DONE, DUR, WAKE, &error, &tool, &done]);
        assert_eq!(at(&out).len(), 3, "an api error isn't the answer, and the wake-up doesn't wait for a later one");
    }

    #[test]
    fn a_wake_up_survives_a_restart_in_any_line() {
        let (tool, done) = (later(TOOL, "10:00:05", "10:05:03"), later(DONE, "10:01:00", "10:05:30"));
        let mut lines = typed_turn();
        lines.extend([WAKE.to_string(), tool, later(RES, "10:00:06", "10:05:04"), done, DUR.to_string()]);
        let tagged: Vec<String> = lines.iter().enumerate().map(|(i, l)| tag(l, &format!("u{i}"), "s1")).collect();
        let whole = {
            let (dir, f, mut src) = source("wake-whole");
            append(&f, &tagged);
            let out = src.poll_at(base("10:10:00"));
            let _ = std::fs::remove_dir_all(&dir);
            at(&out)
        };
        assert_eq!(whole.len(), 5);
        for cut in 1..tagged.len() {
            let (dir, f, mut src) = source(&format!("wake-{cut}"));
            append(&f, &tagged[..cut]);
            let mut out = src.poll_at(base("10:10:00"));
            let state = src.state();
            let mut src = Claude::without_t3(vec![dir.join("projects")]);
            src.restore(&state);
            append(&f, &tagged[cut..]);
            out.extend(src.poll_at(base("10:10:00")));
            assert_eq!(at(&out), whole, "cut after {cut}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    const CMD: &str = r#"{"type":"user","sessionId":"s1","cwd":"/w/p","version":"2.1.330","timestamp":"2026-11-19T10:00:00Z","message":{"role":"user","content":"<command-message>review</command-message>\n<command-name>/review</command-name>\n<command-args>the parser change</command-args>"}}"#;
    const STDOUT: &str = r#"{"type":"user","sessionId":"s1","timestamp":"2026-11-19T10:00:00Z","message":{"role":"user","content":"<local-command-stdout></local-command-stdout>"}}"#;
    const META: &str = r#"{"type":"user","sessionId":"s1","isMeta":true,"timestamp":"2026-11-19T10:00:00Z","message":{"role":"user","content":[{"type":"text","text":"Review the parser change and report what you find."}]}}"#;

    fn typed_words(out: &[Found]) -> Vec<usize> {
        out.iter().filter_map(|f| if let Kind::Prompt { words, .. } = f.kind { Some(words) } else { None }).collect()
    }

    #[test]
    fn a_slash_command_a_person_typed_is_a_typed_prompt_and_what_it_injects_is_not() {
        let out = run(&[CMD, STDOUT, META, TOOL, RES, DONE, DUR]);
        assert_eq!(at(&out), [("prompt", base("10:00:00")), ("agent_start", base("10:00:05")), ("reply_done", base("10:01:00"))]);
        assert_eq!(typed_words(&out), [4], "the command and its arguments, not the text it injects");
        assert!(matches!(&out[0].kind, Kind::Prompt { version: Some(v), .. } if v == "2.1.330"));

        let clear = later(CMD, "10:00:00", "10:05:00").replace("review", "clear").replace("the parser change", "");
        let human = later(P, "10:00:00", "10:05:20");
        let out = run(&[&clear, &later(STDOUT, "10:00:00", "10:05:00"), &human, TOOL, DONE]);
        assert_eq!(typed_words(&out), [7], "a command that only runs locally is no prompt");

        let wake = later(META, "10:00:00", "10:05:00");
        let (tool, done) = (later(TOOL, "10:00:05", "10:05:03"), later(DONE, "10:01:00", "10:05:30"));
        let out = run(&[P, TOOL, DONE, DUR, &wake, &tool, &done]);
        assert_eq!(at(&out)[3..], [("agent_start", base("10:05:00")), ("reply_done", base("10:05:30"))], "text a hook or skill adds on its own wakes the agent");
        assert_eq!(typed_words(&out), [7]);

        let (cmd, slow) = (later(CMD, "10:00:00", "10:05:00"), later(META, "10:00:00", "10:05:30"));
        let (tool, done) = (later(&tool, "10:05:03", "10:05:33"), later(&done, "10:05:30", "10:05:50"));
        let out = run(&[P, TOOL, DONE, DUR, &cmd, &slow, &tool, &done]);
        assert_eq!(typed_words(&out), [7], "text long after a command isn't its own");
        assert_eq!(at(&out)[3..], [("agent_start", base("10:05:30")), ("reply_done", base("10:05:50"))]);

        let sdk_out = run(&[&sdk(CMD), STDOUT, META, TOOL, DONE]);
        assert!(sdk_out.is_empty(), "{:?}", at(&sdk_out));
        let mid = run(&[P, TOOL, &later(CMD, "10:00:00", "10:00:06"), META, DONE]);
        assert_eq!(typed_words(&mid), [7], "a command typed over a running turn is not a prompt");
    }

    #[test]
    fn a_wake_up_t3_code_sends_is_no_prompt_and_the_turn_the_agent_answers_it_with_is_agent_time() {
        let mut store = super::super::t3code::tests::store("claude-woke-turn");
        store.thread("p1", "s1");
        store.message("p1", 10, "user", "web", "");
        let mut t3 = T3Code::new(vec![store.path.clone()]);
        let day = |l: &str| l.replace("2026-11-19T10:", "2026-11-07T05:");
        let from_t3 = |l: &str| l.replacen(r#"{"type":"#, r#"{"entrypoint":"t3-code","type":"#, 1);
        let wake = r#"{"type":"user","sessionId":"s1","timestamp":"2026-11-07T05:05:00Z","message":{"role":"user","content":"Delegated task node:delegate-1 finished, here is what it found"}}"#;
        let lines = [
            from_t3(&day(&P.replace("10:00:00", "10:00:11"))),
            day(TOOL),
            day(DONE),
            from_t3(wake),
            day(&later(TOOL, "10:00:05", "10:05:03")),
            day(&later(DONE, "10:01:00", "10:05:30")),
        ];
        let (mut t, mut out) = (Turn::default(), Vec::new());
        for l in &lines {
            feed(&mut t, &serde_json::from_str(l).unwrap(), false, &mut t3, &mut out);
        }
        assert_eq!(out.iter().map(|f| f.kind.name()).collect::<Vec<_>>(), ["prompt", "agent_start", "reply_done", "agent_start", "reply_done"]);
        assert_eq!(out[3].ts, crate::parse::timestamp(&serde_json::from_str::<Value>(wake).unwrap()).unwrap());
        let unknown = from_t3(&day(&P.replace("10:00:00", "10:04:00")));
        let mut t = Turn::load(Path::new("/x/s1.jsonl"), &t.save());
        let mut out = Vec::new();
        for l in [&unknown, &day(&later(TOOL, "10:00:05", "10:04:03")), &day(&later(DONE, "10:01:00", "10:04:30"))] {
            feed(&mut t, &serde_json::from_str(l).unwrap(), false, &mut t3, &mut out);
        }
        assert!(out.is_empty(), "a prompt the store doesn't show typed is no wake-up and ends them: {:?}", at(&out));
    }

    #[test]
    fn a_second_account_added_in_t3_code_is_read_from_then_on() {
        let home = std::env::temp_dir().join(format!("kairos-claude-account-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let (usual, t3) = (home.join("usual/projects"), home.join("t3"));
        let logs = home.join("work/projects/-w-p");
        for d in [&usual, &t3.join("userdata"), &logs] {
            std::fs::create_dir_all(d).unwrap();
        }
        let write = |name: &str| std::fs::write(logs.join(name), [P, TOOL].join("\n") + "\n").unwrap();
        write("old.jsonl");
        let new = || Claude { accounts: Accounts::in_homes("claudeAgent", vec![t3.clone()]), ..Claude::with_t3(vec![usual.clone()], T3Code::new(Vec::new())) };
        let prompts = |src: &mut Claude| src.poll().iter().filter(|f| matches!(f.kind, Kind::Prompt { .. })).count();
        let mut src = new();
        assert_eq!(prompts(&mut src), 0);
        let settings = json!({ "providerInstances": { "work": { "driver": "claudeAgent", "config": { "homePath": home.join("work") } } } });
        std::fs::write(t3.join("userdata/settings.json"), settings.to_string()).unwrap();
        assert_eq!(prompts(&mut src), 0, "what it already held is history");
        write("one.jsonl");
        assert_eq!(prompts(&mut src), 1);
        let state = src.state();
        write("two.jsonl");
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
        let say = r#"{"type":"assistant","timestamp":"2026-11-19T10:00:03Z","message":{"model":"claude-opus-5-5","stop_reason":"tool_use","content":[{"type":"text","text":"Looking at it."}]}}"#;
        assert_eq!(wrote(&run(&[P, say, TOOL, RES, DONE])), [(50, 3), (0, 4)]);
        let after = |saved: fn(Value) -> Value| {
            let (mut t, mut t3, mut out) = (Turn::default(), T3Code::new(Vec::new()), Vec::new());
            for l in [P, say] {
                feed(&mut t, &serde_json::from_str(l).unwrap(), false, &mut t3, &mut out);
            }
            let mut t = Turn::load(Path::new("/x/s1.jsonl"), &saved(t.save()));
            feed(&mut t, &serde_json::from_str(DONE).unwrap(), false, &mut t3, &mut out);
            wrote(&out)
        };
        assert_eq!(after(|v| v), [(50, 3), (0, 4)]);
        let older = |mut v: Value| {
            v.as_object_mut().unwrap().remove("written");
            v
        };
        assert!(after(older).is_empty(), "saved by a version that kept no times");
    }
}
