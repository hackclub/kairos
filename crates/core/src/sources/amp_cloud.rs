//! Prompts to Amp threads that run on Amp's machines, sent from ampcode.com or an Amp app. They leave nothing on this
//! computer, so kairosd reads them with Amp's own CLI (`amp threads list` and `amp threads export`). The text is counted
//! and dropped here.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{words, Found};
use crate::credit::TURN_MAX_SECS;
use crate::event::{App, Kind, SentFrom};
use crate::project::normalize_remote;
use crate::secret::prompt_hash;
use crate::{prompt_shape, prompt_stats};

/// Older than what other readers send (see the server's `REWIND_SECS`).
const OLDEST_SECS: f64 = 14.0 * 86_400.0;
// A reply from longer before the prompt isn't what the person read to write it.
const REPLY_SECS: f64 = 2.0 * 3600.0;

/// A thread as `amp threads list --json` gives it.
#[derive(Debug, Clone, PartialEq)]
pub struct Listed {
    pub id: String,
    /// When someone last sent it a message.
    pub updated: f64,
}

/// `None` when it isn't the list this was written for.
pub fn listed(v: &Value) -> Option<Vec<Listed>> {
    v.as_array()?.iter().map(|t| Some(Listed { id: t.get("id")?.as_str()?.to_string(), updated: time(t.get("updated")?)? })).collect()
}

/// The times of the last prompt and the last reply already taken from a thread.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Taken {
    pub prompt: f64,
    pub reply: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Thread {
    /// It runs on somebody's computer, where Kairos's plugin sees it.
    Local,
    Cloud {
        /// The same name a clone of the repo gets here. None for a thread without one.
        project: Option<String>,
        found: Vec<Found>,
        taken: Taken,
        /// The agent still works on a prompt, which is taken once its turn is over.
        running: bool,
    },
}

fn time(v: &Value) -> Option<f64> {
    Some(chrono::DateTime::parse_from_rfc3339(v.as_str()?).ok()?.timestamp_millis() as f64 / 1000.0)
}

// A message from ampcode.com names the person who sent it. One from a terminal or a script doesn't, and neither does a
// thread's first one, wherever it's from. Automations, other threads and plugins have marks of their own, so a mark
// this doesn't know leaves the message out.
fn typed(meta: &Map<String, Value>, owner: &str) -> bool {
    let known = |k: &str, v: &Value| matches!(k, "fromUserID" | "sentAt") || matches!(v, Value::Null | Value::Bool(false));
    meta.get("fromUserID").and_then(Value::as_str) == Some(owner) && meta.iter().all(|(k, v)| known(k, v))
}

fn text(message: &Value) -> String {
    let blocks = message.get("content").and_then(Value::as_array).into_iter().flatten();
    blocks.filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n")
}

struct Sent {
    ts: f64,
    typed: bool,
    text: String,
    // Places in `replies`: the reply it answers, and the one that ended its turn.
    before: Option<usize>,
    after: Option<usize>,
}

#[derive(Default)]
struct Reply {
    ts: f64,
    words: usize,
    tools: usize,
    model: Option<String>,
}

impl Reply {
    fn add(&mut self, m: &Value) {
        let blocks = || m.get("content").and_then(Value::as_array).into_iter().flatten();
        let ended = blocks().filter_map(|b| b.get("finalTime").and_then(Value::as_f64)).fold(0.0, f64::max) / 1000.0;
        self.ts = self.ts.max(ended).max(m.get("createdAt").and_then(time).unwrap_or(0.0));
        self.words += words(&text(m));
        self.tools += blocks().filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use")).count();
        self.model = m.pointer("/usage/model").and_then(Value::as_str).map(str::to_string).or(self.model.take());
    }

    fn found(&self, session: &str) -> Found {
        let kind = Kind::ReplyDone { session: session.into(), reply_words: self.words, tools: self.tools, files_changed: 0, model: self.model.clone() };
        Found { ts: self.ts, cwd: None, kind }
    }
}

