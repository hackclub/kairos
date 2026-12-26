use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{params, params_from_iter, Connection, OpenFlags};
use serde_json::{json, Map, Value};

use super::t3code::T3Code;
use super::{string_words, work, words, Found, Source, Written};
use crate::event::{App, Ask, Kind};
use crate::secret::prompt_hash;
use crate::{prompt_shape, prompt_stats};

const EDIT_TOOLS: [&str; 4] = ["edit", "write", "multiedit", "patch"];
const PATCH_MARKERS: [&str; 4] = ["*** Update File: ", "*** Add File: ", "*** Delete File: ", "*** Move to: "];
// opencode 2.2 renamed apply_patch to patch and bash to shell.
const WORK_TOOLS: [&str; 7] = ["edit", "write", "apply_patch", "patch", "bash", "shell", "question"];
const SHELL_TOOLS: [&str; 2] = ["bash", "shell"];
// Read at least this often (seconds) even when the files look unchanged: SQLite rewrites its log in place, and Windows can
// leave a file's time as it was while OpenCode holds it open.
const READ_ANYWAY: f64 = 15.0;
// Going through every row of a big store takes a while and nothing in it is sorted by when a row last changed. So most
// polls look only at messages made in the last RECENT_MS, and every EVERYTHING_AFTER seconds one looks at them all.
const RECENT_MS: i64 = 6 * 3_600_000;
const EVERYTHING_AFTER: f64 = 60.0;
// A prompt named less than SENT_MIN_MS or more than SENT_MAX_MS before it was written was not queued: the first is a
// normal prompt, the second a name we can't trust.
const SENT_MIN_MS: i64 = 1_000;
const SENT_MAX_MS: i64 = 600_000;

fn data_home() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| dirs::home_dir().map(|h| h.join(".local/share")))
        .unwrap_or_default()
}

pub fn default_db() -> PathBuf {
    data_home().join("opencode/opencode.db")
}

// The Kilo CLI is an opencode fork with the same database schema.
pub fn kilo_db() -> PathBuf {
    std::env::var_os("KILO_DB").map(PathBuf::from).unwrap_or_else(|| data_home().join("kilo/kilo.db"))
}

pub fn desktop_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(base) = dirs::data_dir() {
        dirs.extend(["rune-opencode.stable", "rune-opencode.beta", "rune-opencode"].map(|id| base.join(id)));
    }
    if let Some(base) = dirs::config_dir() {
        dirs.extend(["ai.opencode.desktop", "ai.opencode.desktop.beta", "ai.opencode.desktop.dev"].map(|id| base.join(id)));
    }
    dirs
}

