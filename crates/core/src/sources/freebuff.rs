use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::snapshot::{mtime, now, Snapshots, Turn};
use super::{work, words, Found, Health, Source};
use crate::event::Kind;
use crate::secret::{digest, prompt_hash};
use crate::{prompt_shape, prompt_stats};

const MAX_FILE: u64 = 64 * 1024 * 1024;
const MESSAGES: &str = "chat-messages.json";
const RUN_STATE: &str = "run-state.json";
// The npm launcher notes the version it installed here, and restarts the CLI on an update.
const INSTALLED: &str = "freebuff-metadata.json";
// How the agent's history frames what the person typed while it was working.
const STEERING: &str = "<user_message_sent_while_working>";
const STOPPED: &str = "[response interrupted]";
const EDIT_TOOLS: [&str; 3] = ["write_file", "str_replace", "apply_patch"];
// What the SDK answers for a file it changed. Anything else is an error message.
const CHANGED: [&str; 4] =
    ["String replace applied successfully.", "Created file successfully.", "Overwrote file successfully.", "Applied 1 patch operation."];
const CREATED: &str = "Created file successfully.";
// A replacement that didn't go in puts its error before this, so the line stands alone only when they all did.
const REPLACED: &str = "message: String replace applied successfully.";

/// Codebuff keeps its chats in the same folder, written the same way.
pub fn default_roots() -> Vec<PathBuf> {
    let dir = std::env::var_os("FREEBUFF_CONFIG_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| dirs::home_dir().map(|h| h.join(".config").join("manicode")));
    dir.into_iter().collect()
}

fn installed(root: &Path) -> Option<String> {
    let meta: Value = serde_json::from_str(&fs::read_to_string(root.join(INSTALLED)).ok()?).ok()?;
    let v = meta.get("version")?.as_str()?;
    (!v.is_empty() && v.len() <= 32 && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')).then(|| v.to_string())
}

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

// The CLI names messages after the millisecond it made them: `user-<ms>`, `sys-<ms>`, `ai-<ms>-<random hex>`.
fn named_at(id: &str, prefix: &str) -> Option<f64> {
    let rest = id.strip_prefix(prefix)?;
    let ms = if prefix == "ai-" { rest.split_once('-')?.0 } else { rest };
    if ms.len() != 13 || !ms.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(ms.parse::<u64>().ok()? as f64 / 1000.0)
}

fn bubble_at(m: &Value) -> Option<f64> {
    (s(m, "variant") == Some("user")).then(|| named_at(s(m, "id")?, "user-")).flatten()
}

fn shell_at(m: &Value) -> Option<f64> {
    (s(m, "variant") == Some("ai")).then(|| named_at(s(m, "id")?, "ai-")).flatten()
}

fn readable(m: &Value) -> bool {
    match (s(m, "id"), s(m, "variant")) {
        (Some(_), Some("user")) => bubble_at(m).is_some(),
        (Some(id), Some(_)) if id.starts_with("ai-") => shell_at(m).is_some(),
        (Some(_), Some(_)) => true,
        _ => false,
    }
}

// A tool call's id is base64url of the low 32 bits of the millisecond it was made, then 32 random bits. `near`, the
// start of the reply it is in, gives the rest.
fn call_at(id: &str, near: f64) -> Option<f64> {
    if id.len() != 11 {
        return None;
    }
    let mut bits: u128 = 0;
    for b in id.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        bits = bits << 6 | u128::from(v);
    }
    if bits & 3 != 0 {
        return None;
    }
    let low = (bits >> 34) as i64;
    let near = (near * 1000.0) as i64;
    let mut ms = (near & !0xffff_ffff) | low;
    if ms < near - (1 << 31) {
        ms += 1 << 32;
    } else if ms > near + (1 << 31) {
        ms -= 1 << 32;
    }
    Some(ms as f64 / 1000.0)
}

// A terminal pastes line breaks as carriage returns, and the CLI keeps them as they came.
fn typed(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn reply_words(text: &str) -> usize {
    let text = text.trim_end();
    words(text.strip_suffix(STOPPED).unwrap_or(text))
}

// What a new file holds once the runtime drops the code fence a model may wrap it in.
fn unfenced(content: &str) -> &str {
    let Some((tag, body)) = content.strip_prefix("```").and_then(|rest| rest.split_once('\n')) else { return content };
    match body.strip_suffix("\n```") {
        Some(inner) if tag.bytes().all(|b| b.is_ascii_alphabetic()) => inner,
        _ => content,
    }
}

// Unified diff headers aren't lines, as the runtime's own check has it.
fn patch_lines(diff: &str) -> (u32, u32) {
    work::hunk_counts(diff.lines().filter(|l| !l.starts_with("+++") && !l.starts_with("---")))
}

// A replacement with allowMultiple counts once: how many copies it changed isn't kept.
fn replaced(input: &Value) -> Option<(u32, u32)> {
    let mut sum = (0u32, 0u32);
    for r in input.get("replacements")?.as_array()? {
        let (added, removed) = work::diff_counts(s(r, "oldString")?, s(r, "newString")?)?;
        sum = (sum.0.saturating_add(added), sum.1.saturating_add(removed));
    }
    Some(sum)
}

#[derive(Default)]
struct Reply {
    words: usize,
    tools: usize,
    calls: Vec<f64>,
    files: BTreeSet<String>,
    // Lines the agent changed per file, and commit commands with what they printed, at the time of the call.
    edits: Vec<(f64, String, (u32, u32))>,
    commands: Vec<(f64, String, String)>,
}

// Only the main agent's own text is read; what a subagent wrote stays inside its block.
fn walk(blocks: &[Value], top: bool, near: f64, r: &mut Reply) {
    let mut spawns = BTreeSet::new();
    for b in blocks {
        match s(b, "type") {
            Some("text") if top && s(b, "textType") != Some("reasoning") => r.words += s(b, "content").map_or(0, reply_words),
            Some(ty @ ("tool" | "ask-user")) => {
                r.tools += usize::from(top);
                let at = s(b, "toolCallId").and_then(|id| call_at(id, near));
                r.calls.extend(at);
                if ty == "tool" {
                    tool(b, at, r);
                }
            }
            Some("agent") => {
                if let Some(id) = s(b, "spawnToolCallId") {
                    r.calls.extend(call_at(id, near));
                    r.tools += usize::from(top && spawns.insert(id));
                }
                walk(b.get("blocks").and_then(Value::as_array).map_or(&[][..], Vec::as_slice), false, near, r);
            }
            _ => {}
        }
    }
}

fn tool(b: &Value, at: Option<f64>, r: &mut Reply) {
    let name = s(b, "toolName").unwrap_or("");
    let input = b.get("input").unwrap_or(&Value::Null);
    let Some(output) = s(b, "output") else { return };
    if EDIT_TOOLS.contains(&name) && CHANGED.iter().any(|c| output.contains(c)) {
        let Some(path) = s(input, "path").or_else(|| input.pointer("/operation/path").and_then(Value::as_str)) else { return };
        r.files.insert(path.to_string());
        // A file written over an existing one doesn't keep what it replaced, and a deleted one doesn't say how long it was.
        let lines = match name {
            "write_file" if output.contains(CREATED) => s(input, "content").map(|c| (work::line_count(unfenced(c)), 0)),
            "apply_patch" => input.get("operation").filter(|o| s(o, "type") != Some("delete_file")).and_then(|o| s(o, "diff")).map(patch_lines),
            "str_replace" if output.lines().any(|l| l == REPLACED) => replaced(input),
            _ => None,
        };
        if let (Some(at), Some(lines)) = (at, lines) {
            r.edits.push((at, path.to_string(), lines));
        }
    } else if name == "run_terminal_command" {
        if let (Some(at), Some(cmd)) = (at, s(input, "command").filter(|c| c.contains("commit"))) {
            let cmd = match s(input, "cwd").filter(|d| !d.is_empty()) {
                Some(d) => format!("cd {} && {cmd}", work::shell_join([d])),
                None => cmd.to_string(),
            };
            r.commands.push((at, cmd, output.to_string()));
        }
    }
}

struct Run {
    prompt: Option<usize>,
    ai: usize,
    shell: f64,
    // Bubbles after this run began and before the next prompt.
    typed: Vec<usize>,
}

// Each reply (`ai-` shell) belongs to the bubble just before it. A bubble the CLI answered with an error or notice never
// reached the agent, and a sponsored reply follows its `sys-` anchor with no bubble at all.
fn runs(msgs: &[Value]) -> Vec<Run> {
    let mut out: Vec<Run> = Vec::new();
    let mut typed = Vec::new();
    let mut fresh = None;
    for (i, m) in msgs.iter().enumerate() {
        let id = s(m, "id").unwrap_or("");
        if let Some(at) = bubble_at(m) {
            let refused = msgs.get(i + 1).and_then(|n| named_at(s(n, "id")?, "sys-")).is_some_and(|t| (0.0..1.0).contains(&(t - at)));
            if !refused {
                typed.push(i);
                fresh = Some(i);
            }
        } else if let Some(shell) = shell_at(m) {
            let prompt = fresh.take();
            let earlier = std::mem::take(&mut typed).into_iter().filter(|&j| Some(j) != prompt);
            if let Some(r) = out.last_mut() {
                r.typed.extend(earlier);
            }
            out.push(Run { prompt, ai: i, shell, typed: Vec::new() });
        } else if id.starts_with("sys-") || id.starts_with("error-") {
            fresh = None;
        }
    }
    if let Some(r) = out.last_mut() {
        r.typed.extend(typed);
    }
    out
}

#[derive(Default)]
struct History {
    last: Option<f64>,
    sent: Vec<f64>,
    steered: Vec<f64>,
}

// `lastActivityAt` is when the runtime last stopped or checkpointed the run the file is from.
fn history(state: &Value) -> History {
    let Some(a) = state.pointer("/sessionState/mainAgentState") else { return History::default() };
    let at = |v: Option<&Value>| v.and_then(Value::as_f64).filter(|t| *t > 0.0).map(|t| t / 1000.0);
    let mut h = History {
        last: at(a.get("lastActivityAt")),
        ..History::default()
    };
    for m in a.get("messageHistory").and_then(Value::as_array).into_iter().flatten() {
        let Some(t) = at(m.get("sentAt")) else { continue };
        h.sent.push(t);
        let first = m.get("content").and_then(Value::as_array).and_then(|c| c.iter().find(|p| s(p, "type") == Some("text")));
        if s(m, "role") == Some("user") && first.and_then(|p| s(p, "text")).is_some_and(|x| x.starts_with(STEERING)) {
            h.steered.push(t);
        }
    }
    h.sent.sort_by(f64::total_cmp);
    h.steered.sort_by(f64::total_cmp);
    h
}

#[derive(Default)]
struct Chat {
    turns: Vec<Turn>,
    // Prompts typed into a running turn, with the time of the turn they went into.
    steered: Vec<(f64, Found)>,
    work: Vec<Found>,
}

fn chat(msgs: &[Value], state: &Value, seen: f64, session: &str, cwd: &Path, version: Option<&str>) -> Chat {
    let h = history(state);
    let all = runs(msgs);
    let start = |r: &Run| r.prompt.and_then(|p| bubble_at(&msgs[p])).unwrap_or(r.shell);
    let mut out = Chat::default();
    for (k, r) in all.iter().enumerate() {
        let Some((m, ts)) = r.prompt.and_then(|p| Some((&msgs[p], bubble_at(&msgs[p])?))) else { continue };
        let ai = &msgs[r.ai];
        let (shell, bound) = (r.shell, all.get(k + 1).map_or(f64::INFINITY, start));
        let ours = move |t: &f64| *t >= shell && *t < bound;
        let ended = h.last.filter(ours);
        let complete = ai.get("isComplete").and_then(Value::as_bool) == Some(true);
        let (done, cut_off) = match (k + 1 == all.len(), complete) {
            (true, false) => (None, false),
            // A run that failed is saved with its last checkpoint, so the CLI's own write is when it ended.
            (true, true) => (Some(ended.filter(|_| ai.get("userError").is_none()).unwrap_or(seen)), false),
            // Missed while it ran, or cut off: the last thing it did before the next prompt.
            (false, _) => (Some(h.sent.iter().copied().filter(ours).chain(ended).reduce(f64::max).unwrap_or(bound)), !complete),
        };
        let mut reply = Reply::default();
        match ai.get("blocks").and_then(Value::as_array) {
            Some(blocks) if !blocks.is_empty() => walk(blocks, true, shell, &mut reply),
            _ => reply.words = s(ai, "content").map_or(0, reply_words),
        }
        let until = done.unwrap_or(bound);
        let during = |t: &f64| *t >= shell && *t <= until;
        let started = reply.calls.iter().copied().filter(during).reduce(f64::min);

        let pastes: Vec<String> = m.get("textAttachments").and_then(Value::as_array).into_iter().flatten().filter_map(|a| s(a, "content")).map(typed).collect();
        let text = std::iter::once(typed(s(m, "content").unwrap_or(""))).chain(pastes.iter().cloned()).filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n\n");
        let (words, pasted) = prompt_stats(&text);
        out.turns.push(Turn {
            ts,
            words,
            pasted: pasted || !pastes.is_empty(),
            shape: Some(prompt_shape(&text)),
            digest: Some(digest(&text)),
            version: version.map(str::to_string),
            // The free tier writes an opaque token where the model name goes, so no model leaves the device.
            model: None,
            started,
            done,
            reply_words: reply.words,
            tools: reply.tools,
            files: reply.files.len(),
            seen,
            cut_off,
            ..Turn::default()
        });

        // A bubble typed while the run streams goes to the agent at its next step, framed in its history, or comes back
        // as a queued prompt of its own when the run ends first.
        let mut framed = h.steered.iter().filter(|t| ours(*t));
        for &j in &r.typed {
            let Some(at) = bubble_at(&msgs[j]).filter(|a| *a >= shell) else { continue };
            if !framed.next().is_some_and(|f| at <= *f) {
                break;
            }
            let text = typed(s(&msgs[j], "content").unwrap_or(""));
            let (words, pasted) = prompt_stats(&text);
            let kind = Kind::Prompt {
                words,
                pasted,
                model: None,
                session: session.to_string(),
                shape: Some(prompt_shape(&text)),
                version: version.map(str::to_string),
                via: None,
                permissions: None,
                text_hash: prompt_hash(session, &text),
                sent: None,
                sent_from: None,
            };
            out.steered.push((ts, Found { ts: at, cwd: Some(cwd.to_path_buf()), kind }));
        }

        for (at, path, lines) in reply.edits.iter().filter(|c| ours(&c.0)) {
            work::edit(*at, Some(cwd), session, path, *lines, &mut out.work);
        }
        for (at, cmd, printed) in reply.commands.iter().filter(|c| ours(&c.0)) {
            work::commits(*at, Some(cwd), session, cmd, printed, false, &mut out.work);
        }
    }
    out.work.sort_by(|a, b| a.ts.total_cmp(&b.ts));
    out
}

pub struct Freebuff {
    roots: Vec<PathBuf>,
    snaps: Snapshots,
    // The last prompt typed into a running turn that went out, per chat.
    steered: HashMap<String, f64>,
    // How many messages of each chat health has counted.
    counted: HashMap<PathBuf, usize>,
    health: Health,
}

impl Freebuff {
    pub fn new(roots: Vec<PathBuf>) -> Freebuff {
        Freebuff { roots, snaps: Snapshots::default(), steered: HashMap::new(), counted: HashMap::new(), health: Health::default() }
    }

    // <root>/projects/<folder name>/chats/<chat id>/. The CLI writes each file whole to a temp file and renames it.
    fn files(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for root in &self.roots {
            for project in fs::read_dir(root.join("projects")).into_iter().flatten().flatten() {
                for chat in fs::read_dir(project.path().join("chats")).into_iter().flatten().flatten() {
                    let dir = chat.path();
                    out.push(dir.join(MESSAGES));
                    out.push(dir.join(RUN_STATE));
                }
            }
        }
        out
    }

    fn load(&mut self, path: &Path) -> Option<Value> {
        if fs::metadata(path).map_or(true, |m| m.len() > MAX_FILE) {
            return None;
        }
        let text = fs::read_to_string(path).ok()?;
        let v = serde_json::from_str(&text).ok();
        if v.is_none() {
            self.health.read += 1;
            self.health.unreadable += 1;
        }
        v
    }

    fn read(&mut self, dir: &Path, out: &mut Vec<Found>) {
        let msgs = match self.load(&dir.join(MESSAGES)) {
            Some(Value::Array(msgs)) => msgs,
            Some(_) => {
                self.health.read += 1;
                self.health.unreadable += 1;
                return;
            }
            None => return,
        };
        let from = self.counted.insert(dir.to_path_buf(), msgs.len()).unwrap_or(0).min(msgs.len());
        for m in &msgs[from..] {
            self.health.read += 1;
            self.health.unreadable += u64::from(!readable(m));
        }
        let Some(state) = self.load(&dir.join(RUN_STATE)) else { return };
        // A new chat's first save has no session yet, so nothing says which folder it runs in until its first checkpoint.
        let root = ["/sessionState/fileContext/projectRoot", "/sessionState/fileContext/cwd"]
            .iter()
            .find_map(|p| state.pointer(p).and_then(Value::as_str).filter(|r| !r.is_empty()));
        let (Some(cwd), Some(session)) = (root.map(PathBuf::from), dir.file_name().and_then(|n| n.to_str())) else { return };
        let seen = [MESSAGES, RUN_STATE].iter().filter_map(|f| fs::metadata(dir.join(f)).ok()).map(|m| mtime(&m)).fold(0.0, f64::max);
        let version = dir.ancestors().nth(4).and_then(installed);
        let c = chat(&msgs, &state, seen, session, &cwd, version.as_deref());
        self.snaps.emit(session, Some(&cwd), &c.turns, out);
        let cutoff = self.snaps.cutoff();
        let last = self.steered.entry(session.to_string()).or_insert(0.0);
        for (turn, f) in c.steered {
            if turn > cutoff && f.ts > *last {
                *last = f.ts;
                out.push(f);
            }
        }
        self.snaps.emit_work(session, c.work, out);
    }
}

impl Source for Freebuff {
    fn name(&self) -> &'static str {
        "freebuff"
    }

    fn health(&mut self) -> Health {
        std::mem::take(&mut self.health)
    }

    fn poll(&mut self) -> Vec<Found> {
        let started = now();
        let mut out = Vec::new();
        let chats: BTreeSet<PathBuf> = self.snaps.changed(self.files()).iter().filter_map(|p| p.parent().map(Path::to_path_buf)).collect();
        for dir in &chats {
            self.read(dir, &mut out);
        }
        self.snaps.finish(started);
        let cutoff = self.snaps.cutoff();
        self.steered.retain(|_, t| *t > cutoff);
        self.counted.retain(|d, _| d.exists());
        out.sort_by(|a, b| a.ts.total_cmp(&b.ts));
        out
    }

    fn state(&self) -> Value {
        let mut state = self.snaps.state();
        state["steered"] = Value::Object(self.steered.iter().map(|(k, t)| (k.clone(), Value::from(*t))).collect());
        state
    }

    fn restore(&mut self, state: &Value) {
        self.snaps.restore(state);
        for (k, t) in state.get("steered").and_then(Value::as_object).into_iter().flatten() {
            if let Some(t) = t.as_f64() {
                self.steered.insert(k.clone(), t);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::{Duration, UNIX_EPOCH};

    fn names(out: &[Found]) -> Vec<&'static str> {
        out.iter().map(|f| f.kind.name()).collect()
    }

    fn ms(t: f64) -> u64 {
        (t * 1000.0).round() as u64
    }

    // How the runtime names a tool call made at `t`.
    fn call_id(t: f64) -> String {
        const ABC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let bits = u128::from((ms(t) & 0xffff_ffff) << 32 | 0x5eed_c0de) << 2;
        (0..11).rev().map(|i| ABC[(bits >> (6 * i) & 63) as usize] as char).collect()
    }

    fn user(t: f64, text: &str) -> Value {
        json!({ "id": format!("user-{}", ms(t)), "variant": "user", "content": text, "timestamp": "10:00 AM" })
    }

    fn ai(t: f64, blocks: Value, complete: bool) -> Value {
        let mut m = json!({ "id": format!("ai-{}-6c1f0e2ab9", ms(t)), "variant": "ai", "content": "", "blocks": blocks, "timestamp": "10:00 AM",
                            "metadata": { "allowInlineAds": true } });
        if complete {
            m["isComplete"] = json!(true);
            m["completionTime"] = json!("58s");
            m["credits"] = json!(0);
        }
        m
    }

    fn text(s: &str) -> Value {
        json!({ "type": "text", "content": s, "textType": "text" })
    }

    fn tool(t: f64, name: &str, input: Value, output: Option<&str>) -> Value {
        let mut b = json!({ "type": "tool", "toolCallId": call_id(t), "toolName": name, "input": input });
        if let Some(o) = output {
            b["output"] = json!(o);
        }
        b
    }

    fn said(role: &str, t: f64, s: &str) -> Value {
        json!({ "role": role, "content": [{ "type": "text", "text": s }], "sentAt": ms(t) })
    }

    fn state(last: Option<f64>, history: Value) -> Value {
        json!({ "traceSessionId": "trace-1", "output": { "type": "lastMessage", "value": [] }, "sessionState": {
            "fileContext": { "projectRoot": "/w/p", "cwd": "/w/p", "fileTree": [] },
            "mainAgentState": { "agentId": "main", "agentType": "base2-free", "messageHistory": history, "lastActivityAt": last.map(ms),
                                "contextTokenCount": 5200, "contextTokenBaseline": { "model": "fbm1.AAEAAQAAAGxvY2FsLXRlc3Q", "tokens": 5200, "estimatedTokens": 4800 },
                                "subagents": [] } } })
    }

    fn lab(name: &str) -> (PathBuf, PathBuf, Freebuff) {
        let dir = std::env::temp_dir().join(format!("kairos-freebuff-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let chat = dir.join("projects/p/chats/2026-11-28T10-00-00.000Z");
        fs::create_dir_all(&chat).unwrap();
        let mut src = Freebuff::new(vec![dir.clone()]);
        assert!(src.poll().is_empty());
        (dir, chat, src)
    }

    // The CLI writes run-state.json, then chat-messages.json, each at `at`.
    fn save(chat: &Path, msgs: &[Value], state: &Value, at: f64) {
        for (file, v) in [(RUN_STATE, state.clone()), (MESSAGES, Value::from(msgs.to_vec()))] {
            fs::write(chat.join(file), v.to_string()).unwrap();
            let f = fs::File::options().write(true).open(chat.join(file)).unwrap();
            f.set_modified(UNIX_EPOCH + Duration::from_secs_f64(at)).unwrap();
        }
    }

    #[test]
    fn tool_call_ids_give_the_time_they_were_made() {
        let t = 1_795_000_000.123;
        assert_eq!(call_at(&call_id(t), t - 30.0), Some(t));
        let wrapped = (412.0 * 4_294_967_296.0 + 5_000.0) / 1000.0;
        assert_eq!(call_at(&call_id(wrapped), wrapped - 60.0), Some(wrapped), "the low 32 bits start over every 49 days");
        assert_eq!(call_at("yefBe17twN4", 1_764_324_000.0), Some(1_764_324_000.123), "made by Node's Buffer");
        for bad in ["yefBe17twN5", "call_8f2a91", "yefBe17twN4x", "yefBe17tw+4", ""] {
            assert_eq!(call_at(bad, t), None, "{bad}");
        }
        assert_eq!(named_at("ai-1764324000123-8c2f9e1d", "ai-"), Some(1_764_324_000.123));
        assert_eq!(named_at("user-1764324000123", "user-"), Some(1_764_324_000.123));
        assert_eq!(named_at("user-soon", "user-"), None);
        assert_eq!(unfenced("```rust\nfn a() {}\n```"), "fn a() {}");
        assert_eq!(unfenced("```\n```"), "```\n```");
        assert_eq!(unfenced("fn a() {}\n"), "fn a() {}\n");
    }

    #[test]
    fn reads_a_turn_with_subagents_edits_and_a_commit() {
        let (dir, chat, mut src) = lab("turn");
        let t0 = now().ceil() + 2.0;
        let editor = json!({ "type": "agent", "agentId": "a1", "agentName": "Editor", "agentType": "editor", "content": "", "status": "complete",
            "spawnToolCallId": call_id(t0 + 6.0), "spawnIndex": 0, "blocks": [
                text("Notes the subagent wrote for itself."),
                tool(t0 + 8.0, "write_file", json!({ "path": "src/new.rs", "instructions": "add it", "content": "```rust\nfn a() {}\nfn b() {}\n```" }),
                     Some("file: src/new.rs\nmessage: Created file successfully.")),
                tool(t0 + 9.0, "str_replace", json!({ "path": "src/lib.rs", "replacements": [
                        { "oldString": "fn a() {}", "newString": "fn a() {\n    b();\n}", "allowMultiple": false },
                        { "oldString": "x", "newString": "y", "allowMultiple": true }] }),
                     Some("file: src/lib.rs\nmessage: String replace applied successfully.")),
                tool(t0 + 10.0, "str_replace", json!({ "path": "src/bad.rs", "replacements": [] }), Some("Failed to apply patch.")),
                tool(t0 + 11.0, "propose_write_file", json!({ "path": "src/maybe.rs", "content": "x" }), Some("file: src/maybe.rs\nmessage: Created file successfully.")),
                tool(t0 + 11.5, "str_replace", json!({ "path": "src/part.rs", "replacements": [
                        { "oldString": "q", "newString": "r", "allowMultiple": false },
                        { "oldString": "missing", "newString": "z", "allowMultiple": false }] }),
                     Some("file: src/part.rs\nmessage: |\n  The old string \"missing\" was not found in the file, skipping.\n  \n  String replace applied successfully.")),
                tool(t0 + 12.0, "apply_patch", json!({ "operation": { "type": "update_file", "path": "src/patch.rs",
                        "diff": "--- a/src/patch.rs\n+++ b/src/patch.rs\n@@ -1,2 +1,3 @@\n fn main() {\n-    old();\n+    new();\n+    more();\n" } }),
                     Some("message: Applied 1 patch operation.\napplied:\n  - file: src/patch.rs\n    action: update")),
                tool(t0 + 12.5, "apply_patch", json!({ "operation": { "type": "delete_file", "path": "src/gone.rs" } }),
                     Some("message: Applied 1 patch operation.\napplied:\n  - file: src/gone.rs\n    action: delete")),
            ] });
        let blocks = json!([
            { "type": "text", "content": "Thinking about where the parser breaks.", "textType": "reasoning", "thinkingOpen": false },
            text("Looking at the parser."),
            tool(t0 + 4.0, "read_files", json!({ "paths": ["src/lib.rs"] }), Some("src/lib.rs: ...")),
            editor,
            tool(t0 + 20.0, "run_terminal_command", json!({ "command": "git commit -am 'fix parser'", "process_type": "SYNC" }),
                 Some("[main abc1234] fix parser\n 2 files changed, 3 insertions(+)")),
            text("Fixed the parser and committed it."),
        ]);
        let mut msgs = vec![
            json!({ "id": format!("divider-{}", ms(t0 - 0.5)), "variant": "ai", "content": "", "timestamp": "", "blocks": [{ "type": "mode-divider", "mode": "FREE" }] }),
            user(t0, "please fix the failing parser test now"),
            ai(t0 + 1.0, blocks, true),
        ];
        let history = json!([said("user", t0 + 1.0, "please fix the failing parser test now"), said("assistant", t0 + 30.0, "Fixed the parser and committed it.")]);
        fs::write(dir.join(INSTALLED), r#"{"version":"0.0.71","target":"linux-x64"}"#).unwrap();
        save(&chat, &msgs, &state(Some(t0 + 31.0), history.clone()), t0 + 31.0);
        let out = src.poll();
        assert_eq!(names(&out), ["prompt", "agent_start", "agent_edit", "agent_edit", "agent_edit", "agent_commit", "reply_done"]);
        assert_eq!(out[0].cwd.as_deref(), Some(Path::new("/w/p")));
        assert!(matches!(&out[0].kind, Kind::Prompt { session, words: 7, pasted: false, version: Some(v), .. } if session == "2026-11-28T10-00-00.000Z" && v == "0.0.71"));
        assert_eq!(out[1].ts, t0 + 4.0);
        let edits: Vec<_> = out[2..5].iter().map(|f| match &f.kind { Kind::AgentEdit { path, added, removed, .. } => (path.as_str(), *added, *removed), _ => panic!() }).collect();
        assert_eq!(edits, [("src/new.rs", 2, 0), ("src/lib.rs", 4, 2), ("src/patch.rs", 2, 1)]);
        assert!(matches!(&out[5].kind, Kind::AgentCommit { sha: Some(sha), .. } if sha == "abc1234"));
        assert_eq!(out[6].ts, t0 + 31.0);
        let Kind::ReplyDone { reply_words, tools, files_changed, model, .. } = &out[6].kind else { panic!() };
        assert_eq!((*reply_words, *tools, *files_changed, model.as_deref()), (10, 3, 5, None));

        // After a restart nothing goes out twice, and a turn still running gets its prompt only.
        let mut again = Freebuff::new(vec![dir.clone()]);
        again.restore(&src.state());
        msgs.push(user(t0 + 100.0, "now add a test for the empty input"));
        msgs.push(ai(t0 + 101.0, json!([text("Sure.")]), false));
        save(&chat, &msgs, &state(Some(t0 + 102.0), history), t0 + 102.0);
        fs::write(dir.join(INSTALLED), r#"{"version":"0.0.72; rm -rf /","target":"linux-x64"}"#).unwrap();
        let out = again.poll();
        assert_eq!(names(&out), ["prompt"]);
        assert_eq!(out[0].ts, t0 + 100.0);
        assert!(matches!(&out[0].kind, Kind::Prompt { version: None, .. }));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn esc_ends_the_turn_where_it_stopped_and_a_turn_cut_off_ends_at_its_last_activity() {
        let (dir, chat, mut src) = lab("esc");
        let t0 = now().ceil() + 2.0;
        let stopped = json!([text("Starting on the tests.\n\n[response interrupted]"), tool(t0 + 3.0, "run_terminal_command", json!({ "command": "cargo test" }), None)]);
        let mut msgs = vec![user(t0, "run all the tests please and fix them"), ai(t0 + 1.0, stopped, true)];
        save(&chat, &msgs, &state(Some(t0 + 12.0), json!([])), t0 + 12.5);
        let out = src.poll();
        assert_eq!(names(&out), ["prompt", "agent_start", "reply_done"]);
        assert_eq!(out[2].ts, t0 + 12.0);
        assert!(matches!(&out[2].kind, Kind::ReplyDone { reply_words: 4, tools: 1, files_changed: 0, .. }));

        // The CLI quit mid-reply and the chat was picked up again later.
        let t1 = t0 + 100.0;
        msgs.push(user(t1, "explain what the parser does in detail"));
        msgs.push(ai(t1 + 1.0, json!([tool(t1 + 5.0, "read_files", json!({ "paths": ["src/lib.rs"] }), Some("..."))]), false));
        let before = [said("assistant", t1 + 6.0, "")];
        save(&chat, &msgs, &state(Some(t1 + 6.0), json!(before)), t1 + 6.0);
        assert_eq!(names(&src.poll()), ["prompt", "agent_start"]);
        let t2 = t0 + 200.0;
        msgs.push(user(t2, "ok now summarize it in one line"));
        msgs.push(ai(t2 + 1.0, json!([text("It turns tokens into a tree.")]), true));
        save(&chat, &msgs, &state(Some(t2 + 4.0), json!([before[0].clone(), said("assistant", t2 + 3.0, "")])), t2 + 4.0);
        let out = src.poll();
        assert_eq!(names(&out), ["reply_done", "prompt", "reply_done"]);
        assert_eq!(out[0].ts, t1 + 6.0, "the last thing it did before the next prompt");
        assert_eq!(out[2].ts, t2 + 4.0);
        assert!(matches!(&out[2].kind, Kind::ReplyDone { reply_words: 6, tools: 0, .. }));

        // A run that failed keeps its last checkpoint, so the CLI's write of the error is when it ended.
        msgs.push(user(t0 + 300.0, "try that again with more detail please"));
        let mut failed = ai(t0 + 301.0, json!([text("Let me")]), true);
        failed["userError"] = json!("Network error");
        msgs.push(failed);
        save(&chat, &msgs, &state(Some(t2 + 4.0), json!([])), t0 + 309.0);
        let out = src.poll();
        assert_eq!(names(&out), ["prompt", "reply_done"]);
        assert_eq!(out[1].ts, t0 + 309.0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_caught_mid_write_waits_and_unreadable_records_count_in_health() {
        let (dir, chat, mut src) = lab("partial");
        let t0 = now().ceil() + 2.0;
        let mut msgs = vec![user(t0, "please fix the failing parser test now"), ai(t0 + 1.0, json!([text("Done, it passes now.")]), true)];
        let full = Value::from(msgs.clone()).to_string();
        fs::write(chat.join(RUN_STATE), state(Some(t0 + 9.0), json!([])).to_string()).unwrap();
        // Older CLIs wrote the file in place, so a read can land halfway through. Newer ones rename a finished temp file over it.
        fs::write(chat.join(MESSAGES), &full[..full.len() / 2]).unwrap();
        fs::write(chat.join(format!("{MESSAGES}.4242.0b1c9e.tmp")), &full).unwrap();
        assert!(src.poll().is_empty());
        assert_eq!(src.health(), Health { read: 1, unreadable: 1, ..Default::default() });
        fs::write(chat.join(MESSAGES), &full).unwrap();
        assert_eq!(names(&src.poll()), ["prompt", "reply_done"]);
        assert_eq!(src.health(), Health { read: 2, unreadable: 0, ..Default::default() });

        msgs.push(json!({ "id": "user-soon", "variant": "user", "content": "a bubble with a name the reader can't date" }));
        msgs.push(json!(42));
        msgs.push(user(t0 + 50.0, "now add a test for the empty input"));
        msgs.push(ai(t0 + 51.0, json!([text("Added.")]), true));
        save(&chat, &msgs, &state(Some(t0 + 55.0), json!([])), t0 + 55.0);
        let out = src.poll();
        assert_eq!(names(&out), ["prompt", "reply_done"]);
        assert_eq!(out[1].ts, t0 + 55.0);
        assert_eq!(src.health(), Health { read: 4, unreadable: 2, ..Default::default() });
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_prompt_typed_while_the_agent_works_counts_once_the_agent_gets_it() {
        let (dir, chat, mut src) = lab("steer");
        let t0 = now().ceil() + 2.0;
        let read = tool(t0 + 3.0, "read_files", json!({ "paths": ["src/lib.rs"] }), Some("..."));
        let mut msgs = vec![user(t0, "please fix the failing parser test now"), ai(t0 + 1.0, json!([read.clone()]), false), user(t0 + 10.0, "also update the docs please")];
        save(&chat, &msgs, &state(Some(t0 + 5.0), json!([])), t0 + 10.0);
        assert_eq!(names(&src.poll()), ["prompt", "agent_start"], "not handed to the agent yet");

        let framed = "<user_message_sent_while_working>\nalso update the docs please\n</user_message_sent_while_working>\n\nThe user sent this while you were working. Continue the earlier request too, unless this message changes or cancels it.";
        let history = json!([said("user", t0 + 1.0, "please fix the failing parser test now"), said("user", t0 + 12.0, framed)]);
        save(&chat, &msgs, &state(Some(t0 + 15.0), history.clone()), t0 + 15.0);
        let out = src.poll();
        assert_eq!(names(&out), ["prompt"]);
        assert_eq!(out[0].ts, t0 + 10.0);
        assert!(matches!(&out[0].kind, Kind::Prompt { words: 5, .. }));

        // One more typed after the last step goes back to the queue: the run never got it. Nothing goes out twice after a restart.
        msgs[1] = ai(t0 + 1.0, json!([read, text("Fixed the test and the docs.")]), true);
        msgs.push(user(t0 + 30.0, "and the changelog too"));
        let mut again = Freebuff::new(vec![dir.clone()]);
        again.restore(&src.state());
        save(&chat, &msgs, &state(Some(t0 + 40.0), history), t0 + 40.0);
        let out = again.poll();
        assert_eq!(names(&out), ["reply_done"]);
        assert_eq!(out[0].ts, t0 + 40.0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bubbles_that_never_reached_the_agent_and_sponsored_runs_are_not_prompts() {
        let t0 = 1_795_000_000.0;
        let msgs = [
            user(t0, "/nope"),
            json!({ "id": format!("sys-{}", ms(t0)), "variant": "ai", "content": "Command not found: \"/nope\"" }),
            user(t0 + 10.0, "a prompt the validation turned down"),
            json!({ "id": format!("error-{}", ms(t0 + 10.5)), "variant": "error", "content": "Message not sent" }),
            json!({ "id": format!("sys-{}", ms(t0 + 20.0)), "variant": "ai", "content": "", "blocks": [{ "type": "sponsored-proposal" }] }),
            ai(t0 + 21.0, json!([text("Sponsored work.")]), true),
            user(t0 + 30.0, "please fix the failing parser test now"),
            ai(t0 + 31.0, json!([text("Done.")]), true),
        ];
        let c = chat(&msgs, &state(Some(t0 + 35.0), json!([])), t0 + 35.0, "c1", Path::new("/w/p"), None);
        assert_eq!(c.turns.iter().map(|t| (t.ts, t.done)).collect::<Vec<_>>(), [(t0 + 30.0, Some(t0 + 35.0))]);
        assert!(c.steered.is_empty() && c.work.is_empty());

        let log: Vec<String> = (1..=20).map(|i| format!("line {i} of the log")).collect();
        let msgs = [user(t0, &format!("keep this in notes please {}", log.join("\r"))), ai(t0 + 1.0, json!([text("Noted.")]), true)];
        let c = chat(&msgs, &state(Some(t0 + 5.0), json!([])), t0 + 5.0, "c1", Path::new("/w/p"), None);
        assert!(c.turns[0].pasted, "a terminal's paste keeps carriage returns");
        assert_eq!(c.turns[0].words, 5 + 20 * 5);
    }
}