/// What `amp threads export` says the person sent to a thread after `taken`, each prompt with the reply before it and the
/// one that ended its turn. `None` when it isn't the export this was written for.
pub fn thread(v: &Value, taken: Taken, now: f64) -> Option<Thread> {
    let session = v.get("id")?.as_str()?;
    let owner = v.get("creatorUserID")?.as_str().filter(|o| !o.is_empty())?;
    let messages = v.get("messages")?.as_array()?;
    if v.pointer("/meta/executorType")?.as_str()? != "sandbox" {
        return Some(Thread::Local);
    }
    let mut sent: Vec<Sent> = Vec::new();
    let mut replies: Vec<Reply> = Vec::new();
    let mut open = Reply::default();
    // Prompts whose turn isn't over, and the reply right before the next one.
    let (mut waiting, mut before) = (0, None);
    for m in messages {
        match m.get("role").and_then(Value::as_str) {
            Some("user") => {
                let tool = |b: &Value| b.get("type").and_then(Value::as_str) == Some("tool_result");
                if m.get("content").and_then(Value::as_array).is_some_and(|c| c.iter().any(tool)) {
                    continue;
                }
                let meta = m.get("meta").and_then(Value::as_object);
                let Some(ts) = meta.and_then(|m| m.get("sentAt")).and_then(Value::as_f64) else { continue };
                sent.push(Sent { ts: ts / 1000.0, typed: meta.is_some_and(|m| typed(m, owner)), text: text(m), before, after: None });
                before = None;
            }
            Some("assistant") => {
                open.add(m);
                let ended = m.pointer("/state/type").and_then(Value::as_str) == Some("complete")
                    && m.pointer("/state/stopReason").and_then(Value::as_str) == Some("end_turn");
                if ended {
                    for s in &mut sent[waiting..] {
                        s.after = Some(replies.len());
                    }
                    (waiting, before) = (sent.len(), Some(replies.len()));
                    replies.push(std::mem::take(&mut open));
                }
            }
            _ => {}
        }
    }
    let state = |k: &str| v.pointer("/meta/lastKnownAgentState").and_then(|s| s.get(k));
    let over = matches!(state("state").and_then(Value::as_str), Some("idle" | "error"));
    let mut out = Thread::Cloud { project: project(v), found: Vec::new(), taken, running: false };
    let Thread::Cloud { found, taken, running, .. } = &mut out else { unreachable!() };
    for (i, s) in sent.iter().enumerate().filter(|(_, s)| s.typed) {
        if s.ts <= taken.prompt || now - s.ts > OLDEST_SECS {
            continue;
        }
        if s.ts > now || (s.after.is_none() && !over && now - s.ts < TURN_MAX_SECS) {
            *running = true;
            break;
        }
        if let Some(r) = s.before.map(|b| &replies[b]).filter(|r| r.ts > taken.reply && r.ts < s.ts && s.ts - r.ts <= REPLY_SECS) {
            found.push(r.found(session));
            taken.reply = r.ts;
        }
        let (words, pasted) = prompt_stats(&s.text);
        found.push(Found {
            ts: s.ts,
            cwd: None,
            kind: Kind::Prompt {
                words,
                pasted,
                model: None,
                session: session.to_string(),
                shape: Some(prompt_shape(&s.text)),
                version: None,
                // From Amp's app on this computer it's typing there, when that window had input right before.
                via: Some(App::AmpApp),
                permissions: None,
                text_hash: prompt_hash(session, &s.text),
                sent: None,
                sent_from: Some(SentFrom::Other),
            },
        });
        taken.prompt = s.ts;
        // A turn that broke off has no reply to end it, and left open it would look like the agent works on.
        let broke = || {
            let at = open.ts.max(state("updatedAt").and_then(time).unwrap_or(0.0)).max(s.ts + 0.001);
            Reply { ts: at, words: open.words, tools: open.tools, model: open.model.clone() }
        };
        let last = i + 1 == sent.len();
        let done = s.after.map(|a| replies[a].found(session)).or_else(|| last.then(|| broke().found(session)));
        if let Some(done) = done.filter(|d| d.ts > taken.reply && d.ts > s.ts) {
            taken.reply = done.ts;
            found.push(done);
        }
    }
    found.sort_by(|a, b| a.ts.total_cmp(&b.ts));
    Some(out)
}