/// The folder of the tab open in OpenCode desktop. Its window shows every project and its title doesn't say which,
/// but the app writes each window's open tab to its own store a moment after a switch (packages/app/src/shell/tabs).
/// `None` unless every window the app has open shows the same folder, since which one is in front can't be told.
pub fn desktop_folder(dirs: &[PathBuf]) -> Option<PathBuf> {
    // Rune holds an exclusive lock while it runs. An old Electron profile can still be on disk after the upgrade.
    let mut active = None;
    for dir in dirs {
        let db = dir.join("opencode.sqlite");
        if !db.is_file() {
            continue;
        }
        let conn = open(&db)?;
        conn.busy_timeout(Duration::ZERO).ok()?;
        match conn.query_row("PRAGMA schema_version", [], |_| Ok(())).map_err(|e| e.sqlite_error_code()) {
            Ok(()) => continue,
            Err(Some(rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt)) => continue,
            // Busy, or a moment in which it can't be opened.
            Err(_) => {}
        }
        let folder = rune_folder(&db)?;
        if active.as_ref().is_some_and(|f| *f != folder) {
            return None;
        }
        active = Some(folder);
    }
    if active.is_some() {
        return active;
    }
    let mut found: Option<PathBuf> = None;
    for dir in dirs {
        let Ok(settings) = std::fs::read_to_string(dir.join("opencode.settings")) else { continue };
        let settings: Value = serde_json::from_str(&settings).ok()?;
        let ids: Vec<&str> = settings["windowIds"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        if ids.is_empty() {
            continue;
        }
        let conn = open(&dir.join("drafts.sqlite"))?;
        for id in ids {
            let folder = window_folder(&conn, id, false)?;
            if found.as_ref().is_some_and(|f| *f != folder) {
                return None;
            }
            found = Some(folder);
        }
    }
    found
}

const COPY_PREFIX: &str = "kairos-opencode-";

/// A copy of the store is removed once it's read, but not when kairosd is killed while reading it. For its next start.
pub fn remove_copies() {
    remove_copies_in(&std::env::temp_dir());
}

fn remove_copies_in(temp: &Path) {
    for dir in std::fs::read_dir(temp).into_iter().flatten().flatten() {
        let ours = dir.file_name().to_str().is_some_and(|n| n.starts_with(COPY_PREFIX)) && dir.file_type().is_ok_and(|t| t.is_dir());
        let Some(files) = ours.then(|| std::fs::read_dir(dir.path()).ok()).flatten() else { continue };
        let is_store = |f: std::io::Result<std::fs::DirEntry>| f.is_ok_and(|f| f.file_name().to_str().is_some_and(|n| n.starts_with("opencode.sqlite")));
        if files.into_iter().all(is_store) {
            let _ = std::fs::remove_dir_all(dir.path());
        }
    }
}

struct Tab {
    stamp: Stamp,
    log: blake3::Hash,
    folder: Option<PathBuf>,
    read_ms: i64,
}

// Every look at a window can come from a thread of its own.
static LAST: Mutex<BTreeMap<PathBuf, Tab>> = Mutex::new(BTreeMap::new());

fn last() -> MutexGuard<'static, BTreeMap<PathBuf, Tab>> {
    LAST.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The app writes its store the moment a prompt is sent, and a copy made meanwhile is no good. The tab it last read
/// stands in for this long.
const TAB_KEEP_MS: i64 = 10_000;

fn rune_folder(db: &Path) -> Option<PathBuf> {
    let now = now_ms();
    if let Some(folder) = read_rune(db, now) {
        return folder;
    }
    last().get(db).filter(|t| (0..=TAB_KEEP_MS).contains(&(now - t.read_ms)))?.folder.clone()
}

// `None` when the store can't be read right now, `Some(None)` when it shows no one folder.
fn read_rune(db: &Path, now: i64) -> Option<Option<PathBuf>> {
    use std::io::Read;

    let wal = db.with_file_name("opencode.sqlite-wal");
    let before = stamp(db);
    if before[0].0.saturating_add(before[1].0) > 64 * 1024 * 1024 || (1..32).contains(&before[1].0) {
        return None;
    }
    // A TRUNCATE checkpoint leaves an empty WAL. All the committed state is then in the main file.
    let (latest, size) = if before[1].0 == 0 { (db, before[0].0) } else { (wal.as_path(), before[1].0) };
    let fingerprint = |path: &Path| {
        let file = std::fs::File::open(path).ok()?;
        Some(blake3::Hasher::new().update_reader(file.take(size + 1)).ok()?.finalize())
    };
    let hash = fingerprint(latest)?;
    // Focus checks every three seconds. Don't copy an unchanged store each time. Windows can leave both
    // file times unchanged while SQLite reuses pages in the WAL, so compare the log itself.
    if let Some(tab) = last().get_mut(db).filter(|t| t.stamp == before && t.log == hash) {
        tab.read_ms = now;
        return Some(tab.folder.clone());
    }
    let mut tmp = tempfile::Builder::new();
    tmp.prefix(COPY_PREFIX);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let dir = tmp.tempdir().ok()?;
    let copy = dir.path().join("opencode.sqlite");
    let log = dir.path().join("opencode.sqlite-wal");
    for (from, to, (len, _)) in [(db, &copy, before[0]), (wal.as_path(), &log, before[1])] {
        let mut file = std::fs::File::open(from).ok()?.take(len + 1);
        let mut target = std::fs::File::create(to).ok()?;
        if std::io::copy(&mut file, &mut target).ok()? != len || (from == latest && fingerprint(to)? != hash) {
            return None;
        }
    }
    // SQLite reads up to the last complete commit. Discard a copy made across a checkpoint.
    if stamp(db) != before || fingerprint(latest)? != hash {
        return None;
    }
    let conn = open(&copy)?;
    let folder = rune_window(&conn);
    last().insert(db.to_owned(), Tab { stamp: before, log: hash, folder: folder.clone(), read_ms: now });
    Some(folder)
}

fn rune_window(conn: &Connection) -> Option<PathBuf> {
    let ids: String = conn.query_row("SELECT value FROM state WHERE name = 'opencode.settings' AND key = 'windowIds'", [], |r| r.get(0)).ok()?;
    let mut found = None;
    for id in serde_json::from_str::<Vec<String>>(&ids).ok()? {
        let folder = window_folder(conn, &id, true)?;
        if found.as_ref().is_some_and(|f| *f != folder) {
            return None;
        }
        found = Some(folder);
    }
    found
}

/// The folder of the session the person last typed in from OpenCode's TUI. OpenCode 2's `/cd` moves a session to another
/// folder while the TUI process stays in the one it started in, so a TUI window can't take its project from the process.
/// Reads only the newest rows, and gives `None` when the newest prompt since `since_ms` came from OpenCode's own app.
pub fn tui_folder(db: &Path, since_ms: i64) -> Option<PathBuf> {
    let c = open(db)?;
    let Some(Schema::V2 { .. }) = Schema::detect(&c) else {
        return None;
    };
    let (dir, app): (Option<String>, i64) = c
        .query_row(
            "SELECT s.directory, COALESCE(json_type(m.data, '$.metadata') = 'object', 0)
             FROM session_message m JOIN session_v2 s ON s.id = m.session_id
             WHERE m.rowid > (SELECT MAX(rowid) FROM session_message) - 500 AND m.type = 'user' AND s.parent_id IS NULL
               AND m.time_created >= ?1
             ORDER BY m.time_created DESC LIMIT 1",
            [since_ms],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()?;
    (app == 0).then(|| dir.map(PathBuf::from)).flatten()
}

// Only tabs on the app's own server: a folder on another machine says nothing about this one.
fn window_folder(conn: &Connection, id: &str, rune: bool) -> Option<PathBuf> {
    let name = format!("opencode.window.{id}.dat");
    let get = |key: &str| -> Option<Value> {
        let v: String = conn.query_row("SELECT value FROM state WHERE name = ?1 AND key = ?2", params![name, key], |r| r.get(0)).ok()?;
        serde_json::from_str(&v).ok()
    };
    let recent = get("tabs.recent")?;
    let key = recent["key"].as_str()?;
    // Home keeps the key of the last tab visited.
    if rune {
        let url = get("lastActiveUrl")?;
        let page = url.as_str()?;
        if let Some(draft) = key.strip_prefix("draft:") {
            if page != format!("/new-session?draftId={draft}") {
                return None;
            }
        } else {
            let route = key.split_once('\n')?.1;
            // A subagent opens in its parent's tab. The page and the tab still have to be on the same server.
            if let Some(child) = recent["routeSessionId"].as_str() {
                let (base, _) = route.rsplit_once("/session/")?;
                if child.is_empty() || page != format!("{base}/session/{child}") {
                    return None;
                }
            } else if page != route {
                return None;
            }
        }
    }
    let folder = match key.strip_prefix("draft:") {
        Some(draft) => {
            let tabs = get("tabs")?;
            let tab = tabs.as_array()?.iter().find(|t| t["type"] == "draft" && t["draftID"] == draft)?;
            (tab["server"] == "sidecar").then(|| tab["directory"].as_str().map(str::to_string)).flatten()?
        }
        None => {
            let (server, _) = key.split_once('\n')?;
            (server == "sidecar").then_some(())?;
            get("tabs.info")?[key]["directory"].as_str()?.to_string()
        }
    };
    Some(PathBuf::from(folder))
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

fn quoted(names: &[&str]) -> String {
    names.iter().map(|n| format!("'{n}'")).collect::<Vec<_>>().join(", ")
}

fn secs(ms: i64) -> f64 {
    ms as f64 / 1000.0
}

// opencode 1.x keeps message/part tables; 2.x writes session_v2/session_message (assistant parts
// live inside the message JSON) and leaves the old tables as a stale copy. 2.4 saves each assistant
// part as a session_part row instead and leaves the message's content empty.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Schema {
    Legacy,
    V2 { rows: bool },
}

// A session's assistant parts in either place. One message can hold both, the rows first.
fn v2_parts(rows: bool) -> String {
    let inline = "SELECT m.id AS msg, m.seq AS seq, 1 AS src, c.key AS ord, json_extract(c.value, '$.type') AS type,
            c.value AS value, m.time_created AS created, m.time_updated AS updated
         FROM session_message m, json_each(m.data, '$.content') c WHERE m.session_id = ?1 AND m.type = 'assistant'";
    if !rows {
        return format!("({inline})");
    }
    format!(
        "(SELECT m.id AS msg, m.seq AS seq, 0 AS src, p.ordinal AS ord, p.type AS type, p.data AS value,
            m.time_created AS created, p.time_updated AS updated
         FROM session_part p JOIN session_message m ON m.id = p.message_id WHERE p.session_id = ?1 AND m.type = 'assistant'
         UNION ALL {inline})"
    )
}

struct MsgRow {
    id: String,
    created: i64,
    user: bool,
    completed: Option<i64>,
    finish: Option<String>,
    error: bool,
    model: Option<String>,
    agent: Option<String>,
    text: Option<String>,
    app: bool,
    wake: bool,
    image: bool,
    /// The names OpenCode wrote into the text for the images pasted there, as a JSON list.
    pasted: Option<String>,
}

struct PartRow {
    msg: String,
    kind: String,
    text: Option<String>,
    skip: bool,
    tool: Option<String>,
    path: Option<String>,
    patch: Option<String>,
    files: Option<String>,
    ts: Option<i64>,
    /// The name OpenCode wrote into the text for this file, like `[Image 1]` or `@src/a.png`.
    named: Option<String>,
}

struct WorkRow {
    id: String,
    tool: String,
    start: i64,
    end: i64,
    state: Value,
}

impl Schema {
    pub(crate) fn detect(c: &Connection) -> Option<Schema> {
        let has = |t: &str| {
            c.query_row("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1", [t], |_| Ok(())).is_ok()
        };
        if has("session_message") && has("session_v2") {
            Some(Schema::V2 { rows: has("session_part") })
        } else if has("session") && has("message") && has("part") {
            Some(Schema::Legacy)
        } else {
            None
        }
    }

    fn baseline(self, c: &Connection) -> rusqlite::Result<(Option<i64>, Option<i64>)> {
        let sql = match self {
            Schema::Legacy => {
                "SELECT MAX(time_created), MAX(time_updated) FROM message"
            }
            Schema::V2 { rows: false } => "SELECT MAX(time_created), MAX(time_updated) FROM session_message",
            Schema::V2 { rows: true } => {
                "SELECT MAX(time_created), MAX(MAX(time_updated), COALESCE((SELECT MAX(time_updated) FROM session_part), 0))
                 FROM session_message"
            }
        };
        c.query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?)))
    }

    // Every session with something new, subagent (child) sessions included: only their edits and commits count. With
    // `made_after`, only what's new in messages made after it (1.x has no index to find those by).
    fn touched(self, c: &Connection, cursor: i64, made_after: Option<i64>) -> rusqlite::Result<Vec<(String, Option<String>, bool)>> {
        let sql = match (self, made_after) {
            (Schema::Legacy, _) => {
                "SELECT s.id, s.directory, s.parent_id IS NOT NULL FROM session s WHERE (
                    EXISTS (SELECT 1 FROM message m WHERE m.session_id = s.id AND m.time_updated > ?1)
                    OR EXISTS (SELECT 1 FROM part p WHERE p.session_id = s.id AND p.time_updated > ?1))"
            }
            (Schema::V2 { rows: false }, None) => {
                "SELECT s.id, s.directory, s.parent_id IS NOT NULL FROM session_v2 s WHERE
                    EXISTS (SELECT 1 FROM session_message m WHERE m.session_id = s.id AND m.time_updated > ?1)"
            }
            (Schema::V2 { rows: true }, None) => {
                "SELECT s.id, s.directory, s.parent_id IS NOT NULL FROM session_v2 s WHERE (
                    EXISTS (SELECT 1 FROM session_message m WHERE m.session_id = s.id AND m.time_updated > ?1)
                    OR EXISTS (SELECT 1 FROM session_part p WHERE p.session_id = s.id AND p.time_updated > ?1))"
            }
            (Schema::V2 { rows: false }, Some(_)) => {
                "SELECT s.id, s.directory, s.parent_id IS NOT NULL FROM session_v2 s WHERE s.id IN (
                    SELECT m.session_id FROM session_message m WHERE m.time_created > ?2 AND m.time_updated > ?1)"
            }
            (Schema::V2 { rows: true }, Some(_)) => {
                "SELECT s.id, s.directory, s.parent_id IS NOT NULL FROM session_v2 s WHERE s.id IN (
                    SELECT m.session_id FROM session_message m WHERE m.time_created > ?2 AND (m.time_updated > ?1
                        OR EXISTS (SELECT 1 FROM session_part p WHERE p.session_id = m.session_id AND p.message_id = m.id AND p.time_updated > ?1)))"
            }
        };
        let mut st = c.prepare(sql)?;
        let rows = st.query_map(params_from_iter([cursor].into_iter().chain(made_after)), |r| Ok((r.get(0)?, r.get::<_, Option<String>>(1).ok().flatten(), r.get(2)?)))?;
        let mut out = Vec::new();
        for row in rows {
            match row {
                Ok(session) => out.push(session),
                Err(rusqlite::Error::InvalidColumnType(..) | rusqlite::Error::FromSqlConversionFailure(..) | rusqlite::Error::Utf8Error(..)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    // T3 Code names a thread or writes a commit message in a session of its own, titled "T3 Code generate...", which
    // it deletes when done. None of it was typed. False where the table has no title column.
    fn side_job(self, c: &Connection, sid: &str) -> bool {
        let table = if self == Schema::Legacy { "session" } else { "session_v2" };
        let title: Option<String> = c.query_row(&format!("SELECT title FROM {table} WHERE id = ?1"), [sid], |r| r.get(0)).ok().flatten();
        title.is_some_and(|t| t.strip_prefix("T3 Code ").is_some_and(|op| op.starts_with("generate")))
    }

    // None where the table has no version column (older builds, forks).
    fn version(self, c: &Connection, sid: &str) -> Option<String> {
        let table = if self == Schema::Legacy { "session" } else { "session_v2" };
        c.query_row(&format!("SELECT version FROM {table} WHERE id = ?1"), [sid], |r| r.get(0)).ok().flatten()
    }

    fn created(self, c: &Connection, sid: &str) -> Option<i64> {
        let table = if self == Schema::Legacy { "session" } else { "session_v2" };
        c.query_row(&format!("SELECT time_created FROM {table} WHERE id = ?1"), [sid], |r| r.get(0)).ok().flatten()
    }

    fn work(self, c: &Connection, sid: &str, from: i64) -> rusqlite::Result<Vec<WorkRow>> {
        let (col, id, tool, start, end, from_where) = match self {
            Schema::Legacy => (
                "p.data",
                "p.id",
                "json_extract(p.data, '$.tool')",
                "json_extract(p.data, '$.state.time.start')",
                "json_extract(p.data, '$.state.time.end')",
                "FROM part p WHERE p.session_id = ?1 AND p.time_updated >= ?2 AND json_extract(p.data, '$.type') = 'tool'".to_string(),
            ),
            Schema::V2 { rows } => (
                "c.value",
                "json_extract(c.value, '$.id')",
                "json_extract(c.value, '$.name')",
                "json_extract(c.value, '$.time.created')",
                "json_extract(c.value, '$.time.completed')",
                format!("FROM {} c WHERE c.updated >= ?2 AND c.type = 'tool'", v2_parts(rows)),
            ),
        };
        let sql = format!(
            "SELECT {id}, {tool}, {end}, json_extract({col}, '$.state'), {start}
             {from_where} AND json_extract({col}, '$.state.status') = 'completed' AND {tool} IN ({names})
             AND ({tool} NOT IN ({shells}) OR json_extract({col}, '$.state.input.command') LIKE '%commit%') ORDER BY {end}, {id}",
            names = quoted(&WORK_TOOLS),
            shells = quoted(&SHELL_TOOLS),
        );
        let mut st = c.prepare(&sql)?;
        let rows = st.query_map(params![sid, from], |r| {
            Ok(WorkRow {
                id: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                tool: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                end: r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                state: r.get::<_, Option<String>>(3)?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null),
                start: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
            })
        })?;
        rows.collect()
    }

    fn messages(self, c: &Connection, sid: &str, from: i64) -> rusqlite::Result<Vec<MsgRow>> {
        let sql = match self {
            Schema::Legacy => {
                "SELECT id, time_created, json_extract(data, '$.role') = 'user', json_extract(data, '$.time.completed'),
                    json_extract(data, '$.finish'), COALESCE(json_type(data, '$.error') = 'object', 0),
                    json_extract(data, '$.modelID'), json_extract(data, '$.agent'), NULL, 0, 0, 0, NULL
                 FROM message WHERE session_id = ?1 AND time_created >= ?2 ORDER BY time_created, id"
            }
            Schema::V2 { .. } => {
                "SELECT id, time_created, type = 'user', json_extract(data, '$.time.completed'),
                    json_extract(data, '$.finish'), COALESCE(json_type(data, '$.error') = 'object', 0),
                    json_extract(data, '$.model.id'), json_extract(data, '$.agent'), json_extract(data, '$.text'),
                    COALESCE(json_type(data, '$.metadata') = 'object', 0), type = 'synthetic',
                    CASE WHEN type = 'user' AND trim(json_extract(data, '$.text')) = '' THEN EXISTS (
                        SELECT 1 FROM json_each(data, '$.files') f WHERE json_extract(data, f.fullkey || '.mime') LIKE 'image/%') ELSE 0 END,
                    CASE WHEN type = 'user' THEN (
                        SELECT json_group_array(json_extract(data, f.fullkey || '.mention.text')) FROM json_each(data, '$.files') f
                        WHERE json_extract(data, f.fullkey || '.mime') LIKE 'image/%' AND json_extract(data, f.fullkey || '.source.type') = 'inline') END
                 FROM session_message WHERE session_id = ?1 AND time_created >= ?2
                    AND (type IN ('user', 'assistant') OR (type = 'synthetic' AND json_extract(data, '$.text') LIKE '<background-result%'))
                 ORDER BY seq"
            }
        };
        let mut st = c.prepare(sql)?;
        let rows = st.query_map(params![sid, from], |r| {
            Ok(MsgRow {
                id: r.get(0)?,
                created: r.get(1)?,
                user: r.get(2)?,
                completed: r.get(3).ok().flatten(),
                finish: r.get(4).ok().flatten(),
                error: r.get(5)?,
                model: r.get(6).ok().flatten(),
                agent: r.get(7).ok().flatten(),
                text: r.get(8).ok().flatten(),
                app: r.get::<_, i64>(9).unwrap_or(0) != 0,
                wake: r.get::<_, i64>(10).unwrap_or(0) != 0,
                image: r.get::<_, i64>(11).unwrap_or(0) != 0,
                pasted: r.get(12).ok().flatten(),
            })
        })?;
        rows.collect()
    }

    fn parts(self, c: &Connection, sid: &str, from: i64) -> rusqlite::Result<Vec<PartRow>> {
        let sql = match self {
            Schema::Legacy => {
                "SELECT message_id, json_extract(data, '$.type'),
                    CASE json_extract(data, '$.type') WHEN 'text' THEN json_extract(data, '$.text') WHEN 'file' THEN json_extract(data, '$.mime') END,
                    COALESCE(json_extract(data, '$.synthetic') OR json_extract(data, '$.ignored'), 0),
                    json_extract(data, '$.tool'), COALESCE(json_extract(data, '$.state.input.filePath'), json_extract(data, '$.state.input.path')),
                    json_extract(data, '$.state.input.patchText'), json_extract(data, '$.files'),
                    json_extract(data, '$.state.time.start'), json_extract(data, '$.source.text.value')
                 FROM part WHERE session_id = ?1 AND time_created >= ?2 ORDER BY time_created, id"
                    .to_string()
            }
            Schema::V2 { rows } => format!(
                "SELECT c.msg, c.type, CASE WHEN c.type = 'text' THEN json_extract(c.value, '$.text') END,
                    0, json_extract(c.value, '$.name'), COALESCE(json_extract(c.value, '$.state.input.filePath'), json_extract(c.value, '$.state.input.path')),
                    json_extract(c.value, '$.state.input.patchText'), NULL, json_extract(c.value, '$.time.created'), NULL
                 FROM {} c WHERE c.created >= ?2 ORDER BY c.seq, c.src, c.ord",
                v2_parts(rows)
            ),
        };
        let mut st = c.prepare(&sql)?;
        let rows = st.query_map(params![sid, from], |r| {
            Ok(PartRow {
                msg: r.get(0)?,
                kind: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                text: r.get(2).ok().flatten(),
                skip: r.get::<_, i64>(3).unwrap_or(0) != 0,
                tool: r.get(4).ok().flatten(),
                path: r.get(5).ok().flatten(),
                patch: r.get(6).ok().flatten(),
                files: r.get(7).ok().flatten(),
                ts: r.get(8).ok().flatten(),
                named: r.get(9).ok().flatten(),
            })
        })?;
        rows.collect()
    }
}

#[derive(Default)]
struct Msg {
    id: String,
    user: bool,
    // Sent from OpenCode's own app (desktop, or `opencode web`): only its composer gives a message `metadata`, the TUI never does.
    app: bool,
    // OpenCode handing the agent a background subagent's result.
    wake: bool,
    created: i64,
    sent: Option<i64>,
    text: String,
    image: bool,
    completed: Option<i64>,
    finish: Option<String>,
    errored: bool,
    model: Option<String>,
    words: usize,
    // When each tool call began. One still waiting to run has no time yet.
    tools: Vec<Option<i64>>,
    files: BTreeSet<String>,
}

fn patch_files(text: &str, files: &mut BTreeSet<String>) {
    for line in text.lines() {
        if let Some(p) = PATCH_MARKERS.iter().find_map(|m| line.trim().strip_prefix(m)) {
            files.insert(p.trim().to_string());
        }
    }
}

// OpenCode names a message when the person sends it: "msg_", then 12 hex digits holding the low 48 bits of milliseconds
// times 0x1000 plus a counter. A prompt sent while the agent works waits in a queue and its row is written when it's
// delivered, so only the name says when it was sent.
fn sent_at(id: &str, created: i64) -> Option<i64> {
    let hex = id.strip_prefix("msg_")?.get(..12)?;
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let low = i64::from_str_radix(hex, 16).ok()? >> 12;
    let sent = created - (created - low).rem_euclid(1 << 36);
    (SENT_MIN_MS..=SENT_MAX_MS).contains(&(created - sent)).then_some(sent)
}

fn build(rows: Vec<MsgRow>, parts: Vec<PartRow>) -> Vec<Msg> {
    let mut index = HashMap::new();
    let mut msgs: Vec<Msg> = Vec::new();
    for r in rows {
        if r.agent.as_deref() == Some("compaction") {
            continue;
        }
        let sent = if r.user { sent_at(&r.id, r.created) } else { None };
        index.insert(r.id.clone(), msgs.len());
        let pasted: Vec<Option<String>> = r.pasted.and_then(|p| serde_json::from_str(&p).ok()).unwrap_or_default();
        let text = pasted.iter().flatten().fold(r.text.unwrap_or_default(), |text, name| text.replacen(name.as_str(), "", 1));
        msgs.push(Msg {
            id: r.id,
            user: r.user,
            app: r.app,
            wake: r.wake,
            created: r.created,
            sent,
            text,
            image: r.image || !pasted.is_empty(),
            completed: r.completed,
            finish: r.finish,
            errored: r.error,
            model: r.model.filter(|m| !m.is_empty()),
            ..Msg::default()
        });
    }
    let mut pasted: Vec<(usize, String)> = Vec::new();
    for p in parts {
        let Some(&i) = index.get(&p.msg) else { continue };
        let m = &mut msgs[i];
        match p.kind.as_str() {
            "text" if !p.skip => {
                let text = p.text.unwrap_or_default();
                if m.user {
                    if !m.text.is_empty() {
                        m.text.push('\n');
                    }
                    m.text.push_str(&text);
                } else {
                    m.words += words(&text);
                }
            }
            "file" if m.user && p.text.is_some_and(|mime| mime.starts_with("image/")) => {
                m.image = true;
                pasted.extend(p.named.filter(|n| n.starts_with("[Image ")).map(|n| (i, n)));
            }
            "tool" => {
                m.tools.push(p.ts);
                let name = p.tool.as_deref().unwrap_or("");
                if let Some(patch) = p.patch.as_deref() {
                    patch_files(patch, &mut m.files);
                } else if EDIT_TOOLS.contains(&name) {
                    m.files.extend(p.path);
                }
            }
            "patch" => {
                let files: Vec<String> = p.files.and_then(|f| serde_json::from_str(&f).ok()).unwrap_or_default();
                m.files.extend(files);
            }
            _ => {}
        }
    }
    for (i, name) in pasted {
        msgs[i].text = msgs[i].text.replacen(&name, "", 1);
    }
    msgs.retain(|m| !m.user || m.image || !m.text.trim().is_empty());
    msgs
}

fn ended(unit: &[Msg], from: i64, after: Option<i64>) -> i64 {
    // A message cut off before it was finished lasted at least until its last tool began.
    let last = |m: &Msg| m.completed.unwrap_or_else(|| m.tools.iter().flatten().fold(m.created, |at, &t| at.max(t)));
    let activity = unit.iter().filter(|m| !m.wake).map(last).max().unwrap_or(from);
    after.map_or(activity, |a| activity.min(a))
}

// When the agent's first tool began, given the turn's end once it has one. A tool that didn't run in the turn gives its
// message's time, and nothing while it still may.
fn began(unit: &[Msg], end: Option<i64>) -> Option<i64> {
    let m = unit.iter().find(|m| !m.tools.is_empty())?;
    let over = end.is_some() || m.completed.is_some() || m.errored;
    let end = end.unwrap_or(i64::MAX);
    m.tools[0].filter(|&t| t <= end).or(over.then_some(m.created.min(end)))
}

fn reply(unit: &[Msg], from: i64, after: Option<i64>, sid: &str, cwd: &Option<PathBuf>) -> Found {
    let end = ended(unit, from, after);
    // On Windows opencode 1 names a file with backslashes in the tool call and with slashes in its patch part.
    let files: BTreeSet<String> = unit.iter().flat_map(|m| &m.files).map(|f| f.replace('\\', "/")).collect();
    let reply_words = unit.iter().map(|m| m.words).sum();
    let mut written = Written::default();
    unit.iter().for_each(|m| written.add(secs(m.completed.unwrap_or(m.created)), m.words));
    Found {
        ts: secs(end),
        cwd: cwd.clone(),
        kind: Kind::ReplyDone {
            session: sid.to_string(),
            reply_words,
            tools: unit.iter().map(|m| m.tools.len()).sum(),
            files_changed: files.len(),
            model: unit.iter().rev().find_map(|m| m.model.clone()),
            wrote: written.list(secs(end), reply_words),
        },
    }
}

fn finished(unit: &[Msg]) -> bool {
    // OpenCode asks the model again after a step it finishes as "tool-calls" or "unknown".
    let answered = |m: &Msg| m.completed.is_some() && !matches!(m.finish.as_deref(), Some("tool-calls" | "unknown"));
    unit.iter().rev().find(|m| !m.wake).is_some_and(|m| m.errored || answered(m))
}

// A background subagent's result reaches the agent as a message of its own. Once the turn has answered, what the agent
// does with it is a turn of its own from that message, as Claude Code's and Antigravity's wake-ups are. Before that it
// is part of the turn.
fn woken(unit: &[Msg]) -> Vec<&[Msg]> {
    let mut parts = Vec::new();
    let mut start = 0;
    for k in 0..unit.len() {
        if unit[k].wake && finished(&unit[start..k]) {
            parts.push(&unit[start..k]);
            start = k;
        }
    }
    parts.push(&unit[start..]);
    parts
}

// opencode 2.2 names the file `path` (it was `filePath`), counts each file an edit or patch changed in `metadata.files`,
// says whether a write made the file only in its reply, and puts a shell command's output there too.
fn tool_work(asked: f64, ts: f64, cwd: Option<&Path>, sid: &str, tool: &str, state: &Value, out: &mut Vec<Found>) {
    let input = &state["input"];
    let meta = &state["metadata"];
    if tool == "question" {
        if asked <= 0.0 {
            return;
        }
        let (shown_words, answer_words) = (string_words(&input["questions"], usize::MAX), string_words(&meta["answers"], usize::MAX));
        let kind = Kind::Answered { session: sid.to_string(), asked, why: Ask::Question, shown_words, answer_words };
        out.push(Found { ts, cwd: cwd.map(Path::to_path_buf), kind });
        return;
    }
    let count = |v: &Value| v.as_u64().and_then(|n| u32::try_from(n).ok());
    let reply = || -> String {
        let parts = state["content"].as_array().into_iter().flatten();
        parts.filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n")
    };
    if SHELL_TOOLS.contains(&tool) {
        let command = input["command"].as_str().unwrap_or("");
        let cmd = match input["workdir"].as_str() {
            Some(d) => format!("cd {} && {command}", work::shell_join([d])),
            None => command.to_string(),
        };
        let output = meta["output"].as_str().map_or_else(reply, str::to_string);
        work::commits(ts, cwd, sid, &cmd, &output, meta["exit"].as_i64() == Some(0), out);
        return;
    }
    if let Some(files) = meta["files"].as_array() {
        for f in files {
            if let (Some(path), Some(a), Some(d)) = (f["file"].as_str(), count(&f["additions"]), count(&f["deletions"])) {
                work::edit(ts, cwd, sid, path, (a, d), out);
            }
        }
        return;
    }
    let path = input["filePath"].as_str().or(input["path"].as_str());
    match tool {
        "edit" => {
            let diff = &meta["filediff"];
            if let (Some(path), Some(a), Some(d)) = (path.or(diff["file"].as_str()), count(&diff["additions"]), count(&diff["deletions"])) {
                work::edit(ts, cwd, sid, path, (a, d), out);
            }
        }
        "write" => {
            let new = match meta["exists"].as_bool() {
                Some(exists) => !exists,
                None => reply().starts_with("Created file"),
            };
            match path {
                Some(path) if new => work::edit(ts, cwd, sid, path, (input["content"].as_str().map_or(0, work::line_count), 0), out),
                // What an overwrite replaced is unknown, so no lines, but the save of this file was still the agent's.
                Some(path) if !path.is_empty() => {
                    let kind = Kind::AgentEdit { session: sid.to_string(), path: path.to_string(), added: 0, removed: 0 };
                    out.push(Found { ts, cwd: cwd.map(Path::to_path_buf), kind });
                }
                _ => {}
            }
        }
        _ => {
            for (path, a, d) in work::envelope_counts(input["patchText"].as_str().unwrap_or("")) {
                work::edit(ts, cwd, sid, &path, (a, d), out);
            }
        }
    }
}

fn written_twice(first: &Msg, second: &Msg) -> bool {
    first.text == second.text && second.created - first.created <= 1000
}

#[derive(Clone, Default)]
struct Progress {
    u: i64,
    uid: String,
    started: bool,
    done: bool,
    w: i64,
    wid: String,
    // The last wake-up reported as a turn of its own.
    woke: i64,
    // No person sent this prompt, so its turn isn't reported.
    skip: bool,
}

pub struct OpenCode {
    name: &'static str,
    harness: &'static str,
    db: PathBuf,
    since: Option<i64>,
    cursor: i64,
    progress: HashMap<String, Progress>,
    health: super::Health,
    t3: T3Code,
    // The database files when they were last read through, and when that was.
    read: Option<(Stamp, f64)>,
    // When every row was last looked at.
    whole: f64,
}

type Stamp = [(u64, f64); 2];

fn stamp(db: &Path) -> Stamp {
    let one = |p: &Path| {
        std::fs::metadata(p).map_or((0, 0.0), |m| {
            (m.len(), m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64()))
        })
    };
    let mut wal = db.as_os_str().to_owned();
    wal.push("-wal");
    [one(db), one(Path::new(&wal))]
}

