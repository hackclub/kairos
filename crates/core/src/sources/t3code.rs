use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde_json::{json, Value};

use super::antigravity;
use super::tail::real;
use crate::alive;
use crate::event::{App, Kind, SentFrom};

// T3 Code runs Claude Code, Codex, Pi and Antigravity, so the transcript shows one kind of prompt whether a
// person typed it in the app or an agent, the `t3 thread` command, a scheduled task or T3 Code itself sent it. T3 Code's
// own store says which: each message has `createdBy` (user, agent, system) and `creationSource` (web, mobile, mcp,
// provider, server), and each user message is a turn item stamped when it was sent, before the agent writes it down.

// $T3CODE_HOME, else ~/.t3 on every system (apps/desktop DesktopStatePaths, apps/server config.ts).
pub(crate) fn homes() -> Vec<PathBuf> {
    let mut homes: Vec<PathBuf> = std::env::var_os("T3CODE_HOME").filter(|h| !h.is_empty()).map(PathBuf::from).into_iter().collect();
    homes.extend(dirs::home_dir().map(|h| h.join(".t3")));
    distinct(homes)
}

// $T3CODE_HOME can be ~/.t3 spelled another way.
fn distinct(mut homes: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    homes.retain(|h| seen.insert(fs::canonicalize(h).unwrap_or_else(|_| h.clone())));
    homes
}

pub fn default_dbs() -> Vec<PathBuf> {
    homes().into_iter().map(|h| h.join("userdata").join("statev2.sqlite")).collect()
}

/// The config folders T3 Code's settings give its own Claude or Codex accounts, like `~/.codex-work`. Codex's
/// `shadowHomePath` is left out: it only links back to the shared home, so its logs would be read twice.
pub(crate) struct Accounts {
    driver: &'static str,
    settings: Vec<(PathBuf, Option<SystemTime>)>,
}

impl Accounts {
    pub fn new(driver: &'static str) -> Accounts {
        Accounts::in_homes(driver, homes())
    }

    pub fn none() -> Accounts {
        Accounts::in_homes("", Vec::new())
    }

    pub(crate) fn in_homes(driver: &'static str, homes: Vec<PathBuf>) -> Accounts {
        Accounts { driver, settings: homes.into_iter().map(|h| (h.join("userdata").join("settings.json"), None)).collect() }
    }

    /// The folders in every settings file that changed since the last call.
    pub fn changed(&mut self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for (path, read) in &mut self.settings {
            let Ok(at) = fs::metadata(&*path).and_then(|m| m.modified()) else { continue };
            if *read == Some(at) {
                continue;
            }
            // Half written: read again at the next call.
            let Some(v) = fs::read(&*path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { continue };
            *read = Some(at);
            let accounts = v.get("providerInstances").and_then(Value::as_object).into_iter().flat_map(|m| m.values());
            out.extend(
                accounts
                    .filter(|a| a.get("driver").and_then(Value::as_str) == Some(self.driver))
                    .filter_map(|a| a.pointer("/config/homePath").and_then(Value::as_str))
                    .filter_map(full_path),
            );
        }
        out
    }
}

/// `roots` and `folder` in each account's own config folder.
pub fn with_accounts(mut roots: Vec<PathBuf>, driver: &'static str, folder: &str) -> Vec<PathBuf> {
    for root in Accounts::new(driver).changed().into_iter().map(|h| h.join(folder)) {
        if !roots.iter().any(|r| real(r) == real(&root)) {
            roots.push(root);
        }
    }
    roots
}

fn full_path(p: &str) -> Option<PathBuf> {
    let p = p.trim();
    let path = match p.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => dirs::home_dir()?.join(rest.trim_start_matches(['/', '\\'])),
        _ => PathBuf::from(p),
    };
    path.is_absolute().then_some(path)
}

/// One of the app's projects.
#[derive(Clone, Debug, PartialEq)]
pub struct Listed {
    pub title: String,
    pub folder: PathBuf,
    /// The titles of its threads, where the store lists them.
    pub threads: Option<HashSet<String>>,
}

// The app's projects. Since 0.1.10 the window is titled after the open thread and its project.
// `None` when a store is there but can't be read, so a list read before stays.
pub fn try_projects(dbs: &[PathBuf]) -> Option<Vec<Listed>> {
    let read = |db: &PathBuf| -> rusqlite::Result<Vec<Listed>> {
        let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        conn.busy_timeout(Duration::from_millis(250))?;
        let mut stmt = match conn.prepare("SELECT title, workspace_root, project_id FROM projection_projects WHERE deleted_at IS NULL AND archived_at IS NULL") {
            // Older stores have no archived_at.
            Err(e) if e.to_string().contains("archived_at") => {
                conn.prepare("SELECT title, workspace_root, project_id FROM projection_projects WHERE deleted_at IS NULL")?
            }
            stmt => stmt?,
        };
        let projects = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, PathBuf::from(r.get::<_, String>(1)?), r.get::<_, String>(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut threads: HashMap<String, HashSet<String>> = HashMap::new();
        let listed = match conn.prepare("SELECT project_id, title FROM orchestration_v2_projection_threads WHERE project_id IS NOT NULL AND title IS NOT NULL") {
            Err(e) if e.to_string().contains("no such") => false,
            stmt => {
                for row in stmt?.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
                    let (project, title) = row?;
                    threads.entry(project).or_default().insert(title.trim().to_string());
                }
                true
            }
        };
        Ok(projects.into_iter().map(|(title, folder, id)| Listed { title, folder, threads: listed.then(|| threads.remove(&id).unwrap_or_default()) }).collect())
    };
    let mut all = Vec::new();
    for db in dbs.iter().filter(|db| db.exists()) {
        all.extend(read(db).ok()?);
    }
    Some(all)
}

