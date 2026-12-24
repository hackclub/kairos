//! T3 Code from somewhere else: a second client paired with the app's server the way T3's phone app and its website pair,
//! which sends prompts over T3's own socket. T3 then stores and runs them itself.

use std::env::consts::OS;
use std::fs;
use std::net::TcpStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use kairos_core::credit::Rule;
use serde_json::{json, Value};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use crate::harness::{output, Harness};
use crate::scenario::{Scenario, Sender};
use crate::term::{Term, ENTER};
use crate::{credit, Args, STRAY_ENV};

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Phone,
    Web,
}

pub struct Client {
    origin: String,
    token: String,
    kind: Kind,
    sent: u32,
}

/// The T3 thread the prompts go to and what runs it.
pub struct Thread {
    pub id: String,
    project: String,
    model: Value,
}

impl Client {
    /// Pairs with the T3 Code that runs on `home`, with a code from the `t3` command inside the app.
    pub fn pair(exe: &Path, home: &Path, kind: Kind) -> Result<Client> {
        let dir = exe.parent().context("the app has no folder")?;
        let bin = match OS {
            "macos" => dir.parent().context("the app has no Contents")?.join("Resources").join("app.asar"),
            "windows" => dir.join("resources").join("server.asar"),
            _ => dir.join("resources").join("app.asar"),
        };
        let bin = ["apps", "server", "dist", "bin.mjs"].iter().fold(bin, |p, d| p.join(d));
        let mut cmd = Command::new(exe);
        cmd.arg(&bin).args(["auth", "pairing", "create", "--json"]).stdin(Stdio::null());
        cmd.env("ELECTRON_RUN_AS_NODE", "1").env("HOME", home).env("USERPROFILE", home).env("T3CODE_HOME", home.join(".t3"));
        for k in STRAY_ENV {
            cmd.env_remove(k);
        }
        let said = output(&mut cmd).context("t3 auth pairing create")?;
        let code = said.find('{').and_then(|i| serde_json::from_str::<Value>(said[i..].trim()).ok());
        let code = code.as_ref().and_then(|c| c["credential"].as_str()).context("t3 auth pairing create gave no credential")?.to_string();
        let state = home.join(".t3").join("userdata").join("server-runtime.json");
        let state: Value = serde_json::from_str(&fs::read_to_string(&state).with_context(|| state.display().to_string())?)?;
        let origin = state["origin"].as_str().context("T3 Code's server names no address")?.trim_end_matches('/').to_string();
        let (label, device, os) = match kind {
            Kind::Phone => ("T3 Code Mobile", "mobile", "iOS"),
            Kind::Web => ("Firefox", "desktop", "Linux"),
        };
        let mut ask = Command::new("curl");
        ask.args(["-sS", "-m", "30", "-X", "POST"]).arg(format!("{origin}/oauth/token"));
        for (k, v) in [
            ("grant_type", "urn:ietf:params:oauth:grant-type:token-exchange"),
            ("subject_token", code.as_str()),
            ("subject_token_type", "urn:t3:params:oauth:token-type:environment-bootstrap"),
            ("requested_token_type", "urn:ietf:params:oauth:token-type:access_token"),
            ("client_label", label),
            ("client_device_type", device),
            ("client_os", os),
        ] {
            ask.arg("--data-urlencode").arg(format!("{k}={v}"));
        }
        let answer: Value = serde_json::from_str(&output(&mut ask).context("pairing")?).context("pairing gave no JSON")?;
        let Some(token) = answer["access_token"].as_str().map(str::to_string) else { bail!("T3 Code refused to pair: {answer}") };
        Ok(Client { origin, token, kind, sent: 0 })
    }

    fn http(&self, method: &str, path: &str) -> Result<Value> {
        let mut cmd = Command::new("curl");
        cmd.args(["-sS", "-m", "30", "-X", method, "-H"]).arg(format!("authorization: Bearer {}", self.token));
        cmd.args(["-H", "x-t3-orchestration-protocol: 2"]).arg(format!("{}{path}", self.origin));
        serde_json::from_str(&output(&mut cmd).context(path.to_string())?).with_context(|| format!("{path} gave no JSON"))
    }

