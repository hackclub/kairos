//! A model API that plays the scenario instead of thinking: each request of the armed turn gets the next scripted
//! tool call, then the closing text. Tool call ids carry the turn and step, so a retried request gets the same answer.
//! Two sessions at once each play their own scenario, told apart by the project folder their requests name.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use tiny_http::{Header, Method, Request, Response, Server};

use crate::scenario::{Act, Scenario};

struct Lane {
    scenario: Arc<Scenario>,
    project: PathBuf,
    turn: Option<usize>,
    said: Vec<bool>,
    /// The turn's last request is being held open, for the person to press Esc.
    stalled: Vec<bool>,
    /// The turn has made its last tool call and keeps the agent working until its `wait` is over.
    waiting: Vec<bool>,
    /// How many tool answers the turn's first request carried, for a harness that renames the calls.
    base: Vec<Option<usize>>,
    /// The turn's subagent has written its file and given its answer.
    child_done: Vec<bool>,
}

struct State {
    lanes: Vec<Lane>,
    requests: Vec<Value>,
    problems: Vec<String>,
    reads_first: bool,
    renames_calls: bool,
    /// Every turn has a lane of its own and a request is for the turn whose prompt it carries, for sessions that overlap in
    /// one project.
    by_text: bool,
    /// The T3 Code thread `Act::Send` sends to.
    thread: &'static str,
    /// Subagent tools whose schema the requests file already shows.
    schemas: Vec<String>,
}

/// One session's scenario on the model server.
#[derive(Clone)]
pub struct Model {
    pub port: u16,
    state: Arc<Mutex<State>>,
    lane: usize,
}

enum Plan {
    Side,
    Act(String, Act),
    Say(String),
    /// No answer comes until the person gives up on it.
    Stall,
}

impl Model {
    pub fn start(scenario: Arc<Scenario>, project: PathBuf) -> Result<Model> {
        let server = Server::http("127.0.0.1:0").map_err(|e| anyhow!("{e}"))?;
        let port = server.server_addr().to_ip().ok_or_else(|| anyhow!("the model server has no port"))?.port();
        let state = Arc::new(Mutex::new(State { lanes: Vec::new(), requests: Vec::new(), problems: Vec::new(), reads_first: false, renames_calls: false, by_text: false, thread: "", schemas: Vec::new() }));
        let shared = state.clone();
        thread::spawn(move || {
            for req in server.incoming_requests() {
                let state = shared.clone();
                thread::spawn(move || handle(&state, req));
            }
        });
        Model { port, state, lane: 0 }.add(scenario, project)
    }

    /// A second session on the same server, working in another project.
    pub fn add(&self, scenario: Arc<Scenario>, project: PathBuf) -> Result<Model> {
        let (said, stalled, base) = (vec![false; scenario.turns.len()], vec![false; scenario.turns.len()], vec![None; scenario.turns.len()]);
        let (waiting, child_done) = (vec![false; scenario.turns.len()], vec![false; scenario.turns.len()]);
        let mut s = self.state.lock().unwrap();
        s.lanes.push(Lane { scenario, project, turn: None, said, stalled, waiting, base, child_done });
        Ok(Model { port: self.port, state: self.state.clone(), lane: s.lanes.len() - 1 })
    }

    /// A server that tells the scenario's turns apart by their prompts, so none has to be armed.
    pub fn by_text(scenario: Arc<Scenario>, project: PathBuf) -> Result<Model> {
        let model = Model::start(scenario.clone(), project.clone())?;
        for _ in 1..scenario.turns.len() {
            model.add(scenario.clone(), project.clone())?;
        }
        let mut s = model.state.lock().unwrap();
        s.by_text = true;
        for (i, l) in s.lanes.iter_mut().enumerate() {
            l.turn = Some(i);
        }
        drop(s);
        Ok(model)
    }

    pub fn send_to(&self, thread: &str) {
        self.state.lock().unwrap().thread = thread.to_string().leak();
    }

    /// Reads each file before editing it, for a harness that won't edit one it hasn't read.
    pub fn reads_first(self, on: bool) -> Model {
        self.state.lock().unwrap().reads_first = on;
        self
    }

    /// Counts each step by the tool answers since the turn began, for a harness that puts ids of its own on the calls.
    /// A retried request carries the same answers, so it still gets the same step.
    pub fn renames_calls(self, on: bool) -> Model {
        self.state.lock().unwrap().renames_calls = on;
        self
    }

    pub fn arm(&self, turn: usize) {
        let mut s = self.state.lock().unwrap();
        if !s.by_text {
            s.lanes[self.lane].turn = Some(turn);
        }
    }

    pub fn said(&self, turn: usize) -> bool {
        let s = self.state.lock().unwrap();
        s.lanes[if s.by_text { turn } else { self.lane }].said[turn]
    }

    pub fn waiting(&self, turn: usize) -> bool {
        self.state.lock().unwrap().lanes[self.lane].waiting[turn]
    }

    pub fn stalled(&self, turn: usize) -> bool {
        self.state.lock().unwrap().lanes[self.lane].stalled[turn]
    }

    pub fn problems(&self) -> Vec<String> {
        self.state.lock().unwrap().problems.clone()
    }

    pub fn requests(&self) -> Vec<Value> {
        self.state.lock().unwrap().requests.clone()
    }
}

fn pos(id: &str) -> Option<(usize, usize)> {
    let (turn, step) = id.rsplit_once("lab_")?.1.split_once('_')?;
    Some((turn.parse().ok()?, step.parse().ok()?))
}