#[derive(Debug, PartialEq)]
pub enum Titled<'a> {
    Folder(&'a Path),
    /// It names the project in this folder and a thread that isn't here: the window shows a project of the same name on
    /// another device.
    Elsewhere(&'a Path),
    Unknown,
}

/// What a thread with nothing sent yet is called, in each language T3 Code has. It is in no store.
const DRAFTS: [&str; 11] = [
    "New thread", "Neuer Thread", "Nouveau fil", "Nova thread", "Nowy wątek", "Nuevo hilo", "Ny tråd", "Новый тред", "新しいスレッド", "新建会话", "새 스레드",
];

/// The project a T3 Code window title names: `project / thread`, or `thread - project` (after a status and a colon)
/// with the screen reader title on. `Unknown` unless exactly one folder fits.
pub fn titled<'a>(title: &str, projects: &'a [Listed]) -> Titled<'a> {
    let title = title.trim();
    let mut fits: Vec<(&Path, bool)> = Vec::new();
    for p in projects.iter().filter(|p| !p.title.trim().is_empty()) {
        let name = p.title.trim();
        let after = title.strip_prefix(name).and_then(|rest| rest.strip_prefix(" / "));
        let before = title.strip_suffix(name).and_then(|rest| rest.strip_suffix(" - "));
        if after.is_none() && before.is_none() {
            continue;
        }
        let known = |t: &str| after == Some(t) || before.is_some_and(|b| b == t || b.strip_suffix(t).is_some_and(|status| status.ends_with(": ")));
        fits.push((&p.folder, DRAFTS.iter().any(|t| known(t)) || p.threads.as_ref().is_none_or(|all| all.iter().any(|t| known(t)))));
    }
    let one = |here: bool| {
        let mut folders = fits.iter().filter(|f| f.1 == here).map(|f| f.0);
        let first = folders.next()?;
        folders.all(|f| f == first).then_some(first)
    };
    match (fits.iter().any(|f| f.1), one(true), one(false)) {
        (true, Some(folder), _) => Titled::Folder(folder),
        (false, _, Some(folder)) => Titled::Elsewhere(folder),
        _ => Titled::Unknown,
    }
}

// Without the thread SQLite reads every item there is, gigabytes for someone who uses T3 Code a lot.
const ITEMS: &str = "
    SELECT (julianday(json_extract(i.payload_json, '$.startedAt')) - 2440587.5) * 86400.0,
           json_extract(m.payload_json, '$.createdBy'),
           json_extract(m.payload_json, '$.creationSource'),
           COALESCE(json_type(m.payload_json, '$.scheduledTaskId'), json_type(i.payload_json, '$.scheduledTaskId'),
                    json_type(m.payload_json, '$.senderThreadId'), json_type(i.payload_json, '$.senderThreadId'),
                    json_type(m.payload_json, '$.linkedSender'), json_type(i.payload_json, '$.linkedSender')),
           (julianday(json_extract(m.payload_json, '$.createdAt')) - 2440587.5) * 86400.0,
           json_extract(p.payload_json, '$.nativeThreadRef.nativeId'),
           COALESCE(json_type(m.payload_json, '$.idleCompaction'), json_type(i.payload_json, '$.idleCompaction')) IS NOT NULL
    FROM orchestration_v2_projection_provider_threads p
    LEFT JOIN orchestration_v2_projection_turn_items i
        ON i.thread_id = p.thread_id AND i.provider_thread_id = p.provider_thread_id AND i.type = 'user_message'
    LEFT JOIN orchestration_v2_projection_messages m ON m.message_id = json_extract(i.payload_json, '$.messageId')
    WHERE ?1 IS NULL OR json_extract(p.payload_json, '$.nativeThreadRef.nativeId') = ?1";

const ASKED: &str = "
    SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_runtime_requests
                   WHERE status = 'resolved' AND json_extract(payload_json, '$.nativeRequestRef.nativeId') = ?1)";

// A new session's id reaches T3 Code's store a moment after Claude Code writes the first prompt down.
const WAIT: Duration = Duration::from_millis(500);
const TRIES: usize = 4;
const FRESH_SECS: f64 = 15.0;
// A message is in the store well within this of being sent.
const STORED_SECS: f64 = 60.0;

#[derive(Clone)]
struct Item {
    at: f64,
    typed: Option<bool>,
    /// Another agent, a schedule or T3 Code itself sent it.
    agent: bool,
    phone: bool,
    /// When the person sent it. One sent while the agent works waits in T3 Code's queue until `at`.
    sent: Option<f64>,
}

pub struct T3Code {
    dbs: Vec<PathBuf>,
    unknown: HashSet<String>,
    /// Every session's messages and when they were read. See `read_all`.
    all: Option<(f64, HashMap<String, Vec<Item>>)>,
}

impl T3Code {
    pub fn new(dbs: Vec<PathBuf>) -> T3Code {
        T3Code { dbs, unknown: HashSet::new(), all: None }
    }

    /// Whether the prompt an agent got at `ts` in `session` is one a person typed in the T3 Code app, on this device or a phone. `after` is the
    /// prompt before it in the session. `None` when T3 Code's store does not say: no store, a layout this does not
    /// know, a session it never heard of, or a store it has locked.
    pub fn typed(&mut self, session: &str, after: Option<f64>, ts: f64) -> Option<bool> {
        self.check(session, after, ts, true)
    }

    /// Same as `typed`, without waiting for a fresh session to appear in the store: for logs that do not say whether
    /// T3 Code started them.
    pub fn typed_now(&mut self, session: &str, after: Option<f64>, ts: f64) -> Option<bool> {
        self.check(session, after, ts, false)
    }

    /// Reads every session at once, for going through old logs: finding one session's messages reads the whole store.
    pub(crate) fn read_all(&mut self) {
        let at = super::tail::now();
        let mut all = HashMap::new();
        for db in self.dbs.iter().rev() {
            match sessions(db, None) {
                Ok(found) => all.extend(found),
                Err(_) => return,
            }
        }
        self.all = Some((at, all));
    }

    /// Whether T3 Code's store knows `session`, without waiting.
    pub fn knows(&mut self, session: &str) -> bool {
        if self.unknown.contains(session) {
            return false;
        }
        self.dbs.iter().any(|db| matches!(items(db, session), Ok(Some(_))))
    }