    fn id(&mut self) -> String {
        self.sent += 1;
        let at = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos()) as u64;
        // A v4 UUID, which T3's own clients use.
        format!("{:08x}-{:04x}-4{:03x}-8{:03x}-{:012x}", (at >> 32) as u32, (at >> 16) & 0xffff, at & 0xfff, self.sent & 0xfff, at & 0xffff_ffff_ffff)
    }

    /// One call on a socket of its own.
    pub fn call(&mut self, method: &str, payload: Value) -> Result<Value> {
        let ticket = self.http("POST", "/api/auth/websocket-ticket/rpc")?;
        let Some(ticket) = ticket["ticket"].as_str() else { bail!("T3 Code gave no socket ticket: {ticket}") };
        let who = match self.kind {
            Kind::Phone => "clientSurface=mobile&clientDeviceType=phone&clientOs=iOS",
            Kind::Web => "clientSurface=web&clientDeviceType=desktop&clientOs=Linux",
        };
        let url = format!("{}/ws?orchestrationProtocol=2&wsTicket={ticket}&{who}", self.origin.replacen("http", "ws", 1));
        let (mut ws, _): (WebSocket<MaybeTlsStream<TcpStream>>, _) = tungstenite::connect(url.as_str()).context("T3 Code's socket")?;
        if let MaybeTlsStream::Plain(s) = ws.get_ref() {
            s.set_read_timeout(Some(Duration::from_secs(60)))?;
        }
        ws.send(Message::Text(json!({ "_tag": "Request", "id": "1", "tag": method, "payload": payload, "headers": [] }).to_string()))?;
        loop {
            let text = match ws.read().with_context(|| format!("T3 Code never answered {method}"))? {
                Message::Text(t) => t,
                Message::Binary(b) => String::from_utf8_lossy(&b).into_owned(),
                Message::Close(c) => bail!("T3 Code closed the socket on {method}: {c:?}"),
                _ => continue,
            };
            let v: Value = serde_json::from_str(&text)?;
            for m in v.as_array().map(Vec::as_slice).unwrap_or(std::slice::from_ref(&v)) {
                match m["_tag"].as_str() {
                    Some("Exit") if m["exit"]["_tag"] == "Success" => {
                        let _ = ws.close(None);
                        return Ok(m["exit"]["value"].clone());
                    }
                    Some("Exit" | "Defect" | "ClientProtocolError") => bail!("{method}: {}", m.to_string().chars().take(1500).collect::<String>()),
                    _ => {}
                }
            }
        }
    }

    /// The app's one thread, as the phone's list shows it.
    pub fn thread(&self) -> Result<Thread> {
        let all = self.http("GET", "/api/orchestration/shell")?;
        let list = all["threads"].as_array().map(Vec::as_slice).unwrap_or_default();
        let [t] = list else { bail!("T3 Code lists {} threads, not one: {}", list.len(), all.to_string().chars().take(600).collect::<String>()) };
        let id = |k: &str| t[k].as_str().map(str::to_string).with_context(|| format!("the thread has no {k}"));
        Ok(Thread { id: id("id")?, project: id("projectId")?, model: t["modelSelection"].clone() })
    }

    fn source(&self) -> &'static str {
        if self.kind == Kind::Phone { "mobile" } else { "web" }
    }

    pub fn send(&mut self, to: &Thread, text: &str) -> Result<()> {
        let (command, message) = (self.id(), self.id());
        self.call(
            "orchestration.dispatchCommand",
            json!({
                "type": "message.dispatch", "commandId": command, "createdBy": "user", "creationSource": self.source(), "threadId": to.id,
                "messageId": message, "text": text, "attachments": [], "modelSelection": to.model, "dispatchMode": { "type": "start_immediately" },
            }),
        )?;
        Ok(())
    }

    pub fn start(&mut self, beside: &Thread, text: &str) -> Result<()> {
        let (command, message, thread) = (self.id(), self.id(), self.id());
        self.call(
            "orchestration.launchThread",
            json!({
                "commandId": command, "creationSource": self.source(), "threadId": thread, "projectId": beside.project, "title": "second thread",
                "generateTitle": false, "modelSelection": beside.model, "runtimeMode": "full-access", "interactionMode": "default",
                "workspaceStrategy": { "type": "root" }, "initialMessage": { "messageId": message, "text": text, "attachments": [] },
            }),
        )?;
        Ok(())
    }

    /// `at`: a time with an offset, as T3 wants it.
    pub fn schedule(&mut self, to: &Thread, text: &str, at: &str) -> Result<()> {
        self.call(
            "scheduledTasks.upsert",
            json!({
                "title": "nightly", "prompt": text, "enabled": true, "schedule": { "type": "once", "runAt": at }, "projectId": to.project,
                "threadId": to.id, "threadMode": "continue", "workspaceStrategy": { "type": "root" }, "modelSelection": to.model,
                "runtimeMode": "full-access", "interactionMode": "default", "creationSource": self.source(),
            }),
        )?;
        Ok(())
    }

    /// A second account of an agent, with a home of its own, as T3's settings page adds one.
    pub fn add_account(&mut self, id: &str, driver: &str, home: &Path) -> Result<()> {
        self.call(
            "server.updateSettings",
            json!({ "patch": {}, "providerInstanceMutation": { "operation": "create", "instanceId": id, "instance": {
                "driver": driver, "displayName": "Work", "enabled": true, "config": { "homePath": home },
            } } }),
        )?;
        Ok(())
    }
}