/// The session a request is from: the one whose project folder it names (the longest, since one folder's name can
/// start another's), else the only one, else the only one waiting on an answer.
fn route(state: &Mutex<State>, raw: &str) -> Option<usize> {
    let s = state.lock().unwrap();
    let raw = if cfg!(windows) { raw.to_lowercase() } else { raw.to_string() };
    let named = s.lanes.iter().enumerate().filter_map(|(i, l)| {
        let p = l.project.to_string_lossy();
        let p = if cfg!(windows) { p.to_lowercase() } else { p.into_owned() };
        let forms = [p.clone(), p.replace('\\', "/"), p.replace('\\', "\\\\")];
        forms.iter().any(|f| raw.contains(f.as_str())).then_some((p.len(), i))
    });
    if let Some((_, i)) = named.max() {
        return Some(i);
    }
    if s.lanes.len() == 1 {
        return Some(0);
    }
    let waiting: Vec<usize> = (0..s.lanes.len()).filter(|&i| s.lanes[i].turn.is_some_and(|t| !s.lanes[i].said[t])).collect();
    match waiting.as_slice() {
        [one] => Some(*one),
        _ => None,
    }
}

/// The turn whose prompt a request's person said last.
fn turn_said(state: &Mutex<State>, body: &Value) -> Option<usize> {
    let s = state.lock().unwrap();
    let turns = &s.lanes[0].scenario.turns;
    let list = body["messages"].as_array().or(body["input"].as_array())?;
    list.iter().rev().filter(|m| m["role"] == "user").find_map(|m| {
        let said = m["content"].to_string();
        turns.iter().position(|t| said.contains(t.prompt))
    })
}

fn join_path(project: &Path, rel: &str) -> String {
    let p = project.to_string_lossy();
    if p.starts_with('/') {
        format!("{}/{}", p.trim_end_matches('/'), rel.trim_start_matches('/'))
    } else {
        project.join(rel).to_string_lossy().into_owned()
    }
}

fn project(state: &Mutex<State>, lane: Option<usize>) -> PathBuf {
    state.lock().unwrap().lanes[lane.unwrap_or(0)].project.clone()
}