    /// Whether T3 Code's store shows that no person sent the prompt an agent got at `ts`. A prompt it has no message for was
    /// typed somewhere else, and one that could be a person's or an agent's is taken as the person's.
    pub fn sent_by_agent(&mut self, session: &str, after: Option<f64>, ts: f64) -> bool {
        let wait = self.running();
        let Some(items) = self.items(session, ts, wait) else { return false };
        let sent: Vec<&Item> = items.iter().filter(|i| i.at <= ts && ts - i.at <= SENT_WITHIN && after.is_none_or(|a| i.at > a)).collect();
        let sent = if after.is_none() { &sent[sent.len().saturating_sub(1)..] } else { &sent[..] };
        !sent.is_empty() && sent.iter().all(|i| i.agent)
    }

    /// Whether no message T3 Code has is called `id`. `None` when its store can't say.
    pub fn lacks(&self, id: &str) -> Option<bool> {
        let known = |db: &PathBuf| -> rusqlite::Result<bool> {
            alive::moved();
            let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
            conn.busy_timeout(Duration::from_millis(250))?;
            conn.query_row("SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_messages WHERE message_id = ?1)", [id], |r| r.get(0))
        };
        for db in self.dbs.iter().filter(|db| db.exists()) {
            if known(db).ok()? {
                return Some(false);
            }
        }
        Some(true)
    }

    /// Whether T3 Code asked the person to approve the tool call `call` and they answered. `None` when its store can't say.
    pub fn asked(&self, call: &str) -> Option<bool> {
        let known = |db: &PathBuf| -> rusqlite::Result<bool> {
            alive::moved();
            let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
            conn.busy_timeout(Duration::from_millis(250))?;
            conn.query_row(ASKED, [call], |r| r.get(0))
        };
        let mut answer = None;
        for db in self.dbs.iter().filter(|db| db.exists()) {
            if known(db).ok()? {
                return Some(true);
            }
            answer = Some(false);
        }
        answer
    }

    fn running(&self) -> bool {
        self.dbs.iter().any(|db| {
            let wal = db.with_extension("sqlite-wal");
            [db, &wal].iter().any(|p| fs::metadata(p).and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|e| e < RUNNING)))
        })
    }

    fn check(&mut self, session: &str, after: Option<f64>, ts: f64, wait: bool) -> Option<bool> {
        verdict(&self.items(session, ts, wait)?, after, ts)
    }

    fn items(&mut self, session: &str, ts: f64, wait: bool) -> Option<Vec<Item>> {
        if let Some((_, all)) = self.all.as_ref().filter(|(at, _)| ts < at - STORED_SECS) {
            return all.get(session).cloned();
        }
        if self.unknown.contains(session) {
            return None;
        }
        let fresh = SystemTime::now().duration_since(UNIX_EPOCH).is_ok_and(|now| now.as_secs_f64() - ts < FRESH_SECS);
        let mut locked = false;
        for attempt in 0..TRIES {
            locked = false;
            for db in &self.dbs {
                match items(db, session) {
                    Ok(Some(items)) => return Some(items),
                    Ok(None) => {}
                    Err(e) => locked |= matches!(e.sqlite_error_code(), Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)),
                }
            }
            if !wait || !fresh || attempt + 1 == TRIES || !self.dbs.iter().any(|db| db.exists()) {
                break;
            }
            thread::sleep(WAIT);
        }
        // A store T3 Code had locked may know the session next time. Same for a fresh session we didn't wait for.
        if !locked && (wait || !fresh) {
            self.unknown.insert(session.to_string());
        }
        None
    }
}

// T3 Code's store was written this recently: it's running, so a session it doesn't know yet may be one it just started.
const RUNNING: Duration = Duration::from_secs(10);
// The agent logs a prompt within seconds of T3 Code's message, or after the turn it waited for.
const SENT_WITHIN: f64 = 600.0;

/// Notes on each prompt a person sent from the T3 Code app that it came from there, whichever agent's log it is in.
pub struct FromApp {
    t3: T3Code,
    /// Each session's last message a prompt was matched to.
    used: HashMap<String, f64>,
}

impl FromApp {
    pub fn new(dbs: Vec<PathBuf>) -> FromApp {
        FromApp { t3: T3Code::new(dbs), used: HashMap::new() }
    }

    /// See `T3Code::read_all`.
    pub fn read_all(&mut self) {
        self.t3.read_all();
    }

    /// The messages a prompt can still come after, for after a restart.
    pub fn state(&self) -> Option<Value> {
        let from = super::tail::now() - SENT_WITHIN;
        let recent: BTreeMap<&String, f64> = self.used.iter().filter(|(_, at)| **at > from).map(|(s, at)| (s, *at)).collect();
        (!recent.is_empty()).then(|| json!(recent))
    }

    pub fn restore(&mut self, state: &Value) {
        self.used.extend(state.as_object().into_iter().flatten().filter_map(|(s, at)| Some((s.clone(), at.as_f64()?))));
    }

    /// `thread` is what T3 Code's store calls the session, when that isn't its id.
    pub fn note(&mut self, ts: f64, kind: &mut Kind, thread: Option<&str>) {
        let Kind::Prompt { session, via: via @ None, sent, sent_from, .. } = kind else { return };
        let wait = self.t3.running();
        let Some(items) = self.t3.items(thread.unwrap_or(session), ts, wait) else { return };
        // Antigravity's times are whole seconds.
        let Some(item) = items.iter().rfind(|i| i.at <= ts + 1.0).filter(|i| ts - i.at <= SENT_WITHIN) else { return };
        // One message is one prompt, so a second prompt with no newer message was typed somewhere else, like `claude --resume`.
        if self.used.insert(session.clone(), item.at) == Some(item.at) || item.typed != Some(true) {
            return;
        }
        if item.phone {
            *sent_from = Some(SentFrom::Phone);
        } else {
            *via = Some(App::T3Code);
        }
        if sent.is_none() {
            *sent = item.sent.filter(|at| *at < ts - 1.0);
        }
    }
}

// The user messages T3 Code sent into the provider session `session`, oldest first. `None` when it has no such session.
fn items(db: &Path, session: &str) -> rusqlite::Result<Option<Vec<Item>>> {
    Ok(sessions(db, Some(session))?.remove(session))
}