fn project(v: &Value) -> Option<String> {
    normalize_remote(v.pointer("/env/initial/trees/0/repository/url")?.as_str()?)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const T: &str = "T-01a2a5b0-043f-702f-8342-85dcf0bb1ea6";
    const ME: &str = "user_01ME";

    fn ms(ts: f64) -> i64 {
        (ts * 1000.0) as i64
    }

    fn iso(ts: f64) -> String {
        chrono::DateTime::from_timestamp_millis(ms(ts)).unwrap().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    fn user(ts: f64, text: &str, marks: Value) -> Value {
        let mut meta = json!({ "sentAt": ms(ts) });
        meta.as_object_mut().unwrap().extend(marks.as_object().unwrap().clone());
        json!({ "role": "user", "meta": meta, "readAt": null, "content": [{ "text": text, "type": "text" }], "createdAt": iso(ts), "messageId": 1, "protocolMessageID": "M-1", "protocolMessageVersion": 0 })
    }

    fn me(ts: f64, text: &str) -> Value {
        user(ts, text, json!({ "fromUserID": ME }))
    }

    fn says(ts: f64, text: &str, stop: &str) -> Value {
        json!({ "role": "assistant", "state": { "type": "complete", "stopReason": stop }, "usage": { "model": "claude-opus-5-5", "timestamp": iso(ts) }, "createdAt": iso(ts - 0.5),
            "content": [{ "text": text, "type": "text", "startTime": ms(ts - 0.1), "finalTime": ms(ts), "blockState": "complete" }] })
    }

    // The fields of a real export (2026-12-24, a thread from ampcode.com) that matter here.
    fn export(state: &str, messages: Vec<Value>) -> Value {
        json!({
            "v": 9, "id": T, "creatorUserID": ME, "title": "x", "messages": messages,
            "env": { "initial": { "trees": [{ "uri": "file:///home/user/game", "repository": { "ref": "main", "sha": "a", "url": "https://github.com/ada/game", "type": "git" }, "displayName": "game" }], "platform": { "os": "linux", "client": "CLI Execute Mode", "clientType": "cli" } } },
            "meta": { "executorType": "sandbox", "createdOnServer": false, "lastKnownAgentState": { "state": state, "updatedAt": iso(5000.0) } },
        })
    }

    fn cloud(v: &Value, taken: Taken, now: f64) -> (Vec<String>, Taken, bool) {
        let Some(Thread::Cloud { found, taken, running, .. }) = thread(v, taken, now) else { panic!("not a cloud thread") };
        let show = |f: &Found| match &f.kind {
            Kind::Prompt { words, .. } => format!("{} prompt {words}", f.ts),
            Kind::ReplyDone { reply_words, tools, .. } => format!("{} reply {reply_words} {tools}", f.ts),
            k => panic!("{k:?}"),
        };
        (found.iter().map(show).collect(), taken, running)
    }

    #[test]
    fn a_follow_up_from_the_web_counts_with_the_replies_around_it() {
        let v = export("idle", vec![user(1000.0, "make me a small game", json!({})), says(1100.5, "I made you a game", "end_turn"), me(1200.25, "add a score to it please"), says(1300.0, "", "tool_use"), says(1301.0, "Done", "end_turn")]);
        let (found, taken, running) = cloud(&v, Taken::default(), 2000.0);
        assert_eq!(found, ["1100.5 reply 5 0", "1200.25 prompt 6", "1301 reply 1 0"], "the first prompt has no mark of who sent it");
        assert_eq!((taken, running), (Taken { prompt: 1200.25, reply: 1301.0 }, false));
        assert!(cloud(&v, taken, 2000.0).0.is_empty(), "read again");
        assert!(cloud(&v, Taken { prompt: 1500.0, reply: 0.0 }, 2000.0).0.is_empty(), "from before Kairos looked");
        assert!(cloud(&v, Taken::default(), 1200.0 + 15.0 * 86_400.0).0.is_empty(), "too old to send");

        let Some(Thread::Cloud { project, found, .. }) = thread(&v, Taken::default(), 2000.0) else { panic!() };
        assert_eq!(project.as_deref(), Some("ada/game"));
        let Kind::Prompt { session, via, sent_from, .. } = &found[1].kind else { panic!() };
        assert_eq!((session.as_str(), *via, *sent_from), (T, Some(App::AmpApp), Some(SentFrom::Other)));
        assert!(!format!("{found:?}").contains("score"), "{found:?}");
    }

    #[test]
    fn only_what_the_owner_sent_themselves_counts() {
        let marks = [
            json!({}),
            json!({ "fromExecutorClient": true }),
            json!({ "fromUserID": "user_01SOMEONE" }),
            json!({ "fromUserID": ME, "fromAutomation": { "id": "a" } }),
            json!({ "fromUserID": ME, "fromExecutorThreadID": "T-2" }),
            json!({ "fromUserID": ME, "generatedByPlugin": true }),
            json!({ "fromUserID": ME, "changesWorkflow": "ship" }),
            json!({ "fromUserID": ME, "somethingNew": "x" }),
        ];
        for m in marks {
            let v = export("idle", vec![user(1000.0, "go on with the next one", m.clone()), says(1010.0, "ok", "end_turn")]);
            assert!(cloud(&v, Taken::default(), 2000.0).0.is_empty(), "{m}");
        }
        let v = export("idle", vec![user(1000.0, "go on with the next one", json!({ "fromUserID": ME, "fromAutomation": null, "generatedByPlugin": false })), says(1010.0, "ok", "end_turn")]);
        assert_eq!(cloud(&v, Taken::default(), 2000.0).0, ["1000 prompt 6", "1010 reply 1 0"]);
    }

    #[test]
    fn a_prompt_waits_for_its_turn_to_end() {
        let first = [user(900.0, "make a game", json!({})), says(950.0, "made it", "end_turn")];
        let run = |state: &str, more: Vec<Value>| export(state, first.iter().cloned().chain(more).collect());
        let v = run("working", vec![me(1000.0, "now add a score"), says(1005.0, "Let me look", "tool_use")]);
        assert_eq!(cloud(&v, Taken::default(), 1060.0), (Vec::new(), Taken::default(), true));
        // Sent while the agent worked: one turn, one reply.
        let v = run("idle", vec![me(1000.0, "now add a score"), says(1005.0, "Let me look", "tool_use"), me(1030.0, "and a high score"), says(1040.0, "Both are in", "end_turn")]);
        assert_eq!(cloud(&v, Taken::default(), 1060.0).0, ["950 reply 2 0", "1000 prompt 4", "1030 prompt 4", "1040 reply 6 0"]);
        // It broke off, so the turn is over when the agent stopped.
        let v = run("error", vec![me(1000.0, "now add a score")]);
        assert_eq!(cloud(&v, Taken::default(), 6000.0).0, ["950 reply 2 0", "1000 prompt 4", "5000 reply 0 0"]);
        // Nothing says it is over, but no turn takes this long.
        let v = run("working", vec![me(1000.0, "now add a score")]);
        assert_eq!(cloud(&v, Taken::default(), 1000.0 + TURN_MAX_SECS).0.len(), 3);
    }

    #[test]
    fn a_thread_on_a_computer_is_left_to_the_plugin_and_other_shapes_are_none() {
        let mut v = export("idle", vec![me(1000.0, "hello there")]);
        v["meta"]["executorType"] = json!("local-client");
        assert_eq!(thread(&v, Taken::default(), 2000.0), Some(Thread::Local));
        assert_eq!(thread(&json!({ "error": "x" }), Taken::default(), 2000.0), None);
        v["env"]["initial"]["trees"] = json!([]);
        v["meta"]["executorType"] = json!("sandbox");
        assert!(matches!(thread(&v, Taken::default(), 6000.0), Some(Thread::Cloud { project: None, found, .. }) if found.len() == 2));
    }

    #[test]
    fn the_list_of_threads() {
        let v = json!([{ "id": T, "title": "x", "updated": "2026-12-24T01:36:02.204Z", "tree": "file:///home/user/game", "messageCount": 2 }]);
        assert_eq!(listed(&v), Some(vec![Listed { id: T.into(), updated: 1798076162.204 }]));
        assert_eq!(listed(&json!([])), Some(Vec::new()));
        assert_eq!(listed(&json!({ "threads": [] })), None);
        assert_eq!(listed(&json!([{ "id": T }])), None);
    }
}