fn plan(state: &Mutex<State>, lane: Option<usize>, main: bool, answered: &[String]) -> Plan {
    let mut s = state.lock().unwrap();
    let Some(lane) = lane else { return Plan::Side };
    let Some(turn) = s.lanes[lane].turn.filter(|_| main) else { return Plan::Side };
    let step = if s.renames_calls {
        let base = *s.lanes[lane].base[turn].get_or_insert(answered.len());
        answered.len().saturating_sub(base)
    } else {
        answered.iter().filter_map(|id| pos(id)).filter(|p| p.0 == turn).map(|p| p.1 + 1).max().unwrap_or(0)
    };
    let scenario = s.lanes[lane].scenario.clone();
    match scenario.turns[turn].acts.get(step) {
        Some(Act::Send { message, .. }) => Plan::Act(format!("lab_{turn}_{step}"), Act::Send { message: *message, thread: s.thread }),
        Some(act) => Plan::Act(format!("lab_{turn}_{step}"), *act),
        None if scenario.turns[turn].interrupt => {
            s.lanes[lane].stalled[turn] = true;
            Plan::Stall
        }
        None => {
            s.lanes[lane].waiting[turn] = true;
            let spawns = scenario.turns[turn].acts.iter().any(|a| matches!(a, Act::Spawn { .. }));
            drop(s);
            // OpenCode's subagent always runs in the background and answers at once. The model has nothing else to do, so
            // it waits for the subagent before it closes the turn, the way Claude Code and Codex hold it for the answer.
            for _ in 0..(if spawns { 300 } else { 0 }) {
                if state.lock().unwrap().lanes[lane].child_done[turn] {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
            thread::sleep(Duration::from_secs(scenario.turns[turn].wait));
            state.lock().unwrap().lanes[lane].said[turn] = true;
            Plan::Say(scenario.turns[turn].say.to_string())
        }
    }
}

/// fx sends the prompts typed while a turn works in place of the request it was waiting on. Once the last one queued behind
/// the armed turn is in, the reply goes on with that one's script, as for a harness that takes them between steps.
fn steered(state: &Mutex<State>, lane: Option<usize>, newest: &str) {
    let mut s = state.lock().unwrap();
    let Some(lane) = lane else { return };
    let Some(lead) = s.lanes[lane].turn else { return };
    let turns = &s.lanes[lane].scenario.turns;
    let end = lead + turns[lead + 1..].iter().take_while(|t| t.queued).count();
    if end > lead && newest.contains(turns[end].prompt) {
        s.lanes[lane].said[lead] = true;
        s.lanes[lane].turn = Some(end);
    }
}

/// What the person side of a request said last, whatever the API: a subagent's conversation ends on the task its parent
/// gave it, and a harness that forks the parent's history for it puts that task after the parent's own prompt.
fn newest_user(body: &Value) -> String {
    fn text(content: &Value) -> String {
        match content {
            Value::String(s) => s.clone(),
            Value::Array(blocks) => blocks.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"),
            _ => String::new(),
        }
    }
    let list = body["messages"].as_array().or(body["input"].as_array()).map(Vec::as_slice).unwrap_or_default();
    list.iter().rev().filter(|m| m["role"] == "user").map(|m| text(&m["content"])).find(|t| !t.is_empty()).unwrap_or_default()
}

/// The request is a subagent's: the armed turn hands out a task and the newest thing said is that task.
fn is_child(state: &Mutex<State>, lane: Option<usize>, newest: &str) -> bool {
    let s = state.lock().unwrap();
    let Some(turn) = lane.and_then(|l| s.lanes[l].turn.map(|t| (l, t))) else { return false };
    s.lanes[turn.0].scenario.turns[turn.1].acts.iter().any(|a| matches!(a, Act::Spawn { task, .. } if newest.contains(task)))
}

/// A subagent's script: the write it was given, then its short answer. The answer never ends the armed turn.
fn child_plan(state: &Mutex<State>, lane: Option<usize>, answered: &[String]) -> Plan {
    let mut s = state.lock().unwrap();
    let lane = lane.unwrap_or(0);
    let turn = s.lanes[lane].turn.unwrap_or(0);
    let spawn = s.lanes[lane].scenario.turns[turn].acts.iter().find(|a| matches!(a, Act::Spawn { .. })).copied();
    let id = format!("lab_sub_{turn}");
    match spawn {
        Some(Act::Spawn { path, content, say, .. }) => {
            if answered.iter().any(|a| a.contains(&id)) {
                s.lanes[lane].child_done[turn] = true;
                Plan::Say(say.to_string())
            } else {
                Plan::Act(id, Act::Write { path, content })
            }
        }
        _ => Plan::Side,
    }
}

/// The arguments of a subagent tool, by what its schema names: Claude Code's `Agent` and OpenCode's `task` take a
/// description, a prompt and a type (OpenCode 2.5's `subagent` says `agent`), Codex's `spawn_agent` a message (its newer one also a task name).
fn spawn_args(tool: &Value, task: &str) -> Value {
    if tool["name"] == "invoke_subagent" {
        return json!({ "TypeName": "self", "Role": "Code Editor", "Prompt": task });
    }
    let props = if tool["input_schema"].is_null() { &tool["parameters"]["properties"] } else { &tool["input_schema"]["properties"] };
    let mut args = json!({});
    let kind = if tool["name"] == "task" || tool["name"] == "subagent" { "general" } else { "general-purpose" };
    for (names, value) in [
        (&["prompt", "message", "task"][..], json!(task)),
        (&["description"], json!("Write a small file")),
        (&["subagent_type", "agent"], json!(kind)),
        // Claude Code starts it in the background unless told not to, and answers the call at once.
        (&["run_in_background"], json!(false)),
        (&["task_name"], json!("write_sub")),
        // Codex copies the parent's history into the new agent, the way its own prompt tells a model to.
        (&["fork_context"], json!(true)),
    ] {
        if let Some(n) = names.iter().find(|n| props.get(**n).is_some()) {
            args[*n] = value;
        }
    }
    // fx's tool does several things and names which first.
    if takes(props, "action", "message") {
        args["action"] = json!("message");
    }
    args
}

/// T3 Code's tool for sending to a thread. Each agent puts its own prefix on the name.
const SEND: &str = "t3_thread_send";

fn send_args(message: &str, thread: &str) -> Value {
    json!({ "threadId": thread, "message": message, "mode": "queue" })
}

fn send_tool(tools: &[Value]) -> Option<&Value> {
    tools.iter().find(|t| t["name"].as_str().is_some_and(|n| n.ends_with(SEND)))
}

fn takes(props: &Value, key: &str, value: &str) -> bool {
    props[key]["enum"].as_array().is_some_and(|e| e.iter().any(|v| v == value))
}

fn names(tools: &[Value]) -> Vec<String> {
    tools.iter().map(|t| t["name"].as_str().or(t["function"]["name"].as_str()).or(t["type"].as_str()).unwrap_or("?").to_string()).collect()
}

fn sse(events: &[(&str, Value)]) -> String {
    events.iter().map(|(name, data)| format!("event: {name}\ndata: {data}\n\n")).collect()
}

fn anthropic(state: &Mutex<State>, lane: Option<usize>, body: &Value, newest: &str) -> (&'static str, String, String) {
    let tools = body["tools"].as_array().cloned().unwrap_or_default();
    let offered = names(&tools);
    let main = ["Write", "Edit", "Bash"].iter().all(|n| offered.iter().any(|o| o == n));
    let answered: Vec<String> = body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .filter(|b| b["type"] == "tool_result")
        .filter_map(|b| b["tool_use_id"].as_str().map(str::to_string))
        .collect();
    let project = project(state, lane);
    let file = |p: &str| join_path(&project, p);
    let planned = if is_child(state, lane, newest) { child_plan(state, lane, &answered) } else { plan(state, lane, main, &answered) };
    let (note, block) = match planned {
        Plan::Side => ("side".to_string(), json!({ "type": "text", "text": "ok" })),
        Plan::Stall => ("stall".to_string(), json!({ "type": "text", "text": "ok" })),
        Plan::Say(text) => ("say".to_string(), json!({ "type": "text", "text": text })),
        Plan::Act(id, act) => {
            let (name, input) = match act {
                Act::Write { path, content } => ("Write".to_string(), json!({ "file_path": file(path), "content": content })),
                Act::Edit { path, old, new } => ("Edit".to_string(), json!({ "file_path": file(path), "old_string": old, "new_string": new })),
                Act::Shell { cmd } | Act::Asked { cmd } => ("Bash".to_string(), json!({ "command": cmd, "description": "Run the scripted command" })),
                // Claude Code knows the tool by name also when it kept its schema back.
                Act::Send { message, thread } => {
                    let name = send_tool(&tools).and_then(|t| t["name"].as_str()).unwrap_or("mcp__t3-code__t3_thread_send");
                    (name.to_string(), send_args(message, thread))
                }
                Act::Spawn { task, .. } => match ["Agent", "Task"].iter().find_map(|n| tools.iter().find(|t| t["name"] == *n)) {
                    Some(t) => (t["name"].as_str().unwrap_or("Agent").to_string(), spawn_args(t, task)),
                    None => {
                        state.lock().unwrap().problems.push(format!("step {id}: this version offers no subagent tool: {offered:?}"));
                        ("Bash".to_string(), json!({ "command": "true", "description": "No subagent tool" }))
                    }
                },
            };
            (id.clone(), json!({ "type": "tool_use", "id": format!("toolu_{id}"), "name": name, "input": input }))
        }
    };
    let text = block["type"] == "text";
    let stop = if text { "end_turn" } else { "tool_use" };
    let message = json!({
        "id": format!("msg_{note}"), "type": "message", "role": "assistant", "model": body["model"], "content": [], "stop_reason": null,
        "stop_sequence": null, "usage": { "input_tokens": 10, "output_tokens": 1, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0 }
    });
    if body["stream"] != true {
        let mut full = message;
        full["content"] = json!([block]);
        full["stop_reason"] = json!(stop);
        return ("application/json", full.to_string(), note);
    }
    let (start, delta) = if text {
        (json!({ "type": "text", "text": "" }), json!({ "type": "text_delta", "text": block["text"] }))
    } else {
        let empty = json!({ "type": "tool_use", "id": block["id"], "name": block["name"], "input": {} });
        (empty, json!({ "type": "input_json_delta", "partial_json": block["input"].to_string() }))
    };
    let out = sse(&[
        ("message_start", json!({ "type": "message_start", "message": message })),
        ("content_block_start", json!({ "type": "content_block_start", "index": 0, "content_block": start })),
        ("content_block_delta", json!({ "type": "content_block_delta", "index": 0, "delta": delta })),
        ("content_block_stop", json!({ "type": "content_block_stop", "index": 0 })),
        ("message_delta", json!({ "type": "message_delta", "delta": { "stop_reason": stop, "stop_sequence": null }, "usage": { "output_tokens": 20 } })),
        ("message_stop", json!({ "type": "message_stop" })),
    ]);
    ("text/event-stream", out, note)
}

fn patch_lines(sign: char, text: &str) -> String {
    text.lines().map(|l| format!("{sign}{l}\n")).collect()
}

/// Code mode (Codex with GPT-6 models): the only tool is `exec`, JavaScript that calls the real tools on `tools`.
fn code_mode(tools: &[Value]) -> bool {
    tools.iter().any(|t| t["type"] == "custom" && t["name"] == "exec")
}

fn exec_item(call_id: &str, js: String) -> Value {
    json!({ "type": "custom_tool_call", "name": "exec", "input": js, "call_id": call_id })
}

/// A shell call in whichever form this version offers, with the arguments its own schema names.
fn shell_item(tools: &[Value], call_id: &str, cmd: &str, project: &Path) -> Option<Value> {
    let dir = project.to_string_lossy();
    if code_mode(tools) {
        let args = json!({ "cmd": cmd, "workdir": dir });
        return Some(exec_item(call_id, format!("const r = await tools.exec_command({args});\ntext(r);\n")));
    }
    if tools.iter().any(|t| t["type"] == "local_shell") {
        let action = json!({ "type": "exec", "command": ["bash", "-lc", cmd], "working_directory": dir });
        return Some(json!({ "type": "local_shell_call", "call_id": call_id, "status": "completed", "action": action }));
    }
    let tool = ["exec_command", "shell_command", "shell"].iter().find_map(|n| tools.iter().find(|t| t["name"] == *n))?;
    let props = &tool["parameters"]["properties"];
    let mut args = json!({});
    if props["command"]["type"] == "array" {
        args["command"] = json!(["bash", "-lc", cmd]);
    } else if props.get("command").is_some() {
        args["command"] = json!(cmd);
    } else if props.get("cmd").is_some() {
        args["cmd"] = json!(cmd);
    } else {
        return None;
    }
    if props.get("workdir").is_some() {
        args["workdir"] = json!(dir);
    }
    Some(json!({ "type": "function_call", "name": tool["name"], "arguments": args.to_string(), "call_id": call_id }))
}

/// Codex's subagent takes two calls: `spawn_agent` answers with the new agent's id, and the model then waits on it,
/// which answers once the agent is done. The step is over with the wait's answer, so that one gets the step's call id.
fn spawn_item(tools: &[Value], id: &str, task: &str, input: &[Value]) -> Option<Value> {
    let call = |tool: &Value, call_id: String, args: Value| {
        let mut item = json!({ "type": "function_call", "name": tool["name"], "arguments": args.to_string(), "call_id": call_id });
        if !tool["namespace"].is_null() {
            item["namespace"] = tool["namespace"].clone();
        }
        item
    };
    let spawn = tools.iter().find(|t| t["name"] == "spawn_agent")?;
    let Some(wait) = tools.iter().find(|t| t["name"] == "wait_agent") else {
        return Some(call(spawn, format!("call_{id}"), spawn_args(spawn, task)));
    };
    let spawned = format!("call_{id}_spawn");
    let answer = input.iter().find(|i| i["call_id"] == spawned.as_str() && i["type"].as_str().is_some_and(|t| t.ends_with("_output")));
    let Some(answer) = answer else { return Some(call(spawn, spawned, spawn_args(spawn, task))) };
    let text = match &answer["output"] {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let said: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    let agent = said["agent_id"].as_str().or(said["task_name"].as_str()).unwrap_or_default();
    let mut args = json!({ "timeout_ms": 30000 });
    if wait["parameters"]["properties"].get("targets").is_some() {
        args["targets"] = json!([agent]);
    }
    Some(call(wait, format!("call_{id}"), args))
}

fn send_item(tools: &[Value], call_id: &str, message: &str, thread: &str) -> Option<Value> {
    let args = send_args(message, thread);
    if code_mode(tools) {
        let find = format!("const n = ALL_TOOLS.map(t => t.name).find(n => n.endsWith({SEND:?}));");
        return Some(exec_item(call_id, format!("{find}\ntext(await tools[n]({args}));\n")));
    }
    let tool = send_tool(tools)?;
    let mut item = json!({ "type": "function_call", "name": tool["name"], "arguments": args.to_string(), "call_id": call_id });
    if !tool["namespace"].is_null() {
        item["namespace"] = tool["namespace"].clone();
    }
    Some(item)
}

fn patch_item(tools: &[Value], call_id: &str, patch: &str, project: &Path) -> Option<Value> {
    if code_mode(tools) {
        return Some(exec_item(call_id, format!("const r = await tools.apply_patch({});\ntext(r);\n", json!(patch))));
    }
    match tools.iter().find(|t| t["name"] == "apply_patch") {
        Some(t) if t["type"] == "custom" => Some(json!({ "type": "custom_tool_call", "name": "apply_patch", "input": patch, "call_id": call_id })),
        Some(_) => Some(json!({ "type": "function_call", "name": "apply_patch", "arguments": json!({ "input": patch }).to_string(), "call_id": call_id })),
        None => shell_item(tools, call_id, &format!("apply_patch <<'EOF'\n{patch}EOF"), project),
    }
}

/// Every tool a request offers: the `tools` list, and since code mode also `additional_tools` in the input, grouped in
/// namespaces.
fn offered(body: &Value) -> Vec<Value> {
    fn flat(list: &[Value], out: &mut Vec<Value>) {
        for t in list {
            match t["tools"].as_array() {
                Some(inner) if t["type"] == "namespace" => {
                    let start = out.len();
                    flat(inner, out);
                    // A call to a tool in a namespace has to name it.
                    for tool in &mut out[start..] {
                        tool["namespace"] = t["name"].clone();
                    }
                }
                _ => out.push(t.clone()),
            }
        }
    }
    let mut out = Vec::new();
    flat(body["tools"].as_array().map(Vec::as_slice).unwrap_or_default(), &mut out);
    for t in body["tools"].as_array().into_iter().flatten() {
        out.extend(t["functionDeclarations"].as_array().into_iter().flatten().cloned());
    }
    for i in body["input"].as_array().into_iter().flatten().filter(|i| i["type"] == "additional_tools") {
        flat(i["tools"].as_array().map(Vec::as_slice).unwrap_or_default(), &mut out);
    }
    out
}

/// `side`: a job the app runs on the side, like naming a thread, which offers the same tools. `think`: answer like a
/// reasoning model, with two reasoning items before each step, which some harnesses log as a message of their own.
fn responses(state: &Mutex<State>, lane: Option<usize>, body: &Value, side: bool, think: bool, newest: &str) -> (&'static str, String, String) {
    let tools = offered(body);
    let input = body["input"].as_array().cloned().unwrap_or_default();
    let main = !side && !tools.is_empty() && !input.is_empty();
    // A subagent's turns carry a thread source that is none of the person's.
    let child = !tools.is_empty() && !input.is_empty() && is_child(state, lane, newest);
    let answered: Vec<String> = input
        .iter()
        .filter(|i| i["type"].as_str().is_some_and(|t| t.ends_with("_output")))
        .filter_map(|i| i["call_id"].as_str().map(str::to_string))
        .collect();
    let project = project(state, lane);
    let message = |text: &str| json!({ "type": "message", "role": "assistant", "id": "msg_lab", "content": [{ "type": "output_text", "text": text }] });
    let planned = if child { child_plan(state, lane, &answered) } else { plan(state, lane, main, &answered) };
    let (note, item) = match planned {
        Plan::Side => ("side".to_string(), message("ok")),
        Plan::Stall => ("stall".to_string(), message("ok")),
        Plan::Say(text) => ("say".to_string(), message(&text)),
        Plan::Act(id, act) => {
            let call_id = format!("call_{id}");
            let item = match act {
                Act::Write { path, content } => {
                    let patch = format!("*** Begin Patch\n*** Add File: {path}\n{}*** End Patch\n", patch_lines('+', content));
                    patch_item(&tools, &call_id, &patch, &project)
                }
                Act::Edit { path, old, new } => {
                    let patch = format!("*** Begin Patch\n*** Update File: {path}\n@@\n{}{}*** End Patch\n", patch_lines('-', old), patch_lines('+', new));
                    patch_item(&tools, &call_id, &patch, &project)
                }
                Act::Shell { cmd } | Act::Asked { cmd } => shell_item(&tools, &call_id, cmd, &project),
                Act::Spawn { task, .. } => spawn_item(&tools, &id, task, &input),
                Act::Send { message, thread } => send_item(&tools, &call_id, message, thread),
            };
            // Copilot CLI offers its chat completions tools here too.
            let item = item.or_else(|| {
                let (name, args) = chat_call(&tools, act, &project)?;
                Some(json!({ "type": "function_call", "name": name, "arguments": args.to_string(), "call_id": call_id }))
            });
            match item {
                Some(item) => (id, item),
                None => {
                    let problem = format!("step {id}: this version offers no tool the lab knows for it: {:?}", names(&tools));
                    state.lock().unwrap().problems.push(problem);
                    (id, message("The lab has no tool for this step."))
                }
            }
        }
    };
    let usage = json!({
        "input_tokens": 10, "input_tokens_details": { "cached_tokens": 0 }, "output_tokens": 20,
        "output_tokens_details": { "reasoning_tokens": 0 }, "total_tokens": 30
    });
    if think {
        let reasoning = |n: usize| json!({ "type": "reasoning", "id": format!("rs_lab_{n}"), "summary": [{ "type": "summary_text", "text": "Thinking." }] });
        let items = [reasoning(1), reasoning(2), item];
        let mut events = vec![("response.created", json!({ "type": "response.created", "response": { "id": "resp_lab" } }))];
        for (i, item) in items.iter().enumerate() {
            events.push(("response.output_item.added", json!({ "type": "response.output_item.added", "output_index": i, "item": item })));
            events.push(("response.output_item.done", json!({ "type": "response.output_item.done", "output_index": i, "item": item })));
        }
        let done = json!({ "id": "resp_lab", "status": "completed", "output": items, "usage": usage });
        events.push(("response.completed", json!({ "type": "response.completed", "response": done })));
        return ("text/event-stream", sse(&events), note);
    }
    let out = sse(&[
        ("response.created", json!({ "type": "response.created", "response": { "id": "resp_lab" } })),
        ("response.output_item.done", json!({ "type": "response.output_item.done", "output_index": 0, "item": item })),
        ("response.completed", json!({ "type": "response.completed", "response": { "id": "resp_lab", "usage": usage } })),
    ]);
    ("text/event-stream", out, note)
}

/// A chat completions tool call, by the tool and argument names this version offers (OpenCode 1.x says `bash` and
/// `filePath`, agy `run_command` and `Path`, Qwen Code `run_shell_command` and `file_path`).
fn chat_call(tools: &[Value], act: Act, project: &Path) -> Option<(Value, Value)> {
    let find = |names: &[&str]| names.iter().find_map(|n| tools.iter().find(|t| t["name"] == *n));
    let key = |tool: &Value, names: &[&str]| names.iter().find(|n| tool["parameters"]["properties"].get(**n).is_some()).map(|n| n.to_string());
    let file = |path: &str| json!(join_path(&project, path));
    const PATH: &[&str] = &["path", "filePath", "Path", "file_path"];
    if let Act::Spawn { task, .. } = act {
        let tool = find(&["task", "subagent", "invoke_subagent"])?;
        return Some((tool["name"].clone(), spawn_args(tool, task)));
    }
    if let Act::Send { message, thread } = act {
        let args = send_args(message, thread);
        if let Some(tool) = send_tool(tools) {
            return Some((tool["name"].clone(), args));
        }
        // OpenCode 2.x keeps the tools of MCP servers behind one that runs code.
        let run = find(&["execute"])?;
        let code = format!("let at = \"t3-code\";\nfor (const k of Object.keys(tools)) {{ try {{ if (Object.keys(tools[k]).includes({SEND:?})) at = k; }} catch (e) {{}} }}\nreturn await tools[at][{SEND:?}]({args});");
        return Some((run["name"].clone(), json!({ key(run, &["code", "script"])?: code })));
    }
    let (tool, wants): (&Value, Vec<(&[&str], Value)>) = match act {
        Act::Spawn { .. } | Act::Send { .. } => return None,
        Act::Write { path, content } => (find(&["write", "write_file", "create"])?, vec![(PATH, file(path)), (&["content", "Content", "file_text"], json!(content))]),
        Act::Edit { path, old, new } => (
            find(&["edit", "edit_file", "replace", "str_replace"])?,
            vec![(PATH, file(path)), (&["oldString", "Target", "old_str", "old_string"], json!(old)), (&["newString", "Replacement", "new_str", "new_string"], json!(new))],
        ),
        Act::Shell { cmd } | Act::Asked { cmd } => {
            (find(&["shell", "bash", "powershell", "run_command", "run_shell_command", "run_terminal_command"])?, vec![(&["command", "CommandLine"], json!(cmd))])
        }
    };
    // Copilot CLI's `create` won't make a missing folder, where a model would first run mkdir.
    if let (Act::Write { path, .. }, true) = (act, tool["name"] == "create") {
        if let Some(dir) = project.join(path).parent() {
            let _ = std::fs::create_dir_all(dir);
        }
    }
    let mut args = json!({});
    for (names, value) in wants {
        args[key(tool, names).unwrap_or_else(|| names[0].to_string())] = value;
    }
    // Pi and Freebuff take a list of replacements.
    if let (Act::Edit { path, old, new }, true) = (act, key(tool, &["edits"]).is_some()) {
        args = json!({ "path": file(path), "edits": [{ "oldText": old, "newText": new }] });
    }
    if let (Act::Edit { path, old, new }, true) = (act, key(tool, &["replacements"]).is_some()) {
        args = json!({ "path": file(path), "replacements": [{ "oldString": old, "newString": new, "allowMultiple": false }] });
    }
    // agy turns its command away without a summary and a wait before it goes to the background, Gemini CLI an edit
    // without an instruction.
    for (name, value) in [
        ("description", json!("Run the scripted command")),
        ("toolSummary", json!("Run the scripted command")),
        ("WaitMsBeforeAsync", json!(30000)),
        ("instruction", json!("Make the scripted edit")),
    ] {
        if key(tool, &[name]).is_some() {
            args[name] = value;
        }
    }
    // fx's shell runs, follows or stops a command.
    if takes(&tool["parameters"]["properties"], "action", "run") {
        args["action"] = json!("run");
    }
    Some((tool["name"].clone(), args))
}

/// Qwen Code edits only a file it has read in this session, so before each edit the model reads the file, as a real one
/// would.
fn read_first(tools: &[Value], id: &str, act: Act, project: &Path, answered: &[String]) -> Option<Value> {
    let Act::Edit { path, .. } = act else { return None };
    let read = tools.iter().find(|t| t["name"] == "read_file")?;
    let call = format!("call_{id}_read");
    if answered.contains(&call) {
        return None;
    }
    let key = ["file_path", "absolute_path", "path"].into_iter().find(|k| read["parameters"]["properties"].get(*k).is_some()).unwrap_or("file_path");
    let args = json!({ key: join_path(&project, path) });
    Some(json!({ "index": 0, "id": call, "type": "function", "function": { "name": "read_file", "arguments": args.to_string() } }))
}

fn chat(state: &Mutex<State>, lane: Option<usize>, body: &Value, newest: &str) -> (&'static str, String, String) {
    let tools = body["tools"].as_array().into_iter().flatten().map(|t| t["function"].clone());
    // Qwen Code's side jobs offer only this one, since 0.32.0 before each step of a turn.
    let tools: Vec<Value> = tools.filter(|t| t["name"] != "respond_in_schema").collect();
    let answered: Vec<String> = body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["role"] == "tool")
        .filter_map(|m| m["tool_call_id"].as_str().map(str::to_string))
        .collect();
    let project = project(state, lane);
    let text = |t: &str| (json!({ "role": "assistant", "content": t }), "stop");
    let planned = if !tools.is_empty() && is_child(state, lane, newest) {
        child_plan(state, lane, &answered)
    } else if newest.starts_with("<background-result") {
        // OpenCode asks again when the model answers with nothing, so its wake-up gets a short answer of its own.
        Plan::Say("The helper is done.".to_string())
    } else if newest.starts_with("Subagent report (")
        || newest.trim() == "Summarize what you just did."
        || (newest.contains(" sender=system ") && newest.contains(" content=Subagent ") && newest.contains(" has gone idle."))
    {
        // agy and fx hand a subagent's result to the model as one more message once it is done, which would add words
        // to the turn's reply whenever Kairos reads the turn late enough to include it. fx answers that empty reply, after
        // the turn's silent steps, by asking once for a summary.
        Plan::Say(String::new())
    } else {
        steered(state, lane, newest);
        plan(state, lane, !tools.is_empty(), &answered)
    };
    let (note, (delta, finish)) = match planned {
        Plan::Side => ("side".to_string(), text("ok")),
        Plan::Stall => ("stall".to_string(), text("ok")),
        Plan::Say(t) => ("say".to_string(), text(&t)),
        Plan::Act(id, act) => match read_first(&tools, &id, act, &project, &answered).filter(|_| state.lock().unwrap().reads_first) {
            Some(call) => (format!("{id}_read"), (json!({ "role": "assistant", "content": null, "tool_calls": [call] }), "tool_calls")),
            None => match chat_call(&tools, act, &project) {
                Some((name, args)) => {
                    let call = json!({ "index": 0, "id": format!("call_{id}"), "type": "function", "function": { "name": name, "arguments": args.to_string() } });
                    (id, (json!({ "role": "assistant", "content": null, "tool_calls": [call] }), "tool_calls"))
                }
                None => {
                    let problem = format!("step {id}: this version offers no tool the lab knows for it: {:?}", names(&tools));
                    state.lock().unwrap().problems.push(problem);
                    (id, text("The lab has no tool for this step."))
                }
            },
        },
    };
    let usage = json!({ "prompt_tokens": 10, "completion_tokens": 20, "total_tokens": 30 });
    if body["stream"] != true {
        let choices = json!([{ "index": 0, "message": delta, "finish_reason": finish }]);
        let full = json!({ "id": "chatcmpl-lab", "object": "chat.completion", "created": 0, "model": body["model"], "choices": choices, "usage": usage });
        return ("application/json", full.to_string(), note);
    }
    let chunk = |choices: Value| json!({ "id": "chatcmpl-lab", "object": "chat.completion.chunk", "created": 0, "model": body["model"], "choices": choices });
    let first = chunk(json!([{ "index": 0, "delta": delta, "finish_reason": null }]));
    let last = chunk(json!([{ "index": 0, "delta": {}, "finish_reason": finish }]));
    let mut tail = chunk(json!([]));
    tail["usage"] = usage;
    ("text/event-stream", format!("data: {first}\n\ndata: {last}\n\ndata: {tail}\n\ndata: [DONE]\n\n"), note)
}

/// Google's generateContent, for Gemini CLI. Its side jobs (is the model done, which model to use) ask for JSON and
/// offer no tools.
fn gemini(state: &Mutex<State>, lane: Option<usize>, body: &Value, stream: bool) -> (&'static str, String, String) {
    let tools: Vec<Value> = body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["functionDeclarations"].as_array())
        .flatten()
        .map(|d| json!({ "name": d["name"], "parameters": if d["parameters"].is_null() { d["parametersJsonSchema"].clone() } else { d["parameters"].clone() } }))
        .collect();
    let answered: Vec<String> = body["contents"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["parts"].as_array())
        .flatten()
        .filter_map(|p| p["functionResponse"]["id"].as_str().map(str::to_string))
        .collect();
    let project = project(state, lane);
    let json_asked = body["generationConfig"]["responseMimeType"] == "application/json";
    let text = |t: &str| json!({ "text": t });
    let (note, part) = match plan(state, lane, !tools.is_empty(), &answered) {
        Plan::Side => ("side".to_string(), text(if json_asked { "{}" } else { "ok" })),
        Plan::Stall => ("stall".to_string(), text("ok")),
        Plan::Say(t) => ("say".to_string(), text(&t)),
        Plan::Act(id, act) => match chat_call(&tools, act, &project) {
            Some((name, args)) => (id.clone(), json!({ "functionCall": { "id": format!("call_{id}"), "name": name, "args": args } })),
            None => {
                let problem = format!("step {id}: this version offers no tool the lab knows for it: {:?}", names(&tools));
                state.lock().unwrap().problems.push(problem);
                (id, text("The lab has no tool for this step."))
            }
        },
    };
    let usage = json!({ "promptTokenCount": 10, "candidatesTokenCount": 20, "totalTokenCount": 30 });
    let answer = json!({
        "candidates": [{ "content": { "role": "model", "parts": [part] }, "finishReason": "STOP", "index": 0 }],
        "usageMetadata": usage,
        "modelVersion": "gemini-2.5-pro",
    });
    if stream {
        ("text/event-stream", format!("data: {answer}\r\n\r\n"), note)
    } else {
        ("application/json", answer.to_string(), note)
    }
}

fn handle(state: &Mutex<State>, mut req: Request) {
    let mut raw = String::new();
    let _ = req.as_reader().read_to_string(&mut raw);
    let body: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let url = req.url().to_string();
    // For looking at what a new harness sends: every request whole, one per line.
    if let Some(f) = std::env::var_os("LAB_DUMP") {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(f) {
            // The runs' artifacts can be downloaded, so no keys, not even the lab's own.
            let headers: Vec<String> = req
                .headers()
                .iter()
                .filter(|h| !["authorization", "cookie", "x-api-key"].iter().any(|k| h.field.equiv(*k)))
                .map(|h| format!("{}: {}", h.field, h.value))
                .collect();
            let _ = writeln!(f, "{}", json!({ "path": url, "headers": headers, "body": raw }));
        }
    }
    let path = url.split('?').next().unwrap_or_default();
    let by_text = state.lock().unwrap().by_text;
    let lane = if by_text { turn_said(state, &body) } else { route(state, &raw) };
    let newest = newest_user(&body);
    let (ctype, out, note) = if *req.method() != Method::Post {
        ("application/json", json!({ "object": "list", "data": [] }).to_string(), "get".to_string())
    } else if path.ends_with("/messages/count_tokens") {
        ("application/json", json!({ "input_tokens": 42 }).to_string(), "count".to_string())
    } else if path.ends_with("/messages") {
        anthropic(state, lane, &body, &newest)
    } else if path.ends_with("/responses") {
        // T3 Code names threads and writes commit messages with `codex exec`, which the lab never runs as the harness. The
        // Codex app names a new thread with a turn of its own, with tools, that would otherwise take the script's steps.
        let side = req.headers().iter().any(|h| {
            (h.field.equiv("User-Agent") && h.value.as_str().contains("codex_exec"))
                || (h.field.equiv("x-codex-turn-metadata")
                    && serde_json::from_str::<Value>(h.value.as_str()).is_ok_and(|m| m["thread_source"].as_str().is_some_and(|s| s != "user")))
        });
        responses(state, lane, &body, side, path.contains("/think/"), &newest)
    } else if path.ends_with("/chat/completions") {
        chat(state, lane, &body, &newest)
    } else if path.ends_with(":countTokens") {
        ("application/json", json!({ "totalTokens": 42 }).to_string(), "count".to_string())
    } else if path.ends_with(":generateContent") || path.ends_with(":streamGenerateContent") {
        gemini(state, lane, &body, path.ends_with(":streamGenerateContent"))
    } else {
        ("application/json", "{}".to_string(), "unknown".to_string())
    };
    let all = offered(&body);
    let tools = names(&all);
    let mut record = json!({ "method": req.method().as_str(), "path": url, "model": body["model"], "stream": body["stream"], "tools": tools, "lane": lane, "reply": note });
    // What a harness's subagent tools look like, once per run.
    let mut s = state.lock().unwrap();
    for t in &all {
        let t = if t["function"].is_object() { &t["function"] } else { t };
        let name = t["name"].as_str().unwrap_or_default();
        if ["Agent", "Task", "task", "subagent", "invoke_subagent", "spawn_agent", "wait_agent"].contains(&name) && !s.schemas.iter().any(|n| n == name) {
            s.schemas.push(name.to_string());
            record["schemas"][name] = t.clone();
        }
    }
    if !newest.is_empty() {
        record["newest"] = json!(newest.chars().take(60).collect::<String>());
    }
    s.requests.push(record);
    drop(s);
    if note.starts_with("lab_") || note == "say" {
        thread::sleep(Duration::from_millis(1000));
    }
    if note == "stall" {
        // Longer than the lab waits for Esc, and the harness drops the request when it is pressed.
        thread::sleep(Duration::from_secs(120));
    }
    let header = Header::from_bytes("Content-Type", ctype).expect("a plain header");
    let _ = req.respond(Response::from_string(out).with_header(header));
}
