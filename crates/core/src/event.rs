//! A device's record of focus time. Hack Club programs read it when they give out prizes, so events come only from what
//! the recorder saw.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::shape::Shape;

pub const VERSION: u32 = 1;
pub const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    AgentTerminal,
    Editor,
    Testing,
    BrowserUnknown,
    Other,
    Terminal,
    AgentApp,
    WebAgent,
    Docs,
    /// A making app on the frames list while frames are on.
    Making,
    #[serde(other)]
    Unknown,
}

impl Class {
    pub fn as_str(self) -> &'static str {
        match self {
            Class::AgentTerminal => "agent_terminal",
            Class::Editor => "editor",
            Class::Testing => "testing",
            Class::BrowserUnknown => "browser_unknown",
            Class::Other => "other",
            Class::Terminal => "terminal",
            Class::AgentApp => "agent_app",
            Class::WebAgent => "web_agent",
            Class::Docs => "docs",
            Class::Making => "making",
            Class::Unknown => "unknown",
        }
    }
}

/// Most files a commit or diff event lists, the largest changes first. `files` still counts all.
pub const MAX_CHANGES: usize = 300;
pub const MAX_PATHS: usize = 20;
/// Longer paths are counted but not listed.
pub const MAX_PATH_LEN: usize = 400;

/// Binary files count no lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    pub added: u32,
    pub removed: u32,
}

/// From a wakatime plugin's heartbeat: the cursor's line and column and the file's length. Positions only, never text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<u32>,
}

/// From git's reflog: the action only, never the message. `Arrived` is a commit made elsewhere (pulled, fast-forwarded, reset or checked out to).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Via {
    Commit,
    Amend,
    CherryPick,
    Revert,
    Rebase,
    Arrived,
    #[serde(other)]
    Unknown,
}

/// An agent app whose own log can say a prompt was typed in it. Only these names ever leave the computer, never a window's title.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum App {
    ClaudeDesktop,
    CodexApp,
    OpencodeDesktop,
    AntigravityApp,
    T3Code,
    AmpApp,
    #[serde(other)]
    Unknown,
}

/// What a person sent a prompt from when it wasn't the agent's own window, as the harness names it. Only these names leave the computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SentFrom {
    Phone,
    Web,
    /// The harness doesn't say.
    #[serde(other)]
    Other,
}

/// How freely the agent could act when the prompt was sent, as the harness names it. Only these names leave the computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permissions {
    Default,
    AcceptEdits,
    Plan,
    Auto,
    DontAsk,
    BypassPermissions,
    #[serde(other)]
    Unknown,
}

/// A folder macOS guards with its own permission question. Only these names leave the computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Guarded {
    Documents,
    Desktop,
    Downloads,
    Icloud,
    /// An external or network drive.
    Volumes,
    #[serde(other)]
    Unknown,
}

/// How kairosd knew the window in front was the person's own program running. Only these names leave the computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Testing {
    /// A browser tab on a local port a program in the project listens on.
    Localhost,
    /// A browser tab on a web page file inside the project.
    File,
    /// A program whose file is inside the project.
    Program,
    /// A known runtime (node, python, java...) started in the project's folder.
    Runtime,
    /// Another program started in the project's folder.
    Folder,
    #[serde(other)]
    Unknown,
}

/// What the agent was waiting on when it asked the person something.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ask {
    Question,
    Plan,
    Permission,
    #[serde(other)]
    Unknown,
}

/// Why editor heartbeats don't come through Kairos. Only these names leave the computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoRelay {
    /// The API port isn't kairosd's.
    Port,
    /// Kairos gave the config back and hasn't taken it again.
    Parked,
    NotHeld,
    /// The config Kairos holds isn't the one this process's wakatime-cli would read.
    OtherPath,
    /// No `api_url` and no `api_key`.
    Emptied,
    Elsewhere,
    Unreadable,
    #[serde(other)]
    Unknown,
}