/// When a turn's prompt was sent and when its answer was in.
pub type Sent = (f64, f64);

/// What Kairos should make of prompts from elsewhere: each a person sent is a prompt that says where it came from, the ones
/// from a phone earn the time their words and the reply before them take, and nothing else earns anything while nobody is
/// at the computer. `away`: from a minute after the person left to when they were back.
pub fn check(kd: &Path, mine: &[Value], scenario: &Scenario, sent: &[Sent], away: Sent, window: bool) -> Result<(Vec<String>, Vec<String>)> {
    const TYPE_WPM: f64 = 35.0;
    const READ_WPM: f64 = 230.0;
    const READ_SHARE: f64 = 0.2;
    let (mut problems, mut notes) = (Vec::new(), Vec::new());
    let people: Vec<usize> = (0..scenario.turns.len()).filter(|&i| !matches!(scenario.turns[i].from, Sender::Agent | Sender::Schedule)).collect();
    let prompts: Vec<&Value> = mine.iter().filter(|e| e["kind"] == "prompt").collect();
    let events = credit::read(kd, &mut problems)?;
    let credits = Rule::CURRENT.apply(&events);
    let mut due: Vec<(usize, (f64, f64))> = Vec::new();
    for (&i, p) in people.iter().zip(&prompts) {
        let (turn, n) = (&scenario.turns[i], i + 1);
        let ts = p["ts"].as_f64().unwrap_or(0.0);
        let phone = matches!(turn.from, Sender::Phone | Sender::PhoneThread);
        let want = if phone { json!([null, "phone"]) } else { json!(["t3_code", null]) };
        let got = json!([p["via"], p["sent_from"]]);
        if turn.from == Sender::Web {
            notes.push(format!("turn {n}, from a browser on another computer: [via, sent_from] is {got}"));
        } else if got != want {
            problems.push(format!("turn {n}: [via, sent_from] is {got}, the prompt was sent from {want}"));
        }
        if (ts - sent[i].0).abs() > 15.0 {
            problems.push(format!("turn {n}: the prompt is {:.0} s from when it was sent", ts - sent[i].0));
        }
        if !phone {
            continue;
        }
        let session = &p["session"];
        let reply = mine.iter().rfind(|e| e["kind"] == "reply_done" && e["session"] == *session && e["ts"].as_f64().is_some_and(|t| t < ts));
        let words = turn.prompt.split_whitespace().count() as f64;
        let read = reply.and_then(|r| r["reply_words"].as_f64()).unwrap_or(0.0);
        let whole = 60.0 * words / TYPE_WPM + READ_SHARE * 60.0 * read / READ_WPM;
        let start = reply.and_then(|r| r["ts"].as_f64()).map_or(ts - whole, |r| r.max(ts - whole));
        due.push((n, (start, ts)));
    }
    // Two prompts sent soon after each other can want the same seconds, which count once.
    let remote = credit::union(credits.iter().filter(|c| c.class.as_str() == "remote").map(|c| (c.start, c.end)).collect());
    let all_due = credit::union(due.iter().map(|d| d.1).collect());
    for &(n, span) in &due {
        let (got, want) = (credit::secs(&credit::meet(&remote, &[span])), span.1 - span.0);
        notes.push(format!("turn {n}, from the phone: {got:.1} s of remote credit, its words and the reply before it make {want:.1} s"));
        if got < want - 1.0 {
            problems.push(format!("turn {n}: {got:.1} s of remote credit, its words and the reply before it make {want:.1} s"));
        }
    }
    let over = credit::secs(&remote) - credit::secs(&credit::meet(&remote, &all_due));
    if over > 1.0 {
        problems.push(format!("{over:.1} s of remote credit is more than the phone's prompts make"));
    }
    let first = sent.first().map_or(0.0, |s| s.0);
    for c in &credits {
        let over = c.end.min(away.1) - c.start.max(away.0);
        if c.class.as_str() != "remote" && window && over > 0.5 {
            problems.push(format!("{over:.1} s of {} credit at +{:.0} s, while nobody was at the computer", c.class.as_str(), c.start - first));
        }
    }
    for (i, t) in scenario.turns.iter().enumerate().filter(|(_, t)| matches!(t.from, Sender::Agent | Sender::Schedule)) {
        let who = if t.from == Sender::Agent { "another agent" } else { "a schedule" };
        let during: f64 = credits.iter().map(|c| (c.end.min(sent[i].1) - c.start.max(sent[i].0)).max(0.0)).sum();
        notes.push(format!("turn {}, from {who}: {during:.1} s of credit while it ran", i + 1));
    }
    Ok((problems, notes))
}