impl OpenCode {
    pub fn new(db: PathBuf) -> OpenCode {
        OpenCode { t3: T3Code::new(super::t3code::default_dbs()), ..OpenCode::named("opencode", "opencode", db) }
    }

    pub fn named(name: &'static str, harness: &'static str, db: PathBuf) -> OpenCode {
        OpenCode {
            name,
            harness,
            db,
            since: None,
            cursor: 0,
            progress: HashMap::new(),
            health: super::Health::default(),
            t3: T3Code::new(Vec::new()),
            read: None,
            whole: 0.0,
        }
    }

    fn replay(&mut self, st: &mut Progress, sid: &str, cwd: Option<PathBuf>, version: Option<String>, msgs: &[Msg], since: i64, out: &mut Vec<Found>) {
        let all: Vec<usize> = (0..msgs.len()).filter(|&i| msgs[i].user).collect();
        // opencode 2.4 has written one prompt as two messages a millisecond apart, so the second is the same prompt.
        let users: Vec<usize> = (0..all.len())
            .filter(|&n| n == 0 || !written_twice(&msgs[all[n - 1]], &msgs[all[n]]))
            .map(|n| all[n])
            .collect();
        for (n, &i) in users.iter().enumerate() {
            let next = users.get(n + 1).copied();
            let u = &msgs[i];
            if u.created <= since || u.created < st.u {
                continue;
            }
            // Queued prompts can be delivered in one millisecond, so the last one reported is told apart by its id.
            let tied = u.created == st.u && !st.uid.is_empty() && u.id != st.uid;
            if tied && users[n + 1..].iter().any(|&j| msgs[j].id == st.uid) {
                continue;
            }
            let parts = woken(&msgs[i + 1..next.unwrap_or(msgs.len())]);
            let (unit, wakes) = (parts[0], &parts[1..]);
            if u.created > st.u || (tied && users[..n].iter().any(|&j| msgs[j].id == st.uid)) {
                let before = (st.u > 0).then(|| secs(st.u));
                *st = Progress { u: u.created, uid: u.id.clone(), w: st.w, wid: std::mem::take(&mut st.wid), ..Progress::default() };
                st.skip = self.t3.sent_by_agent(sid, before, secs(u.created));
                if st.skip {
                    continue;
                }
                let (words, pasted) = prompt_stats(&u.text);
                out.push(Found {
                    ts: secs(u.created),
                    cwd: cwd.clone(),
                    kind: Kind::Prompt {
                        words,
                        pasted,
                        model: None,
                        session: sid.to_string(),
                        shape: Some(prompt_shape(&u.text)),
                        version: version.clone(),
                        via: (u.app && self.harness == "opencode").then_some(App::OpencodeDesktop),
                        permissions: None,
                        text_hash: prompt_hash(sid, &u.text),
                        sent: u.sent.map(secs),
                        sent_from: None,
                    },
                });
            }
            if st.skip {
                continue;
            }
            let after = wakes.first().map(|w| w[0].created).or(next.map(|j| msgs[j].created));
            let over = after.is_some() || finished(unit);
            if !st.started {
                if let Some(ts) = began(unit, over.then(|| ended(unit, u.created, after))) {
                    st.started = true;
                    out.push(Found {
                        ts: secs(ts),
                        cwd: cwd.clone(),
                        kind: Kind::AgentStart { session: sid.to_string() },
                    });
                }
            }
            if over && !st.done {
                st.done = true;
                out.push(reply(unit, u.created, after, sid, &cwd));
            }
            for (k, part) in wakes.iter().enumerate() {
                let woke = part[0].created;
                if woke <= st.woke {
                    continue;
                }
                let after = wakes.get(k + 1).map(|w| w[0].created).or(next.map(|j| msgs[j].created));
                let answered = part.iter().any(|m| m.words > 0 || !m.tools.is_empty());
                // OpenCode asks again when the agent answers with nothing, so it isn't done until it says something.
                if !(after.is_some() || (answered && finished(part))) {
                    break;
                }
                st.woke = woke;
                if answered {
                    out.push(Found { ts: secs(woke), cwd: cwd.clone(), kind: Kind::AgentStart { session: sid.to_string() } });
                    out.push(reply(part, woke, after, sid, &cwd));
                }
            }
        }
    }