/// The only kinds of skipped session a reader event names. A harness lets any program put its own text where the kind goes,
/// so that text is never sent.
pub const SKIPPED_KINDS: [&str; 10] = [
    "thread:subagent",
    "thread:guardian_review",
    "thread:memory_consolidation",
    "thread:voice_chat",
    "thread:other",
    "source:exec",
    "source:custom",
    "source:internal",
    "source:subagent",
    "source:other",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Kind {
    Start {
        version: String,
        os: String,
    },
    Backends {
        focus: String,
        idle: String,
        /// Why no focus backend runs, when `focus` is `none` and there was more than one to try.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        focus_error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idle_error: Option<String>,
    },
    Prompt {
        words: usize,
        pasted: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        session: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shape: Option<Shape>,
        /// The harness's own version, where its logs say.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<String>,
        /// The agent app the harness's log says the person typed this in.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<App>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        permissions: Option<Permissions>,
        /// A keyed hash of the prompt's text that only this device can make. See `secret`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text_hash: Option<String>,
        /// When the person sent it, where the harness's log says and it's earlier than `ts`: a prompt sent while the agent
        /// works can wait in a queue and be written when it is delivered.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sent: Option<f64>,
        /// Set when it came from another device or app than the agent runs in, like a phone. See `credit_v18`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sent_from: Option<SentFrom>,
    },
    AgentStart {
        session: String,
    },
    ReplyDone {
        session: String,
        reply_words: usize,
        tools: usize,
        files_changed: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// When `reply_words` were written: (whole seconds before `ts`, words written then), oldest first. Empty when
        /// all of them were written at the end (only entries at 0 seconds) or the source has no time per message.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        wrote: Vec<(u32, u32)>,
    },
    /// The event's `ts` is when the person answered, `asked` when the agent asked. `shown_words` is how much the agent put in front of the person
    /// and `answer_words` how much they typed back (0 for a choice), counts only like `reply_words`.
    Answered {
        session: String,
        asked: f64,
        why: Ask,
        #[serde(default)]
        shown_words: usize,
        #[serde(default)]
        answer_words: usize,
    },
    Focus {
        class: Class,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        app: Option<App>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        testing: Option<Testing>,
        /// For an editor window with no project, its entry in kairosd's own list of editors.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        editor: Option<String>,
    },
    /// `input` is 15 hex digits of a u64 whose bit i is set when there was input in the second [ts - 60 + i, ts - 59 + i).
    /// `keys` is the same for key presses on a keyboard, and `injected` for input a program made (X11's XTEST devices).
    /// Each is absent when the backend can't tell.
    Present {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        keys: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        injected: Option<String>,
    },
    Idle {},
    FileSave {
        count: usize,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        paths: Vec<String>,
    },
    /// `authored` and `committed` are the dates git records, which whoever makes a commit can set to anything.
    Commit {
        sha: String,
        files: u32,
        added: u32,
        removed: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        authored: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committed: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<Via>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        changes: Vec<FileChange>,
        /// For an amend, the commit it replaced (HEAD before it, by the reflog): both were made, but only one stays.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replaces: Option<String>,
        /// When kairosd last read HEAD before its reflog recorded this commit being made, so it was made between this and
        /// the event's `ts`. None when that can't be shown (pulled or checked out, or kairosd lost track of the reflog).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        not_before: Option<f64>,
    },
    Diff {
        files: u32,
        added: u32,
        removed: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        changes: Vec<FileChange>,
    },
    /// Never credited: reviewers compare commits against these.
    AgentEdit {
        session: String,
        path: String,
        added: u32,
        removed: u32,
    },
    /// No sha when the command printed nothing (`git commit -q`): the server matches it by time.
    AgentCommit {
        session: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sha: Option<String>,
    },
    /// `at` is when the editor saw the activity (later than the event's `ts` for heartbeats the plugin queued while kairosd was down).
    /// Adds no time on its own: a hand-typed save vouches for editor time while an agent runs, and credit_v8 takes an editor
    /// window's project from the heartbeats sent while it was in front.
    Heartbeat {
        at: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        editor: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        category: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        write: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ai_lines: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        human_lines: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<Cursor>,
    },
    /// An "ai coding" heartbeat wakatime-cli made from an agent's log. `sent` ones came through the relay and went on to Hackatime. The
    /// others come from kairosd's own run of the person's wakatime-cli with AI sync on, which sends nothing anywhere: what Hackatime
    /// would get with AI sync on. `agent` is the agent's name from the heartbeat's user agent, `path` is relative to the project (none
    /// for heartbeats about the agent itself rather than a file). Never credited.
    AiHeartbeat {
        at: f64,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        sent: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        write: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ai_lines: Option<i64>,
    },
    /// How Hackatime is set up on this computer, written at start and when it changes. `relay`: Kairos holds the WakaTime config, so
    /// editor heartbeats come through it. `cli`: the version of the person's wakatime-cli, none when there is none. `shadow`:
    /// kairosd can run it with AI sync on (it has the API port, there is a wakatime-cli and its last run worked). `ai_sync`: whether the person's own
    /// config leaves AI sync on, none without a config.
    WakatimeSetup {
        relay: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cli: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        shadow: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ai_sync: Option<bool>,
        /// Set when `relay` is false.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        why: Option<NoRelay>,
    },
    /// The project root `from` now resolves to the event's project (a remote was added or the repo renamed), so the server can keep the earlier time with it.
    ProjectAlias {
        from: String,
    },
    /// Where the event's project is on the web, when its origin is on a host `project::is_repo_link` takes: a project id
    /// alone doesn't say the host. Never credited.
    ProjectRepo {
        url: String,
    },
    Pause {
        until: f64,
    },
    Resume {},
    /// The person chose Quit in the tray menu. Never credited.
    Quit {},
    /// The server's time from the reply to an accepted upload, as the server sent it.
    Receipt {
        token: String,
    },
    /// The computer just woke from this many seconds of sleep.
    Slept {
        secs: f64,
    },
    Screen {
        locked: bool,
    },
    /// What the event's harness reader went through in the last hour or so, as `sources::Health` counts it.
    Reader {
        read: u64,
        unreadable: u64,
        /// Sessions with new lines that the reader left out as not a person's, by kind (`SKIPPED_KINDS`).
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        skipped: BTreeMap<String, u64>,
        /// Seconds the slowest pass over all readers took, when it was slow.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        longest_pass: Option<u64>,
    },
    /// Uploads failed this many times, the first at `since`, before one went through just now.
    Uploads {
        failed: u32,
        since: f64,
    },
    /// The hypervisor kairosd runs under ("none" on real hardware) and whether the session is remote, where known.
    Machine {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        vm: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote: Option<bool>,
    },
    /// macOS keeps kairosd out of a folder a project is in (the person said no or hasn't answered yet), or let it back in.
    Blocked {
        folder: Guarded,
        blocked: bool,
    },
    /// How many folders `kairos exclude` keeps out, sent at start when there are some and whenever the list changes.
    Exclusions {
        count: u32,
    },
    /// A picture kairosd took of a making app's window in front (Experimental). `app` is the entry of the frames list it
    /// matched. `change` is the share of the picture that differs from the last one of the same window, none for the
    /// first. `picture` is the blake3 of the picture kept on the device, none when nothing changed and none was kept.
    /// `front` is how long the window had been in front, at most the 30 seconds since the last frame.
    Frame {
        app: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        change: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        picture: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        front: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pointer: Option<Pointer>,
    },
    /// The person deleted `picture`, taken at `at`: it and its making time are gone.
    FrameDeleted {
        picture: String,
        at: f64,
    },
    /// The person put `pictures` in the project `to`. `at` is when the first of them was taken.
    FrameProject {
        pictures: Vec<String>,
        at: f64,
        to: String,
    },
    /// A prompt an older kairosd recorded without saying it came from another device, or not at all, found in the agent's
    /// log later. `at` is the `ts` it has or would have had, `reply_at` and `reply_words` the reply before it, `done_at` and
    /// `done_words` the one that ended its turn. Adds no time on its own, only through `credit::with_late` once it is approved.
    LatePrompt {
        at: f64,
        session: String,
        words: usize,
        pasted: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sent: Option<f64>,
        sent_from: SentFrom,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_at: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_words: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        done_at: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        done_words: Option<usize>,
    },
    #[serde(other)]
    Unknown,
}

/// Where the pointer was over a frame's window in the time it covers, sampled a few times a second. `grid` counts the
/// samples in each cell of a 16 by 9 grid over the window (cell = row * 16 + column, cells with none left out),
/// `outside` the samples off the window. `moved` is how far it went, in thousandths of the window's diagonal. `clicks`
/// only where the system tells button presses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Pointer {
    pub grid: Vec<(u8, u16)>,
    #[serde(default)]
    pub outside: u16,
    pub moved: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clicks: Option<u32>,
}