/// What Claude Code says to /remote-control on the lab's setup, which has no claude.ai account.
pub fn control(h: &Harness, args: &Args) -> Result<bool> {
    let tools = crate::tools_dir(&std::path::absolute(&args.work)?)?;
    let (bin, version) = h.install(&args.version, &tools)?;
    let p = crate::place(args, h.id, &version, h.state)?;
    let scenario = std::sync::Arc::new(crate::scenario::basic());
    let model = crate::model::Model::start(scenario, p.project.clone())?;
    let launch = (h.prepare)(&p.home, &p.project, &format!("http://127.0.0.1:{}", model.port), &version)?;
    let mut term = Term::spawn(crate::command(&bin, &launch.args, &p.project, &p.home, &launch.env), &p.run.join("pty.raw"))?;
    let person = crate::person::Person::new(false)?;
    crate::ready(h, &mut term, &mut crate::Hands::new(&person))?;
    term.type_text("/remote-control")?;
    sleep(Duration::from_secs(1));
    let typed = term.screen();
    term.send(ENTER)?;
    let until = Instant::now() + Duration::from_secs(10);
    while Instant::now() < until && !term.exited() {
        sleep(Duration::from_millis(500));
    }
    let after = term.screen();
    term.kill();
    println!("SKIP {} {version} remote-control: needs a claude.ai sign-in, which the lab has none of", h.id);
    let sub = crate::command(&bin, &["remote-control".to_string()], &p.project, &p.home, &launch.env);
    let mut term = Term::spawn(sub, &p.run.join("pty2.raw"))?;
    let until = Instant::now() + Duration::from_secs(10);
    while Instant::now() < until && !term.exited() {
        sleep(Duration::from_millis(500));
    }
    let own = term.screen();
    term.kill();
    for (what, screen) in [("typed", typed), ("after Enter", after), ("claude remote-control", own)] {
        println!("  {what}:");
        screen.lines().for_each(|l| println!("    {l}"));
    }
    Ok(true)
}