    fn session(&mut self, c: &Connection, schema: Schema, (sid, dir, child): (String, Option<String>, bool), since: i64, out: &mut Vec<Found>) -> rusqlite::Result<()> {
        if schema.side_job(c, &sid) {
            return Ok(());
        }
        let cwd = dir.map(PathBuf::from);
        // A fork starts with copies of the parent's messages and edits, at their old times.
        let since = schema.created(c, &sid).map_or(since, |at| since.max(at - 1000));
        let mut st = self.progress.get(&sid).cloned().unwrap_or_default();
        // Finish the fallible reads before reporting anything or advancing this session.
        let work = schema.work(c, &sid, if st.w > 0 { st.w } else { since })?;
        if !child {
            let from = st.u.max(since);
            let msgs = build(schema.messages(c, &sid, from)?, schema.parts(c, &sid, from)?);
            self.health.read += msgs.len() as u64;
            self.replay(&mut st, &sid, cwd.clone(), schema.version(c, &sid), &msgs, since, out);
        }
        for r in work {
            if r.end <= since || (r.end, r.id.as_str()) <= (st.w, st.wid.as_str()) {
                continue;
            }
            (st.w, st.wid) = (r.end, r.id.clone());
            tool_work(secs(r.start), secs(r.end), cwd.as_deref(), &sid, &r.tool, &r.state, out);
        }
        self.progress.insert(sid, st);
        Ok(())
    }

    fn scan(&mut self, c: &Connection, schema: Schema, since: i64, whole: bool, out: &mut Vec<Found>) -> rusqlite::Result<()> {
        // The cursor moves only when everything was looked at. Until then a session is read again from its own offsets.
        let updated = if whole { schema.baseline(c)?.1 } else { None };
        let mut result = Ok(());
        for session in schema.touched(c, self.cursor, (!whole).then_some(self.cursor - RECENT_MS))? {
            crate::alive::moved();
            if let Err(e) = self.session(c, schema, session, since, out) {
                // A locked database would make every session wait for the same timeout.
                if matches!(e.sqlite_error_code(), Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)) {
                    return Err(e);
                }
                result = Err(e);
            }
        }
        // Keep failed sessions in the next scan. Successful ones resume at their own offsets.
        result?;
        self.cursor = self.cursor.max(updated.unwrap_or(0));
        Ok(())
    }
}

pub(crate) fn open(db: &Path) -> Option<Connection> {
    crate::alive::moved();
    let c = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    c.busy_timeout(Duration::from_secs(2)).ok()?;
    Some(c)
}