pub const GRID_W: u8 = 16;
pub const GRID_H: u8 = 9;

pub const INPUT_WINDOW_SECS: f64 = 60.0;

/// Which of the 60 seconds before `ts` had input, from the unix seconds of the inputs.
pub fn input_bits(ts: f64, inputs: &[f64]) -> String {
    let start = ts - INPUT_WINDOW_SECS;
    let mut bits = 0u64;
    for &t in inputs {
        let i = (t - start).floor();
        if (0.0..INPUT_WINDOW_SECS).contains(&i) {
            bits |= 1 << i as u32;
        }
    }
    format!("{bits:015x}")
}

impl Kind {
    pub fn name(&self) -> &'static str {
        match self {
            Kind::Start { .. } => "start",
            Kind::Backends { .. } => "backends",
            Kind::Prompt { .. } => "prompt",
            Kind::AgentStart { .. } => "agent_start",
            Kind::ReplyDone { .. } => "reply_done",
            Kind::Answered { .. } => "answered",
            Kind::Focus { .. } => "focus",
            Kind::Present { .. } => "present",
            Kind::Idle {} => "idle",
            Kind::FileSave { .. } => "file_save",
            Kind::Commit { .. } => "commit",
            Kind::Diff { .. } => "diff",
            Kind::AgentEdit { .. } => "agent_edit",
            Kind::AgentCommit { .. } => "agent_commit",
            Kind::Heartbeat { .. } => "heartbeat",
            Kind::AiHeartbeat { .. } => "ai_heartbeat",
            Kind::WakatimeSetup { .. } => "wakatime_setup",
            Kind::ProjectAlias { .. } => "project_alias",
            Kind::ProjectRepo { .. } => "project_repo",
            Kind::Pause { .. } => "pause",
            Kind::Resume {} => "resume",
            Kind::Quit {} => "quit",
            Kind::Receipt { .. } => "receipt",
            Kind::Slept { .. } => "slept",
            Kind::Screen { .. } => "screen",
            Kind::Machine { .. } => "machine",
            Kind::Uploads { .. } => "uploads",
            Kind::Reader { .. } => "reader",
            Kind::Blocked { .. } => "blocked",
            Kind::Exclusions { .. } => "exclusions",
            Kind::Frame { .. } => "frame",
            Kind::FrameDeleted { .. } => "frame_deleted",
            Kind::FrameProject { .. } => "frame_project",
            Kind::LatePrompt { .. } => "late_prompt",
            Kind::Unknown => "unknown",
        }
    }

    /// The agent session an agent's event belongs to.
    pub fn session(&self) -> Option<&str> {
        match self {
            Kind::Prompt { session, .. }
            | Kind::AgentStart { session }
            | Kind::ReplyDone { session, .. }
            | Kind::Answered { session, .. }
            | Kind::AgentEdit { session, .. }
            | Kind::AgentCommit { session, .. } => Some(session),
            _ => None,
        }
    }

    /// Something the person or their agents did, not a fact recorded about a project (commits, diffs, renames, what an agent's tool calls changed) or a kind this version doesn't know.
    pub fn is_activity(&self) -> bool {
        matches!(
            self,
            Kind::Prompt { .. }
                | Kind::AgentStart { .. }
                | Kind::ReplyDone { .. }
                | Kind::Answered { .. }
                | Kind::Focus { .. }
                | Kind::Present { .. }
                | Kind::Idle {}
                | Kind::FileSave { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub v: u32,
    pub ts: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(flatten)]
    pub kind: Kind,
    #[serde(default)]
    pub prev: String,
    #[serde(default)]
    pub hash: String,
}

impl Event {
    pub fn new(ts: f64, project: Option<String>, kind: Kind) -> Event {
        Event { v: VERSION, ts, project, harness: None, kind, prev: String::new(), hash: String::new() }
    }

    pub fn seal(&mut self, prev: &str) {
        // A prompt's labels carry its words and never go into the chain. kairosd takes them off before this.
        if let Kind::Prompt { shape: Some(s), .. } = &mut self.kind {
            s.labels = None;
        }
        self.prev = prev.to_string();
        self.hash = String::new();
        let mut body = serde_json::to_value(&*self).expect("event serializes");
        // The server can't store a NUL, and a chain it refuses one event of can never upload again.
        if strip_nul(&mut body) {
            *self = serde_json::from_value(body.clone()).expect("event deserializes");
        }
        if let Value::Object(m) = &mut body {
            m.remove("hash");
        }
        self.hash = digest(prev, &body);
    }
}

fn strip_nul(v: &mut Value) -> bool {
    match v {
        Value::String(s) if s.contains('\0') => {
            s.retain(|c| c != '\0');
            true
        }
        Value::Array(a) => a.iter_mut().fold(false, |any, x| strip_nul(x) | any),
        Value::Object(m) => m.values_mut().fold(false, |any, x| strip_nul(x) | any),
        _ => false,
    }
}

struct HashWriter<'a>(&'a mut blake3::Hasher);