// The user messages T3 Code sent into each provider session, or only into `session`.
fn sessions(db: &Path, session: Option<&str>) -> rusqlite::Result<HashMap<String, Vec<Item>>> {
    alive::moved();
    let mut out: HashMap<String, Vec<Item>> = HashMap::new();
    if !db.exists() {
        return Ok(out);
    }
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    conn.busy_timeout(Duration::from_millis(250))?;
    let mut stmt = conn.prepare(ITEMS)?;
    let rows = stmt.query_map([session], |r| {
        let item = (r.get::<_, Option<f64>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, Option<f64>>(4)?);
        Ok((r.get::<_, Option<String>>(5)?, item, r.get::<_, bool>(6)?))
    })?;
    for row in rows {
        let (Some(session), (at, by, source, other, sent), compaction) = row? else { continue };
        let items = out.entry(session).or_default();
        // T3 Code's own `/compact` before the cache expires or when the person comes back. The agent never logs it as a prompt.
        if compaction {
            continue;
        }
        // A provider thread with no user message yet comes back as one row of nulls.
        let Some(at) = at else { continue };
        let typed = match (by.as_deref(), source.as_deref()) {
            (Some(by), Some(source)) => Some(by == "user" && matches!(source, "web" | "mobile") && other.is_none()),
            _ => None,
        };
        let agent = by.as_deref().is_some_and(|by| by != "user") || other.is_some();
        items.push(Item { at, typed, agent, phone: source.as_deref() == Some("mobile"), sent });
    }
    out.values_mut().for_each(|items| items.sort_by(|a, b| a.at.total_cmp(&b.at)));
    Ok(out)
}

/// Whether the store at `db` still says who sent its newest messages, for `kairos doctor`. A T3 Code update that moves
/// this counts every prompt as the person's.
pub fn names_senders(db: &Path) -> rusqlite::Result<bool> {
    let mut items: Vec<Item> = sessions(db, None)?.into_values().flatten().collect();
    if items.is_empty() {
        let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        return conn.query_row("SELECT NOT EXISTS (SELECT 1 FROM orchestration_v2_projection_messages)", [], |r| r.get(0));
    }
    items.sort_by(|a, b| b.at.total_cmp(&a.at));
    Ok(items.iter().take(3).any(|i| i.typed.is_some()))
}

// The message behind a prompt was sent before `ts` and after the prompt before it, unless it waited in the queue behind
// another. So a prompt counts only when every message sent in that stretch was typed: an agent's message in it could be
// this prompt. With no prompt before it to go by, only the newest message is looked at.
fn verdict(items: &[Item], after: Option<f64>, ts: f64) -> Option<bool> {
    let sent: Vec<&Item> = items.iter().filter(|i| i.at <= ts).collect();
    let stretch = match after {
        Some(after) => sent.into_iter().filter(|i| i.at > after).collect(),
        None => sent.last().copied().into_iter().collect::<Vec<_>>(),
    };
    if stretch.iter().any(|i| i.typed.is_none()) {
        return None;
    }
    Some(!stretch.is_empty() && stretch.iter().all(|i| i.typed == Some(true)))
}

// T3 Code runs Antigravity over ACP in a folder of its own: providers/antigravity/<hash>/antigravity-acp, laid out like
// ~/.gemini/antigravity.
const ACP: &str = "antigravity-acp";

pub fn antigravity_roots() -> Vec<PathBuf> {
    homes().into_iter().map(|h| h.join("userdata").join("providers").join("antigravity")).collect()
}

pub(crate) fn list_antigravity(root: &Path, files: &mut Vec<PathBuf>) {
    for e in fs::read_dir(root).into_iter().flatten().flatten() {
        antigravity::list(&e.path().join(ACP), files);
    }
}

pub(crate) fn wants_antigravity(root: &Path, p: &Path) -> bool {
    p.strip_prefix(root).ok().and_then(|rest| rest.components().next()).is_some_and(|hash| antigravity::wants(&root.join(hash).join(ACP), p))
}

// T3 Code puts its instructions before the first prompt of a thread and (in older builds) its runtime info after every
// prompt. Antigravity cuts the middle out of a long prompt, which can take the end of the instructions
// with it.
pub(crate) fn unwrap_prompt(req: &str) -> &str {
    let req = req.trim_end().strip_suffix("</runtime_info>").and_then(|r| r.rfind("<runtime_info>").map(|i| &r[..i])).unwrap_or(req);
    let Some(rest) = req.trim_start().strip_prefix("<t3_code_instructions>") else { return req };
    const END: &str = "</t3_code_instructions>";
    let start = rest.find(END).map(|i| i + END.len()).or_else(|| rest.find("<truncated ").and_then(|i| rest[i..].find('>').map(|j| i + j + 1)));
    let body = &rest[start.unwrap_or(rest.len())..];
    let body = body.find("<user_request>").map_or(body, |i| &body[i + "<user_request>".len()..]);
    body.rfind("</user_request>").map_or(body, |i| &body[..i])
}