impl Source for OpenCode {
    fn name(&self) -> &'static str {
        self.name
    }

    fn harness(&self) -> &'static str {
        self.harness
    }

    fn health(&mut self) -> super::Health {
        std::mem::take(&mut self.health)
    }

    fn poll(&mut self) -> Vec<Found> {
        let mut out = Vec::new();
        let (files, at) = (stamp(&self.db), now_ms() as f64 / 1000.0);
        // Files that haven't changed hold nothing new. One written in the last 2 s can change again without its time moving.
        if self.read.is_some_and(|(seen, then)| seen == files && at - then < READ_ANYWAY && files.iter().all(|f| f.1 < then - 2.0)) {
            return out;
        }
        let Some(c) = open(&self.db) else { return out };
        let Some(schema) = Schema::detect(&c) else { return out };
        let Some(since) = self.since else {
            if let Ok((created, updated)) = schema.baseline(&c) {
                let now = now_ms();
                self.since = Some(created.unwrap_or(now));
                self.cursor = updated.unwrap_or(now);
            }
            return out;
        };
        let whole = schema == Schema::Legacy || !(self.whole..self.whole + EVERYTHING_AFTER).contains(&at);
        if self.scan(&c, schema, since, whole, &mut out).is_err() {
            self.health.unreadable += 1;
        } else {
            self.read = Some((files, at));
            if whole {
                self.whole = at;
            }
        }
        out.sort_by(|a, b| a.ts.total_cmp(&b.ts));
        out
    }

    fn state(&self) -> Value {
        let sessions: Map<String, Value> = self
            .progress
            .iter()
            .map(|(k, p)| (k.clone(), json!({ "u": p.u, "uid": p.uid, "s": p.started, "d": p.done, "w": p.w, "wid": p.wid, "k": p.woke, "x": p.skip })))
            .collect();
        json!({ "since": self.since, "cursor": self.cursor, "sessions": sessions })
    }

    fn start_at(&mut self, t: f64) {
        let ms = (t * 1000.0) as i64;
        self.since = Some(ms);
        self.cursor = ms;
        self.t3.read_all();
    }

    fn restore(&mut self, state: &Value) {
        if let Some(s) = state.get("since").and_then(Value::as_i64) {
            self.since = Some(s);
        }
        if let Some(c) = state.get("cursor").and_then(Value::as_i64) {
            self.cursor = c;
        }
        for (k, p) in state.get("sessions").and_then(Value::as_object).into_iter().flatten() {
            self.progress.insert(
                k.clone(),
                Progress {
                    u: p.get("u").and_then(Value::as_i64).unwrap_or(0),
                    uid: p.get("uid").and_then(Value::as_str).unwrap_or_default().to_string(),
                    started: p.get("s").and_then(Value::as_bool).unwrap_or(false),
                    done: p.get("d").and_then(Value::as_bool).unwrap_or(false),
                    w: p.get("w").and_then(Value::as_i64).unwrap_or(0),
                    wid: p.get("wid").and_then(Value::as_str).unwrap_or_default().to_string(),
                    // Saved before wake-ups were turns of their own: the turn in flight may have counted them already.
                    woke: p.get("k").and_then(Value::as_i64).unwrap_or(i64::MAX),
                    skip: p.get("x").and_then(Value::as_bool).unwrap_or(false),
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tui_folder_is_the_newest_typed_prompts_session() {
        let db = Db::new("tui", true);
        db.session("s1", None);
        db.session("s2", None);
        db.session("sub", Some("s2"));
        db.c.execute("UPDATE session_v2 SET directory = '/w/moved' WHERE id = 's2'", []).unwrap();
        assert_eq!(tui_folder(&db.path, 0), None, "no prompt yet");
        db.msg("s1", "m1", 1_000, &json!({ "text": "a", "time": { "created": 1_000 } }).to_string());
        db.msg("s2", "m2", 2_000, &json!({ "text": "b", "time": { "created": 2_000 } }).to_string());
        db.msg("s1", "m3", 3_000, &json!({ "content": "reply" }).to_string());
        db.msg("sub", "m4", 4_000, &json!({ "text": "a subagent's task", "time": { "created": 4_000 } }).to_string());
        assert_eq!(tui_folder(&db.path, 0), Some(PathBuf::from("/w/moved")));
        assert_eq!(tui_folder(&db.path, 2_001), None, "typed before the TUI was seen");
        db.msg("s1", "m5", 5_000, &json!({ "text": "from the app", "metadata": {}, "time": { "created": 5_000 } }).to_string());
        assert_eq!(tui_folder(&db.path, 0), None, "the newest prompt came from the app");
        assert_eq!(tui_folder(&Db::new("tui-v1", false).path, 0), None);
    }

    struct Db {
        path: PathBuf,
        c: Connection,
        v2: bool,
        rows: bool,
    }

    impl Db {
        fn new(name: &str, v2: bool) -> Db {
            let path = std::env::temp_dir().join(format!("kairos-opencode-{}-{name}.db", std::process::id()));
            let _ = std::fs::remove_file(&path);
            let c = Connection::open(&path).unwrap();
            if v2 {
                c.execute_batch(
                    "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT, version TEXT DEFAULT '2.2.5');
                     CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER,
                        time_created INTEGER, time_updated INTEGER, data TEXT);",
                )
                .unwrap();
            } else {
                c.execute_batch(
                    "CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT);
                     CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER,
                        time_updated INTEGER, data TEXT);
                     CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER,
                        time_updated INTEGER, data TEXT);",
                )
                .unwrap();
            }
            Db { path, c, v2, rows: false }
        }

        fn rows(name: &str) -> Db {
            let mut db = Db::new(name, true);
            db.c.execute_batch(
                "CREATE TABLE session_part (message_id TEXT, session_id TEXT, ordinal INTEGER, type TEXT, call_id TEXT,
                    time_created INTEGER, time_updated INTEGER, data TEXT, PRIMARY KEY (message_id, ordinal));",
            )
            .unwrap();
            db.rows = true;
            db
        }

        fn session(&self, id: &str, parent: Option<&str>) {
            let table = if self.v2 { "session_v2" } else { "session" };
            self.c
                .execute(&format!("INSERT INTO {table} (id, parent_id, directory) VALUES (?1, ?2, '/w/p')"), params![id, parent])
                .unwrap();
        }

        fn msg(&self, sid: &str, id: &str, at: i64, data: &str) {
            if self.v2 {
                let ty = if data.contains(r#""text":"#) && !data.contains("content") { "user" } else { "assistant" };
                self.c
                    .execute(
                        "INSERT OR REPLACE INTO session_message VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
                        params![id, sid, ty, at, at, data],
                    )
                    .unwrap();
            } else {
                self.c
                    .execute("INSERT OR REPLACE INTO message VALUES (?1, ?2, ?3, ?3, ?4)", params![id, sid, at, data])
                    .unwrap();
            }
        }

        fn synthetic(&self, sid: &str, id: &str, at: i64, text: &str) {
            let data = json!({ "text": text, "time": { "created": at } }).to_string();
            self.c
                .execute("INSERT INTO session_message VALUES (?1, ?2, 'synthetic', ?3, ?3, ?3, ?4)", params![id, sid, at, data])
                .unwrap();
        }

        fn touch(&self, id: &str, at: i64, data: &str) {
            let (table, id_col) = if self.v2 { ("session_message", "id") } else { ("message", "id") };
            self.c
                .execute(
                    &format!("UPDATE {table} SET data = ?1, time_updated = ?2 WHERE {id_col} = ?3"),
                    params![data, at, id],
                )
                .unwrap();
        }

        fn part(&self, sid: &str, msg: &str, id: &str, at: i64, data: &str) {
            self.c
                .execute("INSERT OR REPLACE INTO part VALUES (?1, ?2, ?3, ?4, ?4, ?5)", params![id, msg, sid, at, data])
                .unwrap();
        }

        fn user(&self, sid: &str, id: &str, at: i64, text: &str) {
            if self.v2 {
                self.msg(sid, id, at, &json!({ "text": text, "time": { "created": at } }).to_string());
            } else {
                self.msg(sid, id, at, &json!({ "role": "user", "time": { "created": at } }).to_string());
                self.part(sid, id, &format!("{id}-t"), at, &json!({ "type": "text", "text": text }).to_string());
            }
        }

        fn assistant(&self, sid: &str, id: &str, at: i64, done: Option<(i64, &str)>) {
            let mut time = json!({ "created": at });
            let mut data = json!({ "role": "assistant", "modelID": "m-1", "time": time.clone() });
            if let Some((end, finish)) = done {
                time["completed"] = json!(end);
                data["time"] = time;
                data["finish"] = json!(finish);
            }
            if self.v2 {
                data["content"] = json!([]);
                data["model"] = json!({ "id": "m-1" });
            }
            self.msg(sid, id, at, &data.to_string());
        }

        fn finish(&self, id: &str, at: i64, end: i64, finish: &str) {
            let mut data = json!({ "role": "assistant", "modelID": "m-1", "time": { "created": at, "completed": end }, "finish": finish });
            if self.v2 {
                data["content"] = self.content(id);
                data["model"] = json!({ "id": "m-1" });
            }
            self.touch(id, end + 1, &data.to_string());
        }

        fn content(&self, id: &str) -> Value {
            let raw: String =
                self.c.query_row("SELECT data FROM session_message WHERE id = ?1", [id], |r| r.get(0)).unwrap();
            serde_json::from_str::<Value>(&raw).unwrap()["content"].clone()
        }

        fn add_part(&self, sid: &str, msg: &str, n: usize, at: i64, part: Value) {
            if self.rows {
                self.c
                    .execute(
                        "INSERT INTO session_part VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7)",
                        params![msg, sid, n as i64, part["type"].as_str(), part["id"].as_str(), at, part.to_string()],
                    )
                    .unwrap();
            } else if self.v2 {
                let raw: String = self
                    .c
                    .query_row("SELECT data FROM session_message WHERE id = ?1", [msg], |r| r.get(0))
                    .unwrap();
                let mut data: Value = serde_json::from_str(&raw).unwrap();
                data["content"].as_array_mut().unwrap().push(part);
                self.touch(msg, at, &data.to_string());
            } else {
                self.part(sid, msg, &format!("{msg}-{n}"), at, &part.to_string());
            }
        }

        fn text(&self, sid: &str, msg: &str, n: usize, at: i64, text: &str) {
            self.add_part(sid, msg, n, at, json!({ "type": "text", "text": text }));
        }

        fn tool(&self, sid: &str, msg: &str, n: usize, at: i64, name: &str, path: Option<&str>) {
            let input = json!({ "filePath": path });
            let part = if self.v2 {
                json!({ "type": "tool", "name": name, "time": { "created": at }, "state": { "input": input } })
            } else {
                json!({ "type": "tool", "tool": name, "state": { "time": { "start": at }, "input": input } })
            };
            self.add_part(sid, msg, n, at, part);
        }
    }

    impl Drop for Db {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn names(out: &[Found]) -> Vec<&'static str> {
        out.iter().map(|f| f.kind.name()).collect()
    }

    fn history(db: &Db) {
        db.session("s1", None);
        db.user("s1", "m1", 1_000_000, "an old prompt from before install");
        db.assistant("s1", "m2", 1_000_500, Some((1_005_000, "stop")));
        db.text("s1", "m2", 1, 1_000_600, "old reply");
    }

    fn turn_flow(db: Db) {
        history(&db);
        let mut src = OpenCode::new(db.path.clone());
        assert!(src.poll().is_empty());
        assert!(src.poll().is_empty());

        db.user("s1", "m3", 2_000_000, "please fix the failing parser test now");
        let out = src.poll();
        assert_eq!(names(&out), ["prompt"]);
        assert_eq!(out[0].cwd.as_deref(), Some(Path::new("/w/p")));
        assert!(matches!(&out[0].kind, Kind::Prompt { words: 7, pasted: false, model: None, .. }));
        let version = if db.v2 { Some("2.2.5") } else { None };
        assert!(matches!(&out[0].kind, Kind::Prompt { version: v, .. } if v.as_deref() == version));
        assert_eq!(out[0].ts, 2000.0);

        db.assistant("s1", "m4", 2_000_100, None);
        db.text("s1", "m4", 1, 2_000_200, "Looking at it.");
        db.tool("s1", "m4", 2, 2_005_000, "edit", Some("/w/p/a.rs"));
        let out = src.poll();
        assert_eq!(names(&out), ["agent_start"]);
        assert_eq!(out[0].ts, 2005.0);

        db.tool("s1", "m4", 3, 2_006_000, "bash", None);
        db.finish("m4", 2_000_100, 2_010_000, "tool-calls");
        assert!(src.poll().is_empty());

        db.assistant("s1", "m5", 2_010_100, None);
        db.text("s1", "m5", 1, 2_020_000, "Fixed it in a.rs.");
        db.tool("s1", "m5", 2, 2_020_001, "write", Some("/w/p/a.rs"));
        db.finish("m5", 2_010_100, 2_060_000, "stop");
        let out = src.poll();
        assert_eq!(names(&out), ["reply_done"]);
        assert_eq!(out[0].ts, 2060.0);
        match &out[0].kind {
            Kind::ReplyDone { reply_words, tools, files_changed, model, session, wrote } => {
                assert_eq!(wrote, &[(50, 3), (0, 4)]);
                assert_eq!((*reply_words, *tools, *files_changed), (7, 3, 1));
                assert_eq!((model.as_deref(), session.as_str()), (Some("m-1"), "s1"));
            }
            k => panic!("{k:?}"),
        }
        assert!(src.poll().is_empty());

        let mut again = OpenCode::new(db.path.clone());
        again.restore(&src.state());
        assert!(again.poll().is_empty());
        db.user("s1", "m6", 3_000_000, "now add a test for the parser");
        assert_eq!(names(&again.poll()), ["prompt"]);
    }

    #[test]
    fn a_step_finished_as_unknown_is_not_the_end_of_the_turn() {
        for (name, v2) in [("unknown", false), ("unknown-v2", true)] {
            let db = Db::new(name, v2);
            history(&db);
            let mut src = OpenCode::new(db.path.clone());
            assert!(src.poll().is_empty());
            db.user("s1", "m3", 2_000_000, "please fix the failing parser test now");
            db.assistant("s1", "m4", 2_000_100, None);
            db.tool("s1", "m4", 1, 2_005_000, "bash", None);
            db.finish("m4", 2_000_100, 2_010_000, "unknown");
            assert_eq!(names(&src.poll()), ["prompt", "agent_start"], "{name}: OpenCode asks the model again");
            db.assistant("s1", "m5", 2_010_100, None);
            db.finish("m5", 2_010_100, 2_060_000, "stop");
            let out = src.poll();
            assert_eq!(names(&out), ["reply_done"]);
            assert_eq!(out[0].ts, 2060.0);
        }
    }

    #[test]
    fn two_prompts_delivered_in_one_millisecond_both_count_once() {
        for (name, v2) in [("same-ms", false), ("same-ms-v2", true)] {
            let db = Db::new(name, v2);
            history(&db);
            let mut src = OpenCode::new(db.path.clone());
            assert!(src.poll().is_empty());
            db.user("s1", "m3", 2_000_000, "please fix the failing parser test now");
            db.user("s1", "m4", 2_000_000, "and add a test for it");
            let out = src.poll();
            assert_eq!(names(&out).iter().filter(|n| **n == "prompt").count(), 2, "{name}");
            let mut again = OpenCode::new(db.path.clone());
            again.restore(&src.state());
            db.assistant("s1", "m5", 2_000_100, None);
            db.finish("m5", 2_000_100, 2_010_000, "stop");
            let out = again.poll();
            assert_eq!(names(&out), ["reply_done"], "{name}");
            assert_eq!(out[0].ts, 2010.0);
        }
    }

    const WAKE: &str = r#"<background-result kind="subagent" id="t1">The helper is in sub.py.</background-result>"#;

    fn reply(f: &Found) -> (f64, usize) {
        match f.kind {
            Kind::ReplyDone { reply_words, .. } => (f.ts, reply_words),
            ref k => panic!("{k:?}"),
        }
    }

    // OpenCode 2.6: the turn answers while its subagent works in the background, the subagent's result wakes the agent,
    // and an empty answer gets OpenCode's "no visible output" nudge.
    fn wake_flow(db: Db) {
        history(&db);
        let (mut early, mut late) = (OpenCode::new(db.path.clone()), OpenCode::new(db.path.clone()));
        assert!(early.poll().is_empty() && late.poll().is_empty());
        db.user("s1", "m3", 2_000_000, "please write a main program and have a helper made");
        db.assistant("s1", "m4", 2_000_100, None);
        db.tool("s1", "m4", 1, 2_001_000, "task", None);
        db.finish("m4", 2_000_100, 2_002_000, "tool-calls");
        db.assistant("s1", "m5", 2_002_100, None);
        db.text("s1", "m5", 1, 2_003_000, "Done. main.py is written and the helper is in sub.py.");
        db.finish("m5", 2_002_100, 2_010_000, "stop");
        let out = early.poll();
        assert_eq!(names(&out), ["prompt", "agent_start", "reply_done"]);
        assert_eq!(reply(&out[2]), (2010.0, 10));

        db.synthetic("s1", "m6", 2_020_000, WAKE);
        db.assistant("s1", "m7", 2_020_100, None);
        db.finish("m7", 2_020_100, 2_021_000, "stop");
        db.synthetic("s1", "m8", 2_021_500, "Your previous response had no visible output. Continue and produce a visible response.");
        assert!(early.poll().is_empty(), "an empty answer isn't the end, OpenCode asks again");
        db.assistant("s1", "m9", 2_021_600, None);
        db.text("s1", "m9", 1, 2_022_000, "All set, the helper returns hello.");
        db.finish("m9", 2_021_600, 2_023_000, "stop");
        let out = early.poll();
        assert_eq!(names(&out), ["agent_start", "reply_done"]);
        assert_eq!(out[0].ts, 2020.0);
        assert_eq!(reply(&out[1]), (2023.0, 6), "the wake-up is its own reply");
        assert!(early.poll().is_empty());

        let out = late.poll();
        assert_eq!(names(&out), ["prompt", "agent_start", "reply_done", "agent_start", "reply_done"]);
        assert_eq!([reply(&out[2]), reply(&out[4])], [(2010.0, 10), (2023.0, 6)], "the same whenever it's read");

        let mut again = OpenCode::new(db.path.clone());
        again.restore(&early.state());
        db.synthetic("s1", "m10", 2_030_000, WAKE);
        db.user("s1", "m11", 2_040_000, "thanks");
        assert_eq!(names(&again.poll()), ["prompt"], "a wake-up the agent doesn't answer is nothing");
    }

    #[test]
    fn a_background_result_after_the_reply_is_a_turn_of_its_own() {
        wake_flow(Db::new("v2-wake", true));
        wake_flow(Db::rows("rows-wake"));
    }

    #[test]
    fn a_background_result_before_the_reply_is_part_of_the_turn() {
        let db = Db::rows("wake-mid");
        history(&db);
        let mut src = OpenCode::new(db.path.clone());
        assert!(src.poll().is_empty());
        db.user("s1", "m3", 2_000_000, "make a helper and wait for it");
        db.assistant("s1", "m4", 2_000_100, None);
        db.tool("s1", "m4", 1, 2_001_000, "task", None);
        db.finish("m4", 2_000_100, 2_002_000, "tool-calls");
        db.synthetic("s1", "m5", 2_003_000, WAKE);
        db.assistant("s1", "m6", 2_003_100, None);
        db.text("s1", "m6", 1, 2_004_000, "The helper is ready.");
        db.finish("m6", 2_003_100, 2_005_000, "stop");
        let out = src.poll();
        assert_eq!(names(&out), ["prompt", "agent_start", "reply_done"]);
        assert_eq!(reply(&out[2]), (2005.0, 4));
    }

    #[test]
    fn a_store_found_late_reads_what_came_after_it_was_last_seen_missing() {
        let db = Db::new("late", true);
        history(&db);
        db.user("s1", "m3", 2_000_000, "please fix the failing parser test now");
        let mut src = OpenCode::new(db.path.clone());
        src.start_at(1_500.0);
        let out = src.poll();
        assert_eq!(names(&out), ["prompt"]);
        assert_eq!(out[0].ts, 2000.0);
    }

    #[test]
    fn a_turn_becomes_prompt_start_done_legacy() {
        turn_flow(Db::new("legacy-turn", false));
    }

    #[test]
    fn a_turn_becomes_prompt_start_done_v2() {
        turn_flow(Db::new("v2-turn", true));
    }

    #[test]
    fn a_turn_becomes_prompt_start_done_part_rows() {
        turn_flow(Db::rows("rows-turn"));
    }

    #[test]
    fn a_prompt_sent_from_the_app_says_so_and_one_from_the_tui_does_not() {
        let db = Db::new("sent-from-app", true);
        history(&db);
        let mut src = OpenCode::new(db.path.clone());
        src.poll();
        let meta = json!({ "displayText": "write a hello program", "comments": [], "attachments": [], "agent": "build" });
        db.msg("s1", "m3", 2_000_000, &json!({ "text": "write a hello program", "metadata": meta, "time": { "created": 2_000_000 } }).to_string());
        db.user("s1", "m5", 2_100_000, "now add a test for it");
        let via: Vec<_> = src.poll().into_iter().filter_map(|f| match f.kind {
            Kind::Prompt { via, .. } => Some(via),
            _ => None,
        }).collect();
        assert_eq!(via, [Some(App::OpencodeDesktop), None]);
    }

    #[test]
    fn one_prompt_written_twice_a_millisecond_apart_counts_once() {
        for v2 in [false, true] {
            let db = Db::new(&format!("twice-{v2}"), v2);
            history(&db);
            let mut src = OpenCode::new(db.path.clone());
            src.poll();
            db.user("s1", "m3", 2_000_000, "please fix the failing parser test now");
            db.user("s1", "m4", 2_000_001, "please fix the failing parser test now");
            assert_eq!(names(&src.poll()), ["prompt"]);
            assert!(src.poll().is_empty());

            db.user("s1", "m5", 3_000_000, "now add a test for the parser");
            db.user("s1", "m6", 3_005_000, "now add a test for the parser");
            let out = src.poll();
            let prompts: Vec<f64> = out.iter().filter(|f| f.kind.name() == "prompt").map(|f| f.ts).collect();
            assert_eq!(prompts, [3000.0, 3005.0]);
        }
    }

    #[test]
    fn an_image_sent_without_text_is_a_prompt_with_no_words() {
        for v2 in [false, true] {
            let db = Db::new(&format!("image-{v2}"), v2);
            history(&db);
            let mut src = OpenCode::new(db.path.clone());
            src.poll();
            let send = |id: &str, at: i64, mime: &str| {
                if v2 {
                    let files = json!([{ "data": "iVBORw0KGgo=", "mime": mime, "source": { "type": "inline" } }]);
                    db.msg("s1", id, at, &json!({ "text": "", "files": files, "time": { "created": at } }).to_string());
                } else {
                    db.user("s1", id, at, "");
                    db.part("s1", id, &format!("{id}-f"), at, &json!({ "type": "file", "mime": mime, "url": "data:x" }).to_string());
                }
            };
            send("m3", 2_000_000, "image/png");
            db.assistant("s1", "m4", 2_000_100, None);
            db.text("s1", "m4", 1, 2_000_200, "That is a cat.");
            db.finish("m4", 2_000_100, 2_010_000, "stop");
            let out = src.poll();
            assert_eq!(names(&out), ["prompt", "reply_done"], "v2 {v2}");
            assert!(matches!(&out[0].kind, Kind::Prompt { words: 0, pasted: false, .. }));
            assert_eq!(reply(&out[1]), (2010.0, 4));
            send("m5", 3_000_000, "text/plain");
            assert!(src.poll().is_empty(), "v2 {v2}");
        }
    }

    // As the desktop app 2.6.7 (lab run, 2026-12-24) and the terminal write them, cut down.
    #[test]
    fn the_name_opencode_writes_for_a_pasted_image_is_not_typed() {
        let db = Db::new("image-name", true);
        history(&db);
        let mut src = OpenCode::new(db.path.clone());
        src.poll();
        let mut send = |id: &str, at: i64, text: &str, source: &str, names: &[&str]| {
            let files: Vec<Value> = names.iter().map(|n| json!({ "data": "iVBORw0KGgo=", "mime": "image/png", "source": { "type": source }, "mention": { "start": 0, "end": n.len(), "text": n } })).collect();
            db.msg("s1", id, at, &json!({ "text": text, "files": files, "time": { "created": at } }).to_string());
            src.poll().iter().find_map(|f| if let Kind::Prompt { words, .. } = &f.kind { Some(*words) } else { None })
        };
        assert_eq!(send("m3", 2_000_000, "@pasted-image-1.png", "inline", &["@pasted-image-1.png"]), Some(0));
        assert_eq!(send("m4", 3_000_000, "[Image 1] [Image 2] what changed here?", "inline", &["[Image 1]", "[Image 2]"]), Some(3));
        assert_eq!(send("m5", 4_000_000, "make @logo.png smaller", "uri", &["@logo.png"]), Some(3), "a file the person picked");
    }

    // The 1.x terminal (packages/tui prompt, 1.19.6) keeps the name in the text and on the file's own part.
    #[test]
    fn a_pasted_image_in_a_1x_store_is_not_typed_either() {
        let db = Db::new("image-name-1x", false);
        history(&db);
        let mut src = OpenCode::new(db.path.clone());
        src.poll();
        let mut send = |id: &str, at: i64, text: &str, names: &[&str]| {
            db.user("s1", id, at, text);
            for (k, n) in names.iter().enumerate() {
                let source = json!({ "type": "file", "path": "logo.png", "text": { "start": 0, "end": n.len(), "value": n } });
                db.part("s1", id, &format!("{id}-u{k}"), at, &json!({ "type": "file", "mime": "image/png", "url": "data:x", "source": source }).to_string());
            }
            src.poll().iter().find_map(|f| if let Kind::Prompt { words, .. } = &f.kind { Some(*words) } else { None })
        };
        assert_eq!(send("m3", 2_000_000, "[Image 1] ", &["[Image 1]"]), Some(0));
        assert_eq!(send("m4", 3_000_000, "[Image 1] [Image 2] what changed here?", &["[Image 1]", "[Image 2]"]), Some(3));
        assert_eq!(send("m5", 4_000_000, "make @logo.png smaller", &["@logo.png"]), Some(3), "a file the person picked");
    }

    #[test]
    fn a_file_named_with_either_slash_on_windows_is_one_file() {
        let db = Db::new("windows-slashes", false);
        history(&db);
        let mut src = OpenCode::new(db.path.clone());
        src.poll();
        db.user("s1", "m3", 2_000_000, "write a hello program");
        db.assistant("s1", "m4", 2_000_100, None);
        db.tool("s1", "m4", 1, 2_001_000, "write", Some("D:\\w\\p\\hello.py"));
        db.add_part("s1", "m4", 2, 2_002_000, json!({ "type": "patch", "hash": "abc", "files": ["D:/w/p/hello.py"] }));
        db.finish("m4", 2_000_100, 2_010_000, "stop");
        let files = src.poll().iter().find_map(|f| match f.kind {
            Kind::ReplyDone { files_changed, .. } => Some(files_changed),
            _ => None,
        });
        assert_eq!(files, Some(1));
    }

    #[test]
    fn most_polls_look_only_at_recent_messages_and_miss_nothing() {
        let db = Db::rows("recent");
        history(&db);
        let mut src = OpenCode::new(db.path.clone());
        src.poll();
        let t = 2_000_000;
        db.user("s1", "m3", t, "please fix the failing parser test now");
        db.assistant("s1", "m4", t + 100, None);
        assert_eq!(names(&src.poll()), ["prompt"]);
        // A prompt in another session 7 hours later. The one before is still running.
        let later = t + RECENT_MS + 3_600_000;
        db.session("s9", None);
        db.user("s9", "m5", later, "look at the other one");
        src.whole = 0.0;
        assert_eq!(names(&src.poll()), ["prompt"]);

        db.text("s1", "m4", 1, later + 1_000, "Fixed it.");
        db.finish("m4", t + 100, later + 2_000, "stop");
        db.assistant("s9", "m6", later + 3_000, None);
        db.text("s9", "m6", 1, later + 4_000, "Looks fine.");
        db.finish("m6", later + 3_000, later + 5_000, "stop");
        let of = |out: &[Found]| out.iter().map(|f| (f.kind.name(), f.kind.session().unwrap().to_string())).collect::<Vec<_>>();
        assert_eq!(of(&src.poll()), [("reply_done", "s9".to_string())]);
        src.whole = 0.0;
        assert_eq!(of(&src.poll()), [("reply_done", "s1".to_string())]);
    }

    #[test]
    fn a_copy_left_by_a_killed_kairosd_is_removed() {
        let temp = tempfile::tempdir().unwrap();
        let make = |name: &str, files: &[&str]| {
            let dir = temp.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            files.iter().for_each(|f| std::fs::write(dir.join(f), "x").unwrap());
            dir
        };
        let left = make("kairos-opencode-a1b2c3", &["opencode.sqlite", "opencode.sqlite-wal", "opencode.sqlite-shm"]);
        let empty = make("kairos-opencode-d4e5f6", &[]);
        let other = make("kairos-opencode-notes", &["opencode.sqlite", "notes.txt"]);
        let theirs = make("opencode", &["opencode.sqlite"]);
        std::fs::write(temp.path().join("kairos-opencode-1.db"), "x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&theirs, temp.path().join("kairos-opencode-link")).unwrap();
        remove_copies_in(temp.path());
        assert!(!left.exists() && !empty.exists());
        assert!(other.join("notes.txt").is_file() && theirs.join("opencode.sqlite").is_file());
        assert!(temp.path().join("kairos-opencode-1.db").is_file());
    }

    #[test]
    fn an_unchanged_database_is_not_read_again_and_a_changed_one_is() {
        let db = Db::new("unchanged", false);
        history(&db);
        // Written long ago, so the write below can't land on the same time.
        let file = std::fs::File::options().write(true).open(&db.path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(3600)).unwrap();
        let mut src = OpenCode::new(db.path.clone());
        src.poll();
        src.poll();
        assert!(src.poll().is_empty());
        db.user("s1", "m3", 2_000_000, "please fix the failing parser test now");
        assert!(names(&src.poll()).contains(&"prompt"));
    }

    fn msg_id(ms: i64, n: i64) -> String {
        format!("msg_{:012x}ABCDEFGHIJKLMN", (ms * 0x1000 + n) & 0xffff_ffff_ffff)
    }

    #[test]
    fn a_message_name_says_when_it_was_sent() {
        // OpenCode's own fixture: 1717171717000 ms, counter 1.
        assert_eq!(sent_at("msg_fcf690388001ABCDEFGHIJKLMN", 1_717_171_717_150), None, "delivered at once");
        assert_eq!(sent_at("msg_fcf690388001ABCDEFGHIJKLMN", 1_717_171_718_500), Some(1_717_171_717_000));
        let at = 1_796_000_000_000;
        assert_eq!(sent_at(&msg_id(at - 40_000, 3), at), Some(at - 40_000));
        assert_eq!(sent_at(&msg_id(at - SENT_MIN_MS, 3), at), Some(at - SENT_MIN_MS));
        assert_eq!(sent_at(&msg_id(at - SENT_MAX_MS, 3), at), Some(at - SENT_MAX_MS));
        assert_eq!(sent_at(&msg_id(at - SENT_MIN_MS + 1, 3), at), None, "under a second before");
        assert_eq!(sent_at(&msg_id(at + 5, 1), at), None, "named after it was written");
        assert_eq!(sent_at(&msg_id(at - SENT_MAX_MS - 1, 1), at), None, "named too long before");
        assert_eq!(sent_at("m3", at), None);
        assert_eq!(sent_at("msg_+cf690388001ABCDEFGHIJKLMN", at), None);
    }

    #[test]
    fn prompts_sent_while_the_agent_works_say_when_they_were_sent_and_keep_the_time_they_arrived() {
        for v2 in [false, true] {
            let db = Db::new(&format!("queued-{v2}"), v2);
            history(&db);
            let mut src = OpenCode::new(db.path.clone());
            src.poll();
            let t = 2_000_000;
            db.user("s1", &msg_id(t, 1), t, "please fix the failing parser test now");
            db.assistant("s1", "a1", t + 100, None);
            db.tool("s1", "a1", 1, t + 5_000, "bash", None);
            db.finish("a1", t + 100, t + 60_000, "stop");
            // Typed 30 s and 40 s into the turn, written when it ended.
            db.user("s1", &msg_id(t + 30_000, 1), t + 60_001, "then add a test for the empty input case");
            db.user("s1", &msg_id(t + 40_000, 1), t + 60_004, "and update the changelog after that please");
            let got: Vec<(&str, f64, Option<f64>)> = src
                .poll()
                .iter()
                .map(|f| (f.kind.name(), f.ts, if let Kind::Prompt { sent, .. } = &f.kind { *sent } else { None }))
                .collect();
            let want = [
                ("prompt", secs(t), None),
                ("agent_start", secs(t + 5_000), None),
                ("reply_done", secs(t + 60_000), None),
                ("prompt", secs(t + 60_001), Some(secs(t + 30_000))),
                ("reply_done", secs(t + 60_001), None),
                ("prompt", secs(t + 60_004), Some(secs(t + 40_000))),
            ];
            assert_eq!(got, want, "v2 {v2}");
        }
    }

    #[test]
    fn interrupted_turn_closes_when_next_prompt_arrives() {
        let db = Db::new("interrupted", false);
        history(&db);
        let mut src = OpenCode::new(db.path.clone());
        src.poll();
        db.user("s1", "m3", 2_000_000, "please fix the failing parser test now");
        db.assistant("s1", "m4", 2_000_100, None);
        db.tool("s1", "m4", 1, 2_003_000, "bash", None);
        assert_eq!(names(&src.poll()), ["prompt", "agent_start"]);
        db.user("s1", "m5", 2_100_000, "stop, do something else instead");
        let out = src.poll();
        assert_eq!(names(&out), ["reply_done", "prompt"]);
        assert_eq!(out[0].ts, 2_003.0, "not before its start");

        let mut aborted = json!({ "role": "assistant", "time": { "created": 2_100_100, "completed": 2_101_000 } });
        aborted["error"] = json!({ "name": "MessageAbortedError" });
        db.msg("s1", "m6", 2_100_100, &aborted.to_string());
        let out = src.poll();
        assert_eq!(names(&out), ["reply_done"]);
        assert_eq!(out[0].ts, 2_101.0);
    }

    #[test]
    fn the_agent_starts_when_its_first_tool_runs_not_while_it_waits() {
        let waiting = r#"{"type":"tool","tool":"bash","state":{"status":"pending","input":{},"raw":""}}"#;
        let running = r#"{"type":"tool","tool":"bash","state":{"status":"running","input":{},"time":{"start":2058000}}}"#;
        let read = |src: &mut OpenCode| -> Vec<(&'static str, f64)> { src.poll().iter().map(|f| (f.kind.name(), f.ts)).collect() };
        let asked = |name: &str| {
            let db = Db::new(name, false);
            history(&db);
            let mut src = OpenCode::new(db.path.clone());
            src.poll();
            db.user("s1", "m3", 2_000_000, "please fix the failing parser test now");
            db.assistant("s1", "m4", 2_000_100, None);
            db.part("s1", "m4", "m4-1", 2_002_000, waiting);
            (db, src)
        };

        let (db, mut src) = asked("tool-waits");
        assert_eq!(read(&mut src), [("prompt", 2_000.0)]);
        db.part("s1", "m4", "m4-1", 2_058_000, running);
        assert_eq!(read(&mut src), [("agent_start", 2_058.0)]);
        assert!(src.poll().is_empty());

        // The message ends and the tool never ran.
        let (db, mut src) = asked("tool-never-ran");
        assert_eq!(names(&src.poll()), ["prompt"]);
        db.finish("m4", 2_000_100, 2_010_000, "stop");
        assert_eq!(read(&mut src), [("agent_start", 2_000.1), ("reply_done", 2_010.0)]);

        // OpenCode was closed while it waited.
        let (db, mut src) = asked("tool-closed");
        db.user("s1", "m5", 2_100_000, "are you still there");
        assert_eq!(read(&mut src), [("prompt", 2_000.0), ("agent_start", 2_000.1), ("reply_done", 2_000.1), ("prompt", 2_100.0)]);

        // The next prompt was sent before the tool ran.
        let (db, mut src) = asked("tool-steered");
        db.user("s1", "m5", 2_030_000, "and the lexer test");
        db.part("s1", "m4", "m4-1", 2_058_000, running);
        assert_eq!(read(&mut src), [("prompt", 2_000.0), ("agent_start", 2_000.1), ("reply_done", 2_030.0), ("prompt", 2_030.0)]);
    }

    #[test]
    fn injected_messages_and_child_sessions_are_not_prompts() {
        let db = Db::new("injected", false);
        history(&db);
        db.session("child", Some("s1"));
        let mut src = OpenCode::new(db.path.clone());
        src.poll();

        db.msg("s1", "m3", 2_000_000, r#"{"role":"user","time":{"created":2000000}}"#);
        db.part("s1", "m3", "m3-t", 2_000_000, r#"{"type":"text","text":"Called the Read tool","synthetic":true}"#);
        db.part("s1", "m3", "m3-c", 2_000_001, r#"{"type":"compaction","auto":true}"#);
        db.assistant("s1", "m4", 2_000_100, Some((2_001_000, "stop")));
        db.text("s1", "m4", 1, 2_000_200, "summary of the conversation so far");
        db.msg("s1", "m5", 2_000_300, r#"{"role":"assistant","agent":"compaction","time":{"created":2000300,"completed":2000400},"finish":"stop"}"#);
        db.user("child", "c1", 2_002_000, "look into the parser module");
        db.assistant("child", "c2", 2_002_100, Some((2_003_000, "stop")));
        assert!(src.poll().is_empty());
    }

    #[test]
    fn a_bad_session_row_does_not_block_the_other_sessions() {
        let db = Db::new("bad-session-row", true);
        history(&db);
        let mut src = OpenCode::new(db.path.clone());
        assert!(src.poll().is_empty());

        db.c.execute("INSERT INTO session_v2 (id, parent_id, directory) VALUES ('bad', NULL, X'FF')", []).unwrap();
        db.user("bad", "b1", 2_000_000, "prompt in bad dir session");
        db.c.execute("INSERT INTO session_v2 (id, parent_id, directory) VALUES (X'FF', NULL, '/w/x')", []).unwrap();
        db.c.execute(
            "INSERT INTO session_message VALUES ('x1', X'FF', 'user', 2000500, 2000500, 2000500, '{\"text\":\"bad id\"}')",
            [],
        )
        .unwrap();
        db.session("s2", None);
        db.user("s2", "m3", 2_001_000, "please fix the failing parser test now");

        let out = src.poll();
        let prompts: Vec<(&str, Option<&Path>)> = out
            .iter()
            .filter_map(|f| match &f.kind {
                Kind::Prompt { session, .. } => Some((session.as_str(), f.cwd.as_deref())),
                _ => None,
            })
            .collect();
        assert_eq!(prompts, [("bad", None), ("s2", Some(Path::new("/w/p")))]);
        assert!(src.poll().is_empty());
    }

    #[test]
    fn a_failed_work_read_does_not_consume_the_turn() {
        let db = Db::rows("retry");
        history(&db);
        let mut src = OpenCode::new(db.path.clone());
        src.poll();
        let before = src.state();
        db.user("s1", "m3", 2_000_000, "change the file");
        db.assistant("s1", "m4", 2_000_100, Some((2_002_000, "stop")));
        db.add_part("s1", "m4", 1, 2_001_000, json!({
            "type": "tool", "name": "write", "id": "one", "state": { "status": "completed" },
            "time": { "created": 2_000_200, "completed": "bad timestamp" }
        }));
        assert!(src.poll().is_empty());
        assert_eq!(src.health().unreadable, 1);
        assert_eq!(src.state(), before);
        db.session("s2", None);
        db.user("s2", "m5", 2_004_000, "an unrelated prompt");
        db.assistant("s2", "m6", 2_004_100, Some((2_005_000, "stop")));
        let healthy = src.poll();
        assert_eq!(names(&healthy), ["prompt", "reply_done"]);
        assert!(healthy.iter().all(|f| f.kind.session() == Some("s2")));
        assert_eq!(src.health().unreadable, 1);
        let saved = src.state();
        let mut src = OpenCode::new(db.path.clone());
        src.restore(&saved);
        assert!(src.poll().is_empty());
        db.c.execute("UPDATE session_part SET data = json_set(data, '$.time.completed', 2001000) WHERE message_id = 'm4'", []).unwrap();
        assert_eq!(names(&src.poll()), ["prompt", "agent_start", "reply_done"]);
        assert!(src.poll().is_empty());
    }

    #[test]
    fn t3_codes_own_jobs_are_not_prompts() {
        for v2 in [false, true] {
            let db = Db::new(&format!("t3-{v2}"), v2);
            let table = if v2 { "session_v2" } else { "session" };
            db.c.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN title TEXT")).unwrap();
            history(&db);
            let mut src = OpenCode::new(db.path.clone());
            assert!(src.poll().is_empty());
            db.session("job", None);
            db.c.execute(&format!("UPDATE {table} SET title = 'T3 Code generateThreadTitle' WHERE id = 'job'"), []).unwrap();
            db.user("job", "j1", 2_000_000, "Write a short title for this thread. User message: please write a small hello program");
            db.assistant("job", "j2", 2_000_100, Some((2_001_000, "stop")));
            db.session("thread", None);
            db.c.execute(&format!("UPDATE {table} SET title = 'T3 Code thread' WHERE id = 'thread'"), []).unwrap();
            db.user("thread", "t1", 2_002_000, "please write a small hello program in python");
            let out = src.poll();
            let prompts: Vec<&str> = out
                .iter()
                .filter_map(|f| match &f.kind {
                    Kind::Prompt { session, .. } => Some(session.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(prompts, ["thread"], "v2 {v2}");
        }
    }

    impl Db {
        fn finished(&self, sid: &str, msg: &str, n: usize, end: i64, name: &str, status: &str, input: Value, metadata: Value) {
            let id = format!("{msg}-{n}");
            let state = json!({ "status": status, "input": input, "metadata": metadata });
            let part = if self.v2 {
                json!({ "type": "tool", "id": id, "name": name, "time": { "created": end - 50, "completed": end }, "state": state })
            } else {
                let mut state = state;
                state["time"] = json!({ "start": end - 50, "end": end });
                json!({ "type": "tool", "tool": name, "state": state })
            };
            self.add_part(sid, msg, n, end, part);
        }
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

    fn work_flow(db: Db) {
        history(&db);
        db.session("child", Some("s1"));
        let mut src = OpenCode::new(db.path.clone());
        assert!(src.poll().is_empty());

        db.user("s1", "m3", 2_000_000, "please fix the failing parser test now");
        db.assistant("s1", "m4", 2_000_100, None);
        let filediff = |a: i64, d: i64| json!({ "filediff": { "file": "/w/p/a.rs", "additions": a, "deletions": d, "patch": "ignored" } });
        db.finished("s1", "m4", 1, 2_001_000, "edit", "completed", json!({ "filePath": "/w/p/a.rs" }), filediff(3, 1));
        db.finished("s1", "m4", 2, 2_002_000, "write", "completed", json!({ "filePath": "/w/p/new.rs", "content": "a\nb\n" }), json!({ "exists": false }));
        db.finished("s1", "m4", 3, 2_003_000, "write", "completed", json!({ "filePath": "/w/p/old.rs", "content": "a\nb\n" }), json!({ "exists": true }));
        db.finished("s1", "m4", 4, 2_004_000, "edit", "error", json!({ "filePath": "/w/p/a.rs" }), json!({}));
        let patch = "*** Begin Patch\n*** Update File: src/x.rs\n@@\n keep\n-a\n+b\n+c\n*** Add File: n.rs\n+1\n*** Delete File: d.rs\n*** End Patch";
        db.finished("s1", "m4", 5, 2_005_000, "apply_patch", "completed", json!({ "patchText": patch }), json!({}));
        let commit = |at: i64, n: usize, cmd: &str, out: &str| {
            db.finished("s1", "m4", n, at, "bash", "completed", json!({ "command": cmd, "workdir": "sub" }), json!({ "output": out, "exit": 0 }));
        };
        commit(2_006_000, 6, "git add -A && git commit -m 'fix it'", "[main abc1234] fix it\n 1 file changed\n");
        commit(2_007_000, 7, "git commit -m again", "nothing to commit, working tree clean\n");
        commit(2_008_000, 8, "git status", "[main fffffff] not a commit\n");
        db.assistant("child", "c2", 2_008_500, None);
        db.finished("child", "c2", 1, 2_009_000, "edit", "completed", json!({ "filePath": "/w/p/b.rs" }), json!({ "filediff": { "file": "/w/p/b.rs", "additions": 5, "deletions": 0 } }));
        let out = src.poll();
        let expected = [
            "s1 /w/p/a.rs +3 -1",
            "s1 /w/p/new.rs +2 -0",
            "s1 /w/p/old.rs +0 -0",
            "s1 src/x.rs +2 -1",
            "s1 n.rs +1 -0",
            "s1 commit abc1234 in /w/p/sub",
            "child /w/p/b.rs +5 -0",
        ];
        assert_eq!(work(&out), expected);
        assert_eq!(names(&out).iter().filter(|n| matches!(**n, "prompt" | "agent_start")).count(), 2);
        assert!(src.poll().is_empty());

        let mut again = OpenCode::new(db.path.clone());
        again.restore(&src.state());
        assert!(again.poll().is_empty());
        db.finished("s1", "m4", 9, 2_020_000, "edit", "completed", json!({ "filePath": "/w/p/c.rs" }), filediff(1, 0));
        assert_eq!(work(&again.poll()), ["s1 /w/p/c.rs +1 -0"]);
    }

    #[test]
    fn edits_and_commits_from_tool_results_legacy() {
        work_flow(Db::new("legacy-work", false));
    }

    #[test]
    fn edits_and_commits_from_tool_results_v2() {
        work_flow(Db::new("v2-work", true));
    }

    #[test]
    fn edits_and_commits_from_tool_results_part_rows() {
        work_flow(Db::rows("rows-work"));
    }

    fn question_flow(db: Db) {
        history(&db);
        let mut src = OpenCode::new(db.path.clone());
        assert!(src.poll().is_empty());
        db.user("s1", "m3", 2_000_000, "please fix the failing parser test now");
        db.assistant("s1", "m4", 2_000_100, None);
        let questions = json!({ "questions": [{ "header": "Scope", "question": "Which parser should I fix first?", "options": [{ "label": "Lexer", "description": "Fix the lexer" }] }] });
        db.finished("s1", "m4", 1, 2_040_000, "question", "completed", questions.clone(), json!({ "answers": [["Lexer first please"]], "truncated": false }));
        db.finished("s1", "m4", 2, 2_050_000, "question", "error", questions, json!({}));
        let answered: Vec<Kind> = src.poll().into_iter().filter(|f| f.kind.name() == "answered").map(|f| f.kind).collect();
        let asked = 2_039_950.0 / 1000.0;
        assert_eq!(answered, [Kind::Answered { session: "s1".into(), asked, why: Ask::Question, shown_words: 11, answer_words: 3 }]);
    }

    #[test]
    fn answering_the_question_tool_is_answered() {
        question_flow(Db::new("legacy-question", false));
        question_flow(Db::new("v2-question", true));
        question_flow(Db::rows("rows-question"));
        let state = json!({ "input": { "questions": [{ "question": "which one?" }] }, "metadata": { "answers": [["a"]] } });
        let mut out = Vec::new();
        tool_work(0.0, 2_040.0, None, "s1", "question", &state, &mut out);
        assert!(out.is_empty(), "a question with no start time is left out");
    }

    // Rows opencode 2.4.1 wrote for one prompt (write, edit, write over a file, commit), shortened.
    #[test]
    fn a_real_opencode_2_4_session() {
        let db = Db::rows("real-24");
        history(&db);
        let mut src = OpenCode::new(db.path.clone());
        assert!(src.poll().is_empty());

        let t = 1_795_548_259_000;
        let user = json!({ "time": { "created": t + 223 }, "text": "add a small vector helper module with a dot product and a norm, then commit it", "files": [] });
        db.msg("s1", "m3", t + 223, &user.to_string());
        let assistant = |id: &str, at: i64, end: i64, finish: &str| {
            let data = json!({
                "time": { "created": at, "firstToken": at + 1008, "streamed": at + 1017, "completed": end },
                "agent": "build", "model": { "id": "test-model", "providerID": "fake" }, "content": [],
                "finish": finish, "rawFinish": finish.replace('-', "_"), "cost": 0
            });
            db.msg("s1", id, at, &data.to_string());
        };
        let tool = |msg: &str, n: usize, id: &str, at: i64, end: i64, name: &str, input: Value, reply: &str, metadata: Value| {
            let state = json!({ "status": "completed", "input": input, "content": [{ "type": "text", "text": reply }], "metadata": metadata });
            let part = json!({ "type": "tool", "id": id, "name": name, "executed": false, "state": state, "time": { "created": at, "ran": at + 4, "completed": end } });
            db.add_part("s1", msg, n, end, part);
        };
        let plain = json!({ "truncated": false });

        assistant("m4", t + 242, t + 1284, "tool-calls");
        db.text("s1", "m4", 0, t + 1258, "I'll add the vector helpers first.");
        let vec_py = "def dot(a, b):\n    return sum(x * y for x, y in zip(a, b))\n\n\ndef norm(a):\n    return dot(a, a)\n";
        tool("m4", 1, "call_0", t + 1253, t + 1264, "write", json!({ "path": "vec.py", "content": vec_py }), "Created file successfully: vec.py", plain.clone());
        assistant("m5", t + 1296, t + 2333, "tool-calls");
        let edited = json!({ "files": [{ "file": "vec.py", "patch": "Index: vec.py", "status": "modified", "additions": 2, "deletions": 1 }], "truncated": false });
        let edit = json!({ "path": "vec.py", "oldString": "    return dot(a, a)\n", "newString": "    import math\n    return math.sqrt(dot(a, a))\n" });
        tool("m5", 0, "call_1", t + 2305, t + 2314, "edit", edit, "Edited vec.py (1 replacement)", edited);
        assistant("m6", t + 2347, t + 3388, "tool-calls");
        tool("m6", 0, "call_2", t + 3357, t + 3367, "write", json!({ "path": "README.md", "content": "# demo\n" }), "Wrote file successfully: README.md", plain);
        assistant("m7", t + 3404, t + 4504, "tool-calls");
        let ran = json!({ "status": "completed", "truncated": false, "exit": 0 });
        let commit = "[main b782208] add vec helpers\n 2 files changed, 9 insertions(+)\n create mode 100644 vec.py\n";
        tool("m7", 0, "call_3", t + 4416, t + 4498, "shell", json!({ "command": "git add -A && git commit -m 'add vec helpers'" }), commit, ran);
        assistant("m8", t + 4516, t + 5535, "stop");
        db.text("s1", "m8", 0, t + 5527, "Added vec.py with dot and norm, updated the README and committed it all.");

        let out = src.poll();
        assert_eq!(names(&out), ["prompt", "agent_start", "agent_edit", "agent_edit", "agent_edit", "agent_commit", "reply_done"]);
        assert_eq!(work(&out), ["s1 vec.py +6 -0", "s1 vec.py +2 -1", "s1 README.md +0 -0", "s1 commit b782208 in /w/p"]);
        assert!(matches!(&out[0].kind, Kind::Prompt { words: 16, pasted: false, .. }));
        match &out[6].kind {
            Kind::ReplyDone { reply_words, tools, files_changed, model, .. } => {
                assert_eq!((*reply_words, *tools, *files_changed, model.as_deref()), (19, 4, 2, Some("test-model")));
            }
            k => panic!("{k:?}"),
        }
        assert!(src.poll().is_empty());
    }

    #[test]
    fn opencode_2_2_names_the_file_path_and_counts_each_file_an_edit_or_patch_changed() {
        let db = Db::new("v22-work", true);
        history(&db);
        let mut src = OpenCode::new(db.path.clone());
        assert!(src.poll().is_empty());

        db.user("s1", "m3", 2_000_000, "add the vector helpers to the project please");
        db.assistant("s1", "m4", 2_000_100, None);
        let tool = |n: usize, end: i64, name: &str, input: Value, metadata: Value, reply: &str| {
            let state = json!({ "status": "completed", "input": input, "content": [{ "type": "text", "text": reply }], "metadata": metadata });
            let part = json!({ "type": "tool", "id": format!("m4-{n}"), "name": name, "time": { "created": end - 50, "completed": end }, "state": state });
            db.add_part("s1", "m4", n, end, part);
        };
        let file = |file: &str, a: u32, d: u32| json!({ "file": file, "patch": "ignored", "status": "modified", "additions": a, "deletions": d });
        let unknown = json!({ "truncated": false });
        tool(1, 2_001_000, "write", json!({ "path": "/w/p/vec.py", "content": "a\nb\n" }), unknown.clone(), "Created file successfully: vec.py");
        tool(2, 2_002_000, "write", json!({ "path": "/w/p/old.txt", "content": "a\n" }), unknown.clone(), "Wrote file successfully: old.txt");
        tool(3, 2_003_000, "edit", json!({ "path": "/w/p/vec.py", "oldString": "a", "newString": "b" }), json!({ "files": [file("vec.py", 7, 1)] }), "Edited vec.py (1 replacement)");
        let patch = "*** Begin Patch\n*** Update File: x.rs\n@@\n-a\n+b\n+c\n*** Add File: n.rs\n+1\n*** End Patch";
        let applied = json!({ "applied": [], "files": [file("x.rs", 2, 1), file("n.rs", 1, 0)] });
        tool(4, 2_004_000, "patch", json!({ "patchText": patch }), applied, "Success. Updated the following files:\nM x.rs\nA n.rs");
        let shell = json!({ "status": "completed", "exit": 0, "truncated": false });
        tool(5, 2_005_000, "shell", json!({ "command": "git commit -am 'add vec'", "workdir": "/w/p" }), shell.clone(), "[main abc1234] add vec\n 1 file changed\n");
        tool(6, 2_005_500, "shell", json!({ "command": "python3 vec.py", "workdir": "/w/p" }), shell, "[main fffffff] not a commit\n");
        db.finish("m4", 2_000_100, 2_006_000, "stop");

        let out = src.poll();
        assert_eq!(work(&out), ["s1 /w/p/vec.py +2 -0", "s1 /w/p/old.txt +0 -0", "s1 vec.py +7 -1", "s1 x.rs +2 -1", "s1 n.rs +1 -0", "s1 commit abc1234 in /w/p"]);
        let files = out.iter().find_map(|f| match f.kind {
            Kind::ReplyDone { files_changed, .. } => Some(files_changed),
            _ => None,
        });
        assert_eq!(files, Some(4));
    }

    struct Desktop(PathBuf);

    impl Desktop {
        fn new(name: &str, windows: &[&str]) -> Desktop {
            let dir = std::env::temp_dir().join(format!("kairos-opencode-desktop-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("opencode.settings"), json!({ "windowIds": windows, "backgroundColor": "#fff" }).to_string()).unwrap();
            Connection::open(dir.join("drafts.sqlite"))
                .unwrap()
                .execute_batch("CREATE TABLE state (name TEXT, key TEXT, value TEXT, updated_at INTEGER, PRIMARY KEY (name, key));")
                .unwrap();
            Desktop(dir)
        }

        fn set(&self, window: &str, key: &str, value: Value) {
            Connection::open(self.0.join("drafts.sqlite"))
                .unwrap()
                .execute("INSERT OR REPLACE INTO state VALUES (?1, ?2, ?3, 0)", params![format!("opencode.window.{window}.dat"), key, value.to_string()])
                .unwrap();
        }

        // A window on a session tab in `folder`, with a draft tab open next to it.
        fn window(&self, id: &str, server: &str, folder: &str) {
            let key = format!("{server}\n/server/c2lkZWNhcg/session/ses_{id}");
            self.set(id, "tabs", json!([{ "type": "session", "server": server, "sessionId": format!("ses_{id}") },
                                        { "type": "draft", "draftID": format!("d{id}"), "server": server, "directory": "/w/draft" }]));
            let mut info = Map::new();
            info.insert(key.clone(), json!({ "title": "t", "directory": folder, "prompted": true }));
            self.set(id, "tabs.info", Value::Object(info));
            self.set(id, "tabs.recent", json!({ "key": key }));
        }
    }

    #[test]
    fn rune_reads_the_open_tab_while_the_app_owns_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let old = Desktop::new("old", &["w1"]);
        old.window("w1", "sidecar", "/w/old");
        let dirs = [dir.path().to_owned(), old.0.clone()];
        let db = dir.path().join("opencode.sqlite");
        let app = Connection::open(&db).unwrap();
        app.execute_batch(
            "PRAGMA locking_mode = EXCLUSIVE; PRAGMA journal_mode = WAL;
             CREATE TABLE state (name TEXT, key TEXT, value TEXT, PRIMARY KEY (name, key));
             INSERT INTO state VALUES ('opencode.settings', 'windowIds', '[\"one\"]');"
        ).unwrap();
        let set = |key: &str, v: Value| {
            app.execute("INSERT OR REPLACE INTO state VALUES ('opencode.window.one.dat', ?1, ?2)", params![key, v.to_string()]).unwrap();
        };
        set("tabs.recent", json!({"key":"draft:d"}));
        set("tabs", json!([{"type":"draft","draftID":"d","server":"sidecar","directory":"/w/new"}]));
        set("lastActiveUrl", json!("/new-session?draftId=d"));
        assert_eq!(desktop_folder(&dirs), Some(PathBuf::from("/w/new")));
        assert_eq!(desktop_folder(&dirs), Some(PathBuf::from("/w/new")));
        app.execute_batch("PRAGMA wal_checkpoint(RESTART)").unwrap();
        let size = stamp(&db)[1].0;
        set("lastActiveUrl", json!("/"));
        assert_eq!(stamp(&db)[1].0, size);
        assert_eq!(desktop_folder(&dirs), None);
        let page = "/server/c2lkZWNhcg/session/ses_a";
        let key = format!("sidecar\n{page}");
        set("lastActiveUrl", json!(page));
        set("tabs.recent", json!({"key":key}));
        set("tabs.info", json!({(key.clone()):{"directory":"/w/other"}}));
        assert_eq!(desktop_folder(&dirs), Some(PathBuf::from("/w/other")));
        app.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
        assert_eq!(stamp(&db)[1].0, 0);
        assert_eq!(desktop_folder(&dirs), Some(PathBuf::from("/w/other")));
        set("lastActiveUrl", json!("/server/c2lkZWNhcg/session/ses_child"));
        assert_eq!(desktop_folder(&dirs), None);
        set("tabs.recent", json!({"key":key, "routeSessionId":"ses_child"}));
        assert_eq!(desktop_folder(&dirs), Some(PathBuf::from("/w/other")));
        set("lastActiveUrl", json!("/server/remote/session/ses_child"));
        assert_eq!(desktop_folder(&dirs), None);
        set("lastActiveUrl", json!("/server/c2lkZWNhcg/session/ses_child"));
        app.execute("UPDATE state SET value = '[\"one\",\"two\"]' WHERE key = 'windowIds'", []).unwrap();
        assert_eq!(desktop_folder(&dirs), None);
        drop(app);
        assert_eq!(desktop_folder(&dirs), Some(PathBuf::from("/w/old")));
    }

    #[test]
    fn a_store_that_cannot_be_read_right_now_keeps_the_tab_for_a_moment() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("opencode.sqlite");
        let app = Connection::open(&db).unwrap();
        app.execute_batch(
            "PRAGMA locking_mode = EXCLUSIVE; PRAGMA journal_mode = WAL;
             CREATE TABLE state (name TEXT, key TEXT, value TEXT, PRIMARY KEY (name, key));
             INSERT INTO state VALUES ('opencode.settings', 'windowIds', '[\"one\"]');",
        )
        .unwrap();
        let set = |key: &str, v: Value| {
            app.execute("INSERT OR REPLACE INTO state VALUES ('opencode.window.one.dat', ?1, ?2)", params![key, v.to_string()]).unwrap();
        };
        set("tabs.recent", json!({"key":"draft:d"}));
        set("tabs", json!([{"type":"draft","draftID":"d","server":"sidecar","directory":"/w/p"}]));
        set("lastActiveUrl", json!("/new-session?draftId=d"));
        let first = std::thread::scope(|s| s.spawn(|| rune_folder(&db)).join().unwrap());
        assert_eq!(first, Some(PathBuf::from("/w/p")), "looked up on another thread");

        // A log cut short can't be read.
        let wal = dir.path().join("opencode.sqlite-wal");
        let whole = std::fs::read(&wal).unwrap();
        std::fs::write(&wal, &whole[..10]).unwrap();
        assert_eq!(rune_folder(&db), Some(PathBuf::from("/w/p")));
        last().get_mut(&db).unwrap().read_ms -= TAB_KEEP_MS + 1000;
        assert_eq!(rune_folder(&db), None, "not for longer");

        // A store that reads fine and shows no project says so right away.
        std::fs::write(&wal, &whole).unwrap();
        assert_eq!(rune_folder(&db), Some(PathBuf::from("/w/p")));
        set("lastActiveUrl", json!("/"));
        assert_eq!(rune_folder(&db), None);
    }

    #[test]
    fn broken_inactive_profile_does_not_hide_the_open_tab() {
        let bad = tempfile::tempdir().unwrap();
        std::fs::write(bad.path().join("opencode.sqlite"), b"broken database file").unwrap();
        let old = Desktop::new("working", &["w1"]);
        old.window("w1", "sidecar", "/w/project");
        assert_eq!(desktop_folder(&[bad.path().to_owned(), old.0.clone()]), Some(PathBuf::from("/w/project")));
    }

    #[test]
    fn the_desktop_window_is_in_the_folder_of_its_open_tab() {
        let d = Desktop::new("one", &["w1"]);
        d.window("w1", "sidecar", "/w/p");
        assert_eq!(desktop_folder(&[d.0.clone()]), Some(PathBuf::from("/w/p")));
        d.set("w1", "tabs.recent", json!({ "key": "draft:dw1" }));
        assert_eq!(desktop_folder(&[d.0.clone()]), Some(PathBuf::from("/w/draft")));
        assert_eq!(desktop_folder(&[d.0.join("nothing-here")]), None);
    }

    #[test]
    fn the_desktop_window_has_no_folder_when_its_windows_disagree_or_the_tab_is_elsewhere() {
        let two = Desktop::new("two", &["w1", "w2"]);
        two.window("w1", "sidecar", "/w/p");
        two.window("w2", "sidecar", "/w/q");
        assert_eq!(desktop_folder(&[two.0.clone()]), None);
        two.window("w2", "sidecar", "/w/p");
        assert_eq!(desktop_folder(&[two.0.clone()]), Some(PathBuf::from("/w/p")));

        // An open window whose tab can't be read might be the one in front.
        let blank = Desktop::new("blank", &["w1", "w2"]);
        blank.window("w1", "sidecar", "/w/p");
        assert_eq!(desktop_folder(&[blank.0.clone()]), None);

        let remote = Desktop::new("remote", &["w1"]);
        remote.window("w1", "work-box", "/w/p");
        assert_eq!(desktop_folder(&[remote.0.clone()]), None);
    }

    #[test]
    fn a_fork_does_not_repeat_what_it_copied() {
        for v2 in [false, true] {
            let db = Db::new(&format!("fork-{v2}"), v2);
            let table = if v2 { "session_v2" } else { "session" };
            db.c.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN time_created INTEGER")).unwrap();
            history(&db);
            let mut src = OpenCode::new(db.path.clone());
            src.poll();
            let turn = |sid: &str, at: i64| {
                db.user(sid, &format!("{sid}-u{at}"), at, "please fix the failing parser test now");
                db.assistant(sid, &format!("{sid}-a{at}"), at + 100, Some((at + 5_000, "stop")));
                db.text(sid, &format!("{sid}-a{at}"), 1, at + 200, "Fixed.");
            };
            turn("s1", 2_000_000);
            assert_eq!(names(&src.poll()), ["prompt", "reply_done"], "v2 {v2}");
            db.session("s2", None);
            db.c.execute(&format!("UPDATE {table} SET time_created = 2100000 WHERE id = 's2'"), []).unwrap();
            turn("s2", 2_000_000);
            turn("s2", 2_100_010);
            let out = src.poll();
            assert_eq!(names(&out), ["prompt", "reply_done"], "v2 {v2}");
            assert_eq!(out[0].ts, 2_100.01);
        }
    }

    #[test]
    fn a_prompt_another_t3_code_agent_sent_makes_no_turn() {
        let mut t3 = crate::sources::t3code::tests::store("opencode-agent");
        t3.thread_for("p1", "opencode", "s1");
        t3.message("p1", 10, "agent", "mcp", "");
        t3.message("p1", 100, "user", "web", "");
        // 2026-11-07T05:00:00Z
        let t = 1_794_027_600_000;
        let db = Db::new("t3-agent", true);
        history(&db);
        let new = || OpenCode { t3: T3Code::new(vec![t3.path.clone()]), ..OpenCode::new(db.path.clone()) };
        let mut src = new();
        src.poll();
        let turn = |n: u32, at: i64| {
            db.user("s1", &format!("u{n}"), at, "please fix the failing parser test now");
            db.assistant("s1", &format!("a{n}"), at + 100, None);
            db.tool("s1", &format!("a{n}"), 1, at + 1_000, "bash", None);
        };
        turn(1, t + 11_000);
        assert!(src.poll().is_empty());
        let mut src = {
            let mut again = new();
            again.restore(&src.state());
            again
        };
        db.finish("a1", t + 11_100, t + 60_000, "stop");
        assert!(src.poll().is_empty(), "nor does its end, after a restart");
        turn(2, t + 101_000);
        assert_eq!(names(&src.poll()), ["prompt", "agent_start"]);
    }
}