impl std::io::Write for HashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn canonical(v: &Value, w: &mut HashWriter<'_>) {
    use std::io::Write;
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            let _ = w.write_all(b"{");
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    let _ = w.write_all(b",");
                }
                let _ = serde_json::to_writer(&mut *w, k.as_str());
                let _ = w.write_all(b":");
                canonical(&m[k], w);
            }
            let _ = w.write_all(b"}");
        }
        Value::Array(a) => {
            let _ = w.write_all(b"[");
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    let _ = w.write_all(b",");
                }
                canonical(x, w);
            }
            let _ = w.write_all(b"]");
        }
        other => {
            let _ = serde_json::to_writer(&mut *w, other);
        }
    }
}

fn digest(prev: &str, body: &Value) -> String {
    let mut h = blake3::Hasher::new();
    h.update(prev.as_bytes());
    canonical(body, &mut HashWriter(&mut h));
    h.finalize().to_hex().to_string()
}

#[derive(Debug, Clone, PartialEq)]
pub struct Verified {
    pub events: usize,
    pub last_hash: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Broken {
    pub line: usize,
    pub reason: String,
}

pub fn verify_chain<'a>(
    lines: impl Iterator<Item = &'a str>,
    anchor: Option<&str>,
) -> Result<Verified, Broken> {
    let mut expected: Option<String> = anchor.map(str::to_string);
    let mut events = 0;
    for (i, line) in lines.enumerate() {
        let line_no = i + 1;
        if line.trim().is_empty() {
            continue;
        }
        let broken = |reason: &str| Broken { line: line_no, reason: reason.to_string() };
        let mut body: Value = serde_json::from_str(line).map_err(|_| broken("not valid JSON"))?;
        let hash = match &mut body {
            Value::Object(m) => match m.remove("hash") {
                Some(Value::String(h)) => h,
                _ => return Err(broken("missing hash")),
            },
            _ => return Err(broken("not a JSON object")),
        };
        let prev = match body.get("prev") {
            Some(Value::String(p)) => p.as_str(),
            _ => return Err(broken("missing prev")),
        };
        if let Some(exp) = &expected {
            if prev != exp.as_str() {
                return Err(broken("prev does not match the previous event's hash"));
            }
        }
        if digest(prev, &body) != hash {
            return Err(broken("hash does not match the event contents"));
        }
        expected = Some(hash);
        events += 1;
    }
    Ok(Verified { events, last_hash: expected.unwrap_or_else(|| GENESIS.to_string()) })
}