// When a task it delegated ends, T3 Code wakes the thread with a prompt it keeps no message for.
pub(crate) fn woke_thread(req: &str) -> bool {
    req.trim_start().starts_with("Delegated task node:")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const SCHEMA: &str = "
        CREATE TABLE orchestration_v2_projection_provider_threads (provider_thread_id TEXT PRIMARY KEY, thread_id TEXT, payload_json TEXT NOT NULL);
        CREATE TABLE orchestration_v2_projection_turn_items (turn_item_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, provider_thread_id TEXT, type TEXT NOT NULL, payload_json TEXT NOT NULL);
        CREATE INDEX items_thread_type ON orchestration_v2_projection_turn_items(thread_id, type);
        CREATE TABLE orchestration_v2_projection_messages (message_id TEXT PRIMARY KEY, payload_json TEXT NOT NULL);";

    pub(crate) struct Store {
        pub(crate) path: PathBuf,
        conn: Connection,
        n: usize,
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kairos-t3code-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    pub(crate) fn store(name: &str) -> Store {
        let path = scratch(name).join("statev2.sqlite");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        Store { path, conn, n: 0 }
    }

    impl Drop for Store {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.path.parent().unwrap());
        }
    }

    impl Store {
        pub(crate) fn thread(&self, id: &str, session: &str) {
            self.thread_for(id, "claudeAgent", session);
        }

        pub(crate) fn thread_for(&self, id: &str, driver: &str, session: &str) {
            let payload = serde_json::json!({
                "id": id,
                "driver": driver,
                "nativeThreadRef": { "driver": driver, "nativeId": session, "strength": "strong" },
            })
            .to_string();
            self.conn.execute("INSERT INTO orchestration_v2_projection_provider_threads VALUES (?1, 'app-' || ?1, ?2)", [id, &payload]).unwrap();
        }

        // `at` is seconds past 2026-11-07T05:00:00Z; `extra` goes into the message as more fields.
        pub(crate) fn message(&mut self, thread: &str, at: u32, by: &str, source: &str, extra: &str) {
            self.n += 1;
            let (item, message) = (format!("i{}", self.n), format!("m{}", self.n));
            let started = format!("2026-11-07T05:{:02}:{:02}.500Z", at / 60, at % 60);
            let payload = format!(r#"{{"id":"{item}","type":"user_message","messageId":"{message}","startedAt":"{started}","text":"hi"}}"#);
            self.conn.execute("INSERT INTO orchestration_v2_projection_turn_items VALUES (?1, 'app-' || ?2, ?2, 'user_message', ?3)", [&item, thread, &payload]).unwrap();
            let fields = if by.is_empty() { String::new() } else { format!(r#","createdBy":"{by}","creationSource":"{source}""#) };
            let payload = format!(r#"{{"id":"{message}","role":"user","text":"hi"{fields}{extra}}}"#);
            self.conn.execute("INSERT INTO orchestration_v2_projection_messages VALUES (?1, ?2)", [&message, &payload]).unwrap();
        }

        pub(crate) fn request(&self, call: &str, status: &str) {
            self.conn
                .execute_batch("CREATE TABLE IF NOT EXISTS orchestration_v2_projection_runtime_requests (runtime_request_id TEXT PRIMARY KEY, status TEXT NOT NULL, payload_json TEXT NOT NULL)")
                .unwrap();
            let payload = serde_json::json!({ "nativeRequestRef": { "driver": "claudeAgent", "nativeId": call, "strength": "strong" } }).to_string();
            self.conn.execute("INSERT INTO orchestration_v2_projection_runtime_requests VALUES ('request-' || ?1, ?2, ?3)", [call, status, &payload]).unwrap();
        }

        fn typed(&self, session: &str, after: Option<u32>, at: u32) -> Option<bool> {
            T3Code::new(vec![self.path.clone()]).typed(session, after.map(secs), secs(at))
        }
    }

    // 2026-11-07T05:00:00Z, well in the past so nothing waits for a fresh session.
    fn secs(at: u32) -> f64 {
        1_794_027_600.0 + f64::from(at)
    }

    #[test]
    fn one_sessions_messages_are_found_without_reading_every_item() {
        let mut s = store("plan");
        s.thread("p1", "s1");
        s.message("p1", 10, "user", "web", "");
        let mut stmt = s.conn.prepare(&format!("EXPLAIN QUERY PLAN {ITEMS}")).unwrap();
        let plan: Vec<String> = stmt.query_map(["s1"], |r| r.get(3)).unwrap().map(Result::unwrap).collect();
        assert!(plan.iter().any(|l| l.contains("SEARCH i USING INDEX items_thread_type")), "{plan:?}");
    }

    #[test]
    fn a_store_that_stopped_naming_senders_shows() {
        let mut s = store("names-senders");
        assert!(names_senders(&s.path).unwrap(), "nothing sent yet");
        s.thread("p1", "s1");
        s.message("p1", 10, "user", "web", "");
        assert!(names_senders(&s.path).unwrap());
        for at in [20, 30, 40] {
            s.message("p1", at, "", "", "");
        }
        assert!(!names_senders(&s.path).unwrap());
        s.conn.execute("UPDATE orchestration_v2_projection_turn_items SET type = 'prompt'", []).unwrap();
        assert!(!names_senders(&s.path).unwrap(), "messages no turn leads to");
        s.conn.execute_batch("ALTER TABLE orchestration_v2_projection_messages RENAME TO messages_v3").unwrap();
        assert!(names_senders(&s.path).is_err());
    }

    #[test]
    fn a_prompt_sent_from_the_app_says_so_and_when_it_was_sent() {
        let mut s = store("from-app");
        s.thread_for("p1", "opencode", "ses_1");
        s.message("p1", 10, "user", "web", "");
        s.message("p1", 100, "user", "web", r#","createdAt":"2026-11-07T05:00:40.000Z""#);
        s.message("p1", 200, "user", "mobile", "");
        s.message("p1", 300, "agent", "mcp", "");
        s.message("p1", 400, "user", "web", "");
        s.message("p1", 500, "agent", "mcp", "");
        s.message("p1", 520, "user", "web", "");
        let mut app = FromApp::new(vec![s.path.clone()]);
        let mut note = |session: &str, thread: Option<&str>, at: u32, via: Option<App>| {
            let mut kind = Kind::Prompt { words: 5, pasted: false, model: None, session: session.into(), shape: None, version: None, via, permissions: None, text_hash: None, sent: None, sent_from: None };
            app.note(secs(at), &mut kind, thread);
            let Kind::Prompt { via, sent, .. } = kind else { unreachable!() };
            (via, sent.map(|t| (t - secs(0)).round()))
        };
        assert_eq!(note("ses_1", None, 11, None), (Some(App::T3Code), None));
        assert_eq!(note("ses_1", None, 101, None), (Some(App::T3Code), Some(40.0)), "it waited behind the first one's turn");
        assert_eq!(note("ses_1", None, 201, None), (None, None), "sent from a phone");
        assert_eq!(note("ses_1", None, 301, None), (None, None), "sent by an agent");
        assert_eq!(note("ses_1", None, 401, None), (Some(App::T3Code), None));
        // The readers of Claude Code, Codex and Pi drop an agent's message, so the one at 500 never gets here.
        assert_eq!(note("ses_1", None, 521, None), (Some(App::T3Code), None), "after an agent's");
        assert_eq!(note("ses_1", None, 580, None), (None, None), "typed in a terminal after that");
        assert_eq!(note("ses_2", None, 11, None), (None, None), "typed in a terminal");
        assert_eq!(note("ses_1", None, 401, Some(App::CodexApp)), (Some(App::CodexApp), None));
        assert_eq!(note("header-id", Some("ses_1"), 11, None), (Some(App::T3Code), None), "Pi's is the path of its log");
        let mut app = FromApp::new(vec![s.path.clone()]);
        let mut kind = Kind::Prompt { words: 5, pasted: false, model: None, session: "ses_1".into(), shape: None, version: None, via: None, permissions: None, text_hash: None, sent: None, sent_from: None };
        app.note(secs(520 + 3600), &mut kind, None);
        assert!(matches!(kind, Kind::Prompt { via: None, .. }), "resumed in a terminal an hour later");
        let mut app = FromApp::new(vec![s.path.clone()]);
        app.note(secs(201), &mut kind, None);
        assert!(matches!(kind, Kind::Prompt { via: None, sent_from: Some(SentFrom::Phone), .. }));

        crate::sources::tail::CLOCK.set(Some(secs(580)));
        let typed = || Kind::Prompt { words: 5, pasted: false, model: None, session: "ses_1".into(), shape: None, version: None, via: None, permissions: None, text_hash: None, sent: None, sent_from: None };
        app.note(secs(521), &mut typed(), None);
        let saved = app.state().unwrap();
        let mut app = FromApp::new(vec![s.path.clone()]);
        app.restore(&saved);
        let mut kind = typed();
        app.note(secs(580), &mut kind, None);
        assert!(matches!(kind, Kind::Prompt { via: None, .. }), "typed in a terminal, after a restart");
        crate::sources::tail::CLOCK.set(Some(secs(521 + 600)));
        assert!(app.state().is_none(), "too old to matter");
        crate::sources::tail::CLOCK.set(None);
    }

    #[test]
    fn a_window_title_names_one_project_or_none() {
        let s = store("projects");
        s.conn.execute_batch("CREATE TABLE projection_projects (project_id TEXT, title TEXT, workspace_root TEXT, deleted_at TEXT);
            INSERT INTO projection_projects VALUES ('1', 'kairos', '/w/kairos', NULL), ('2', 'site', '/w/site', NULL), ('3', 'site / v2', '/w/v2', NULL),
            ('4', 'kairos', '/w/kairos', NULL), ('5', 'gone', '/w/gone', '2026-11-01T00:00:00Z'), ('6', 'twin', '/a/twin', NULL), ('7', 'twin', '/b/twin', NULL);").unwrap();
        let all = try_projects(&[s.path.clone(), s.path.with_file_name("missing.sqlite")]).unwrap();
        assert_eq!(all.len(), 6);
        let folder = |title: &str| match titled(title, &all) {
            Titled::Folder(p) => Some(p.to_string_lossy().into_owned()),
            _ => None,
        };
        assert_eq!(folder("kairos / Fix the parser test"), Some("/w/kairos".into()));
        assert_eq!(folder("Fix the parser test - kairos"), Some("/w/kairos".into()));
        assert_eq!(folder("Working: Fix the parser test - kairos"), Some("/w/kairos".into()));
        assert_eq!(folder("kairos / look at site / again"), Some("/w/kairos".into()));
        assert_eq!(folder("T3 Code (Beta)"), None);
        assert_eq!(folder("kairos"), None);
        assert_eq!(folder("kairosx / thread"), None);
        assert_eq!(folder("gone / thread"), None);
        // Two projects fit: `site` with a thread named `v2 / x`, or `site / v2`.
        assert_eq!(folder("site / v2 / x"), None);
        assert_eq!(folder("twin / thread"), None);
        assert_eq!(folder("kairos / compare - site"), None);
        assert_eq!(try_projects(&[s.path.with_file_name("missing.sqlite")]), Some(Vec::new()));
    }

    #[test]
    fn a_thread_that_is_not_here_is_another_devices() {
        let s = store("elsewhere");
        s.conn.execute_batch("CREATE TABLE projection_projects (project_id TEXT, title TEXT, workspace_root TEXT, deleted_at TEXT);
            CREATE TABLE IF NOT EXISTS orchestration_v2_projection_threads (project_id TEXT, title TEXT);
            INSERT INTO projection_projects VALUES ('1', 'web', '/w/web', NULL), ('2', 'twin', '/a/twin', NULL), ('3', 'twin', '/b/twin', NULL), ('4', 'empty', '/w/empty', NULL);
            INSERT INTO orchestration_v2_projection_threads (project_id, title) VALUES ('1', 'Fix the login'), ('2', 'Add tests'), ('3', 'Fix the login');").unwrap();
        let all = try_projects(std::slice::from_ref(&s.path)).unwrap();
        let (here, there) = (|p| Titled::Folder(Path::new(p)), |p| Titled::Elsewhere(Path::new(p)));
        assert_eq!(titled("web / Fix the login", &all), here("/w/web"));
        assert_eq!(titled("Working: Fix the login - web", &all), here("/w/web"));
        assert_eq!(titled("web / New thread", &all), here("/w/web"));
        assert_eq!(titled("web / Neuer Thread", &all), here("/w/web"));
        assert_eq!(titled("web / Fix the logout", &all), there("/w/web"));
        assert_eq!(titled("Working: Fix the logout - web", &all), there("/w/web"));
        assert_eq!(titled("empty / Fix the login", &all), there("/w/empty"));
        assert_eq!(titled("twin / Add tests", &all), here("/a/twin"), "the thread tells two of the same name apart");
        assert_eq!(titled("twin / Something else", &all), Titled::Unknown);
        assert_eq!(titled("other / Fix the login", &all), Titled::Unknown);
    }

    #[test]
    fn old_prompts_are_checked_against_one_read_of_the_store() {
        let mut s = store("all");
        s.thread("p1", "s1");
        s.message("p1", 10, "user", "mobile", "");
        let mut t3 = T3Code::new(vec![s.path.clone()]);
        t3.read_all();
        assert_eq!((t3.typed("s1", None, secs(11)), t3.typed("s2", None, secs(11))), (Some(true), None));
        s.message("p1", 30, "agent", "mcp", "");
        assert_eq!(t3.typed("s1", None, secs(31)), Some(true), "from the one read");
        t3.all.as_mut().unwrap().0 = secs(40);
        assert_eq!(t3.typed("s1", None, secs(31)), Some(false), "too close to that read, so looked up");
    }

    #[test]
    fn archived_projects_name_no_window_and_a_bad_store_reads_as_none() {
        let s = store("archived");
        s.conn.execute_batch("CREATE TABLE projection_projects (project_id TEXT, title TEXT, workspace_root TEXT, deleted_at TEXT, archived_at TEXT);
            INSERT INTO projection_projects VALUES ('1', 'kairos', '/w/kairos', NULL, NULL), ('2', 'kairos', '/old/kairos', NULL, '2026-11-02T00:00:00Z');").unwrap();
        let all = try_projects(std::slice::from_ref(&s.path)).unwrap();
        assert_eq!(all, [Listed { title: "kairos".into(), folder: PathBuf::from("/w/kairos"), threads: None }]);
        assert_eq!(titled("kairos / Fix Windows", &all), Titled::Folder(Path::new("/w/kairos")));
        let bad = s.path.with_file_name("bad.sqlite");
        fs::write(&bad, "not a database").unwrap();
        assert_eq!(try_projects(&[s.path.clone(), bad]), None);
    }

    #[test]
    fn a_session_asked_about_while_the_store_is_locked_is_asked_again() {
        let mut s = store("locked");
        s.thread("p1", "s1");
        s.message("p1", 10, "user", "web", "");
        let lock = Connection::open(&s.path).unwrap();
        lock.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let mut t3 = T3Code::new(vec![s.path.clone()]);
        assert_eq!(t3.typed("s1", None, secs(11)), None);
        lock.execute_batch("COMMIT").unwrap();
        assert_eq!(t3.typed("s1", None, secs(11)), Some(true));
        assert_eq!(t3.typed("nobody", None, secs(11)), None);
        assert!(t3.unknown.contains("nobody"));
    }

    #[test]
    fn the_same_t3_home_twice_is_read_once() {
        let dir = scratch("homes");
        let home = dir.join("t3");
        fs::create_dir_all(&home).unwrap();
        assert_eq!(distinct(vec![home.clone(), home.clone(), dir.join("other")]), [home.clone(), dir.join("other")]);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&home, dir.join("link")).unwrap();
            assert_eq!(distinct(vec![dir.join("link"), home.clone()]), [dir.join("link")]);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn t3s_wrapper_comes_off_what_it_hands_antigravity() {
        let first = "\n<t3_code_instructions>\n## T3 Code interaction mode: Default\nbe brief\n</t3_code_instructions>\n\n<user_request>\nfix the parser test\n</user_request><runtime_info>In case you're asked: T3 Code.</runtime_info>\n";
        assert_eq!(unwrap_prompt(first).trim(), "fix the parser test");
        let cut = "\n<t3_code_instructions>\n## T3 Code interaction mode\n<truncated 3641 bytes>\nend of a long prompt\n</user_request><runtime_info>x</runtime_info>\n";
        assert_eq!(unwrap_prompt(cut).trim(), "end of a long prompt");
        let older = "now add a test \n<runtime_info>In case you're asked: T3 Code.</runtime_info>\n";
        assert_eq!(unwrap_prompt(older).trim(), "now add a test");
        let plain = "what do <user_request> and <runtime_info> do";
        assert_eq!(unwrap_prompt(plain), plain);
        assert!(woke_thread("\nDelegated task node:delegated-task:command%3Amcp [completed]: done"));
        assert!(!woke_thread("what is a Delegated task node:"));
    }

    #[test]
    fn antigravity_runs_are_in_t3s_provider_folder() {
        let dir = scratch("acp");
        let root = dir.join("providers/antigravity");
        let log = root.join("h1/antigravity-acp/brain/c1/.system_generated/logs/transcript.jsonl");
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(&log, "").unwrap();
        fs::create_dir_all(root.join("h2/config")).unwrap();
        let mut found = Vec::new();
        list_antigravity(&root, &mut found);
        assert_eq!(found, [log.clone()]);
        assert!(wants_antigravity(&root, &log));
        assert!(!wants_antigravity(&root, &root.join("h1/config/brain/c1/.system_generated/logs/transcript.jsonl")));
        assert!(!wants_antigravity(&root, &root.join("h1/antigravity-acp/brain/c1/task.md")));
        assert!(!wants_antigravity(&root, &dir.join("elsewhere.jsonl")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_message_typed_in_the_app_counts() {
        let mut s = store("typed");
        s.thread("p1", "s1");
        s.message("p1", 10, "user", "web", "");
        assert_eq!(s.typed("s1", None, 11), Some(true));
        s.message("p1", 60, "user", "web", "");
        assert_eq!(s.typed("s1", Some(11), 61), Some(true));
    }

    #[test]
    fn messages_from_agents_tools_tasks_and_other_devices_do_not() {
        for (by, source, extra) in [
            ("agent", "mcp", ""),
            ("agent", "provider", ""),
            ("agent", "server", ""),
            ("system", "server", ""),
            ("user", "mcp", ""),
            ("user", "server", ""),
            ("user", "web", r#","scheduledTaskId":"task-1""#),
            ("user", "web", r#","senderThreadId":"thread-2""#),
            ("user", "web", r#","linkedSender":{"threadId":"t","environmentId":"e"}"#),
            ("user", "web", r#","idleCompaction":"beforeCacheExpires""#),
        ] {
            let mut s = store("others");
            s.thread("p1", "s1");
            s.message("p1", 10, by, source, extra);
            assert_eq!(s.typed("s1", None, 11), Some(false), "{by} {source} {extra}");
        }
    }

    #[test]
    fn an_agent_message_in_the_same_stretch_keeps_the_prompt_out() {
        let mut s = store("stretch");
        s.thread("p1", "s1");
        s.message("p1", 10, "user", "web", "");
        s.message("p1", 20, "user", "web", "");
        s.message("p1", 25, "agent", "mcp", "");
        // Either could be the prompt Claude Code got at 30.
        assert_eq!(s.typed("s1", Some(11), 30), Some(false));
        // Nothing was sent between 30 and 40, so the prompt at 40 came out of the queue: it may be the agent's.
        assert_eq!(s.typed("s1", Some(30), 40), Some(false));
        s.message("p1", 50, "user", "web", "");
        assert_eq!(s.typed("s1", Some(40), 51), Some(true));
    }

    #[test]
    fn t3_codes_own_compaction_does_not_hide_the_message_after_it() {
        let mut s = store("compaction");
        s.thread("p1", "s1");
        s.message("p1", 10, "user", "web", "");
        s.message("p1", 300, "agent", "server", r#","idleCompaction":"beforeCacheExpires""#);
        s.message("p1", 900, "user", "web", r#","idleCompaction":"onReturn""#);
        assert_eq!(s.typed("s1", Some(11), 901), Some(false));
        s.message("p1", 960, "user", "web", "");
        assert_eq!(s.typed("s1", Some(11), 961), Some(true));
        s.message("p1", 1000, "agent", "server", "");
        assert_eq!(s.typed("s1", Some(961), 1001), Some(false));
    }

    #[test]
    fn a_message_sent_after_the_prompt_is_not_it() {
        let mut s = store("after");
        s.thread("p1", "s1");
        s.message("p1", 10, "agent", "mcp", "");
        s.message("p1", 30, "user", "web", "");
        assert_eq!(s.typed("s1", None, 11), Some(false));
        assert_eq!(s.typed("s1", Some(11), 31), Some(true));
        let mut s = store("after2");
        s.thread("p1", "s1");
        s.message("p1", 30, "user", "web", "");
        assert_eq!(s.typed("s1", None, 11), Some(false));
    }

    #[test]
    fn sessions_are_kept_apart() {
        let mut s = store("apart");
        s.thread("p1", "s1");
        s.thread("p2", "s2");
        s.message("p1", 10, "agent", "mcp", "");
        s.message("p2", 10, "user", "web", "");
        assert_eq!(s.typed("s1", None, 11), Some(false));
        assert_eq!(s.typed("s2", None, 11), Some(true));
    }

    #[test]
    fn nothing_is_said_about_what_the_store_does_not_show() {
        let mut s = store("unknown");
        s.thread("p1", "s1");
        assert_eq!(s.typed("other", None, 11), None);
        // Written before T3 Code recorded who sent a message.
        s.message("p1", 10, "", "", "");
        assert_eq!(s.typed("s1", None, 11), None);

        let dir = scratch("missing");
        assert_eq!(T3Code::new(vec![dir.join("statev2.sqlite")]).typed("s1", None, secs(11)), None);
        let other = dir.join("other.sqlite");
        Connection::open(&other).unwrap().execute_batch("CREATE TABLE unrelated (x)").unwrap();
        assert_eq!(T3Code::new(vec![other]).typed("s1", None, secs(11)), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_with_no_message_yet_has_no_typed_prompt() {
        let s = store("empty");
        s.thread("p1", "s1");
        assert_eq!(s.typed("s1", None, 11), Some(false));
    }

    #[test]
    fn typed_now_does_not_cache_a_fresh_unknown_session_or_wait() {
        let mut s = store("now");
        let mut t3 = T3Code::new(vec![s.path.clone()]);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        assert_eq!(t3.typed_now("s1", None, now), None);
        assert!(!t3.unknown.contains("s1"));
        assert!(!t3.knows("s1"));
        s.thread_for("p1", "codex", "s1");
        s.message("p1", 10, "user", "web", "");
        assert!(t3.knows("s1"));
        assert_eq!(t3.typed_now("s1", None, secs(11)), Some(true));
        assert_eq!(t3.typed_now("old", None, secs(11)), None);
        assert!(t3.unknown.contains("old"));
    }

    #[test]
    fn accounts_are_the_folders_t3_code_gives_a_driver() {
        let home = scratch("accounts");
        let settings = home.join("userdata/settings.json");
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        let mut accounts = Accounts::in_homes("codex", vec![home.clone()]);
        assert!(accounts.changed().is_empty(), "no settings yet");
        fs::write(&settings, r#"{"providerInstances": {"codex": {"dri"#).unwrap();
        assert!(accounts.changed().is_empty());
        let work = home.join("codex-work");
        let all = serde_json::json!({ "providerInstances": {
            "codex": { "driver": "codex", "config": { "homePath": "" } },
            "codex_work": { "driver": "codex", "config": { "homePath": work, "shadowHomePath": home.join("shadow") } },
            "codex_home": { "driver": "codex", "config": { "homePath": "~/.codex-home" } },
            "codex_odd": { "driver": "codex", "config": { "homePath": "relative/path" } },
            "claude_work": { "driver": "claudeAgent", "config": { "homePath": home.join("claude-work") } },
        } });
        fs::write(&settings, all.to_string()).unwrap();
        let mut got = accounts.changed();
        got.sort();
        let mut want = vec![work, dirs::home_dir().unwrap().join(".codex-home")];
        want.sort();
        assert_eq!(got, want, "read again once it's whole");
        assert!(accounts.changed().is_empty(), "nothing new");
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_prompt_is_an_agents_only_when_the_store_shows_no_person_could_have_sent_it() {
        let mut s = store("by-agent");
        s.thread_for("p1", "opencode", "ses_1");
        s.message("p1", 10, "user", "web", "");
        s.message("p1", 100, "agent", "mcp", "");
        s.message("p1", 200, "user", "mobile", "");
        s.message("p1", 300, "user", "web", "");
        s.message("p1", 310, "agent", "mcp", "");
        s.message("p1", 400, "user", "web", r#","scheduledTaskId":"t1""#);
        let mut t3 = T3Code::new(vec![s.path.clone()]);
        let mut agent = |session: &str, after: Option<u32>, at: u32| t3.sent_by_agent(session, after.map(secs), secs(at));
        assert!(!agent("ses_1", None, 11));
        assert!(agent("ses_1", Some(11), 101));
        assert!(agent("ses_1", None, 101), "the first one read");
        assert!(!agent("ses_1", Some(101), 150), "typed in a terminal after it");
        assert!(!agent("ses_1", Some(101), 201), "from a phone");
        assert!(!agent("ses_1", Some(201), 320), "a person's and an agent's both waited");
        assert!(agent("ses_1", Some(320), 401), "scheduled");
        assert!(!agent("ses_1", Some(320), 401 + 3600));
        assert!(!agent("ses_2", None, 101), "not one of T3 Code's");
    }
}