pub fn load_events_with(path: &Path, mut f: impl FnMut(Event)) -> std::io::Result<()> {
    use std::io::BufRead;
    let file = fs::File::open(path)?;
    let mut reader = std::io::BufReader::with_capacity(64 * 1024, file);
    // Bytes, as a damaged line can be anything.
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        if let Ok(e) = serde_json::from_slice::<Event>(&line) {
            f(e);
        }
    }
    Ok(())
}

pub fn load_events(path: &Path) -> std::io::Result<Vec<Event>> {
    let mut out = Vec::new();
    load_events_with(path, |e| out.push(e))?;
    Ok(out)
}

/// When a day starts here. Not always at 00:00: some places skip that hour when their clocks go forward.
pub fn day_start<T: chrono::TimeZone>(tz: &T, day: chrono::NaiveDate) -> f64 {
    let hours = (0..4).filter_map(|h| day.and_hms_opt(h, 0, 0));
    hours.filter_map(|t| tz.from_local_datetime(&t).earliest()).next().map_or(0.0, |t| t.timestamp() as f64)
}

pub fn log_files(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut files: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("events-") && n.ends_with(".jsonl"))
        })
        .collect();
    files.sort();
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_from_before_the_newer_facts_keep_their_hash() {
        for line in [
            r#"{"v":1,"ts":10.0,"kind":"focus","class":"editor"}"#,
            r#"{"v":1,"ts":10.0,"kind":"wakatime_setup","relay":false}"#,
            r#"{"v":1,"ts":10.0,"harness":"codex","kind":"reader","read":3,"unreadable":0}"#,
            r#"{"v":1,"ts":10.0,"harness":"codex","kind":"reply_done","session":"s","reply_words":40,"tools":1,"files_changed":0}"#,
        ] {
            let mut e: Event = serde_json::from_str(line).unwrap();
            e.seal(GENESIS);
            let mut kept: Value = serde_json::from_str(line).unwrap();
            kept["prev"] = GENESIS.into();
            kept["hash"] = e.hash.into();
            verify_chain([kept.to_string().as_str()].into_iter(), Some(GENESIS)).unwrap();
        }
    }

    #[test]
    fn the_newer_facts_survive_a_round_trip() {
        let skipped = BTreeMap::from([("source:custom".to_string(), 2), ("thread:subagent".to_string(), 1)]);
        let mut prev = GENESIS.to_string();
        let lines: Vec<String> = [
            (Kind::Focus { class: Class::Editor, app: None, testing: None, editor: Some("code".into()) }, r#""editor":"code""#),
            (Kind::WakatimeSetup { relay: false, cli: None, shadow: false, ai_sync: None, why: Some(NoRelay::OtherPath) }, r#""why":"other_path""#),
            (Kind::Reader { read: 3, unreadable: 0, skipped, longest_pass: Some(7) }, r#""skipped":{"source:custom":2,"thread:subagent":1},"longest_pass":7"#),
        ]
        .into_iter()
        .map(|(kind, json)| {
            let mut e = Event::new(10.0, None, kind);
            e.seal(&prev);
            prev = e.hash.clone();
            let line = serde_json::to_string(&e).unwrap();
            assert!(line.contains(json), "{line}");
            assert_eq!(serde_json::from_str::<Event>(&line).unwrap(), e);
            line
        })
        .collect();
        verify_chain(lines.iter().map(String::as_str), Some(GENESIS)).unwrap();
        let newer: Kind = serde_json::from_str(r#"{"kind":"wakatime_setup","relay":false,"why":"something_new"}"#).unwrap();
        assert!(matches!(newer, Kind::WakatimeSetup { why: Some(NoRelay::Unknown), .. }));
    }
}
