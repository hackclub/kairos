mod app;
mod credit;
mod harness;
mod model;
mod over;
mod pane;
mod person;
mod remote;
mod scenario;
mod term;
mod two;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use kairos_core::secret::{digest, hash_with, session_key};
use portable_pty::CommandBuilder;
use serde_json::{json, Value};

use harness::{Harness, Rule};
use model::Model;
use person::Person;
use scenario::{Act, Scenario, Turn, Want};
use term::{Term, ENTER, ESC};

const USAGE: &str =
    "usage: lab run <harness or app> [version|latest|N.x] --kairosd PATH [--scenario basic|plain|queued|subagent|fork|remote|account|remote-control|two|tmux|screen|wsl|ssh|mosh|ssh-tmux|ssh-screen|ssh-shared|wsl-ssh] [--work DIR] [--save DIR] [--real-home] [--window] [--quick]";
/// Set on a developer's machine or in CI, they would point the harness and kairosd away from the run's own home.
const STRAY_ENV: &[&str] = &["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME", "CLAUDE_CONFIG_DIR", "CODEX_HOME"];

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("lab: {e:#}");
            ExitCode::from(2)
        }
    }
}

struct Args {
    harness: String,
    version: String,
    kairosd: PathBuf,
    work: PathBuf,
    save: Option<PathBuf>,
    real_home: bool,
    /// The lab runs in the terminal window in front, so Kairos has to see the agent there.
    window: bool,
    /// Only the first turns, without waiting for a minute to be counted or checking the credit: for trying a fix.
    quick: bool,
    scenario: String,
}

fn args() -> Result<Args> {
    let mut words = Vec::new();
    let (mut kairosd, mut work, mut save, mut real_home, mut window, mut quick) = (None, PathBuf::from("work"), None, false, false, false);
    let mut scenario = "basic".to_string();
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--kairosd" => kairosd = it.next().map(PathBuf::from),
            "--work" => work = it.next().map(PathBuf::from).context(USAGE)?,
            "--save" => save = it.next().map(PathBuf::from),
            "--real-home" => real_home = true,
            "--window" => window = true,
            "--quick" => quick = true,
            "--scenario" => scenario = it.next().context(USAGE)?,
            _ => words.push(a),
        }
    }
    if words.first().map(String::as_str) != Some("run") || words.len() < 2 {
        bail!(USAGE);
    }
    Ok(Args {
        harness: words[1].clone(),
        version: words.get(2).cloned().unwrap_or_else(|| "latest".to_string()),
        kairosd: std::path::absolute(kairosd.context(USAGE)?)?,
        work,
        save,
        real_home,
        window,
        quick,
        scenario,
    })
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().context("git")?;
    if !out.status.success() {
        bail!("git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Presses keys the way a person does: a second after what asks for them came up, then looks again.
struct Hands {
    last: String,
    since: Instant,
    asked: Option<(usize, Instant)>,
    person: Person,
}

impl Hands {
    fn new(person: &Person) -> Hands {
        Hands { last: String::new(), since: Instant::now(), asked: None, person: person.clone() }
    }

    /// The screen and how long it has looked like this, after pressing the keys of the first rule that fits it. A rule
    /// has to fit for a second first (Claude Code's welcome screen never holds still), and again before a second press.
    fn look(&mut self, term: &mut Term, rules: &[Rule]) -> Result<(String, Duration)> {
        let screen = term.screen();
        if screen != self.last {
            (self.last, self.since) = (screen.clone(), Instant::now());
        }
        let fits = rules.iter().position(|(texts, _)| texts.iter().all(|t| screen.contains(t)));
        match (fits, self.asked) {
            (Some(i), Some((j, at))) if i == j => {
                if at.elapsed() > Duration::from_secs(1) {
                    self.person.press();
                    for k in rules[i].1 {
                        term.send(k)?;
                    }
                    (self.asked, self.since) = (Some((i, Instant::now())), Instant::now());
                }
            }
            (Some(i), _) => self.asked = Some((i, Instant::now())),
            (None, _) => self.asked = None,
        }
        Ok((screen, self.since.elapsed()))
    }
}

fn ready(h: &Harness, term: &mut Term, hands: &mut Hands) -> Result<()> {
    // Codex shows its prompt for a moment before the trust question, so the prompt has to be up and holding still.
    let until = Instant::now() + Duration::from_secs(90);
    loop {
        if term.exited() {
            bail!("{} quit before its prompt came up. Screen:\n{}", h.id, term.screen());
        }
        if Instant::now() > until {
            bail!("{} never showed its prompt ({:?}). Screen:\n{}", h.id, h.ready, term.screen());
        }
        let (screen, still) = hands.look(term, h.first_run)?;
        if h.ready.iter().any(|r| screen.contains(r)) && still > Duration::from_secs(2) {
            return Ok(());
        }
        sleep(Duration::from_millis(200));
    }
}

struct Stage<'a> {
    /// Stops kairosd and starts it again.
    restart: &'a mut dyn FnMut() -> Result<()>,
    /// Starts the harness again on its last session.
    reopen: &'a mut dyn FnMut() -> Result<Term>,
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// When the person did what the events have to show.
struct Done {
    /// When Esc was pressed, for each turn that was interrupted.
    esc: Vec<Option<f64>>,
    /// From closing the harness to its prompt being back, when no agent runs in the terminal.
    closed: Vec<(f64, f64)>,
    /// For each queued prompt, when the person began typing it and when Enter was pressed.
    queued: Vec<Option<(f64, f64)>>,
}

fn drive(h: &Harness, term: &mut Term, model: &Model, scenario: &Scenario, person: &Person, stage: Stage) -> Result<Done> {
    let mut hands = Hands::new(person);
    let mut done = Done { esc: vec![None; scenario.turns.len()], closed: Vec::new(), queued: vec![None; scenario.turns.len()] };
    ready(h, term, &mut hands)?;
    for (i, turn) in scenario.turns.iter().enumerate() {
        // A queued turn was typed during the one before it and starts by itself when that one ends.
        let followers = if turn.queued { 0 } else { scenario.turns[i + 1..].iter().take_while(|t| t.queued).count() };
        if !turn.queued {
            person.busy(true);
        }
        if turn.restart {
            // Long enough for kairosd to have read and written the turn before.
            sleep(Duration::from_secs(6));
            (stage.restart)()?;
            sleep(Duration::from_secs(4));
        }
        if turn.reopen {
            person.busy(false);
            let closing = now();
            // Ctrl+C twice, the way out every one of them takes. A terminal whose program has gone refuses the second
            // on Mac and Windows.
            for _ in 0..2 {
                if term.exited() {
                    break;
                }
                let _ = term.send("\x03");
                sleep(Duration::from_millis(400));
            }
            let until = Instant::now() + Duration::from_secs(8);
            while !term.exited() && Instant::now() < until {
                sleep(Duration::from_millis(200));
            }
            term.kill();
            *term = (stage.reopen)()?;
            hands = Hands::new(person);
            ready(h, term, &mut hands)?;
            done.closed.push((closing, now()));
            person.busy(true);
        }
        if turn.fork {
            fork(term, person)?;
        }
        if !turn.queued {
            model.arm(i);
            term.type_text(turn.prompt)?;
            if !turn.paste.is_empty() {
                sleep(Duration::from_millis(400));
                term.paste(turn.paste)?;
                sleep(Duration::from_secs(1));
            }
            sleep(Duration::from_millis(400));
            person.busy(false);
            person.press();
            term.send(ENTER)?;
        }
        // The first of two queued prompts gets no answer of its own.
        if turn.queued && scenario.turns.get(i + 1).is_some_and(|t| t.queued) {
            continue;
        }
        let mut sent = followers == 0;
        // Codex in a VM takes over a minute before it sends the first prompt.
        let until = Instant::now() + Duration::from_secs(300);
        while !(model.said(i) || (turn.interrupt && model.stalled(i))) {
            if term.exited() {
                bail!("{} quit during turn {}", h.id, i + 1);
            }
            if Instant::now() > until {
                bail!("turn {} never finished. Screen:\n{}", i + 1, term.screen());
            }
            if !sent && model.waiting(i) {
                // The agent is still working: the person looks at what it did, thinks, types what comes next and sends it, twice.
                sent = true;
                for j in i + 1..=i + followers {
                    person.busy(true);
                    let began = now();
                    sleep(Duration::from_secs(9));
                    term.type_text(scenario.turns[j].prompt)?;
                    sleep(Duration::from_millis(400));
                    person.busy(false);
                    person.press();
                    done.queued[j] = Some((began, now()));
                    term.send(ENTER)?;
                }
            }
            let (screen, still) = hands.look(term, h.during)?;
            // Codex takes Enter for a line break when it was busy and got the keys all at once, like a paste.
            if h.id == "codex" && still > Duration::from_secs(20) && !screen.contains("Waiting for startup") {
                println!("lab: turn {}: Codex didn't send it, pressed Enter again", i + 1);
                person.press();
                term.send(ENTER)?;
                hands.since = Instant::now();
            }
            sleep(Duration::from_millis(200));
        }
        if followers > 0 {
            model.arm(i + followers);
            continue;
        }
        if turn.interrupt {
            // Watching it work for a bit, then giving up on it.
            sleep(Duration::from_secs(3));
            done.esc[i] = Some(now());
            person.press();
            term.send(ESC)?;
            // OpenCode wants a second press. Claude Code takes one, and a second would open its rewind list.
            let until = Instant::now() + Duration::from_secs(3);
            while Instant::now() < until {
                sleep(Duration::from_millis(300));
                if term.screen().contains("again to interrupt") {
                    person.press();
                    term.send(ESC)?;
                    break;
                }
            }
            // Back at the prompt once the screen holds still.
            let until = Instant::now() + Duration::from_secs(20);
            while hands.look(term, &[])?.1 < Duration::from_secs(2) && Instant::now() < until {
                sleep(Duration::from_millis(200));
            }
        }
        // Reading the reply.
        person.busy(true);
        sleep(Duration::from_secs(4));
    }
    Ok(done)
}

/// OpenCode's /fork, whose first choice is the whole session.
fn fork(term: &mut Term, person: &Person) -> Result<()> {
    let shows = |term: &Term, what: &str, there: bool| -> Result<()> {
        let until = Instant::now() + Duration::from_secs(20);
        while term.screen().contains(what) != there {
            if Instant::now() > until {
                bail!("forking: {what:?} should {}be on screen. Screen:\n{}", if there { "" } else { "not " }, term.screen());
            }
            sleep(Duration::from_millis(200));
        }
        Ok(())
    };
    term.type_text("/fork")?;
    sleep(Duration::from_secs(1));
    person.press();
    term.send(ENTER)?;
    shows(term, "Full session", true)?;
    sleep(Duration::from_secs(1));
    person.press();
    term.send(ENTER)?;
    shows(term, "Full session", false)?;
    sleep(Duration::from_secs(3));
    Ok(())
}

fn events(kd: &Path) -> Result<Vec<Value>> {
    let mut files: Vec<PathBuf> = fs::read_dir(kd)?.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    files.retain(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("events-") && n.ends_with(".jsonl")));
    files.sort();
    let mut out = Vec::new();
    for f in files {
        for line in fs::read_to_string(f)?.lines() {
            let mut e: Value = serde_json::from_str(line).context("an event line that is not JSON")?;
            if let Some(o) = e.as_object_mut() {
                o.remove("prev");
                o.remove("hash");
            }
            out.push(e);
        }
    }
    Ok(out)
}

fn differ(problems: &mut Vec<String>, turn: usize, what: &str, got: &Value, want: Value) {
    if *got != want {
        problems.push(format!("turn {turn}: {what} is {got}, the script says {want}"));
    }
}

/// The first kairosd that hashes prompts.
const HASHES_FROM: &str = "0.1.32";

/// A prompt's text_hash is what kairosd's own key makes of the prompt's text, so a reveal can check the text later. A
/// pasted prompt only has to carry one, since a harness can keep a paste apart from what was typed.
fn hashes(kd: &Path, kairosd: &str, mine: &[Value], scenario: &Scenario) -> Vec<String> {
    let Some(secret) = fs::read(kd.join("prompts.key")).ok().and_then(|b| <[u8; 32]>::try_from(b).ok()) else {
        return if older(kairosd, HASHES_FROM) { Vec::new() } else { vec!["kairosd made no prompts.key".into()] };
    };
    let mut problems = Vec::new();
    for (i, (e, turn)) in mine.iter().filter(|e| e["kind"] == "prompt").zip(&scenario.turns).enumerate() {
        let got = &e["text_hash"];
        let key = session_key(&secret, e["session"].as_str().unwrap_or_default());
        if turn.paste.is_empty() {
            differ(&mut problems, i + 1, "prompt.text_hash", got, json!(hash_with(&key, &digest(turn.prompt))));
        } else if !got.as_str().is_some_and(|h| h.len() == 32 && h.bytes().all(|b| b.is_ascii_hexdigit())) {
            problems.push(format!("turn {}: prompt.text_hash is {got}", i + 1));
        }
    }
    problems
}

/// Compares what Kairos recorded with what the script did, and the script with what is on disk.
/// A person watching the terminal the whole session: from the first prompt to the last reply the window in front is an
/// agent in a terminal, in the project.
/// While the harness is closed the terminal really is a plain terminal, and kairosd looks at the window every few seconds.
fn front(all: &[Value], harness: &str, class: &str, project: Option<&str>, closed: &[(f64, f64)]) -> Vec<String> {
    const LOOKS: f64 = 5.0;
    let of = |kind: &str| -> Vec<f64> { all.iter().filter(|e| e["harness"] == harness && e["kind"] == kind).filter_map(|e| e["ts"].as_f64()).collect() };
    let (Some(&from), Some(&to)) = (of("prompt").first(), of("reply_done").last()) else {
        return Vec::new();
    };
    let want = (json!(class), json!(project));
    let mut problems = Vec::new();
    let mut before = None;
    let focus: Vec<(f64, (Value, Value))> =
        all.iter().filter(|e| e["kind"] == "focus").map(|e| {
        // macOS gives no window titles, so T3 Code's window names no project there (0.1.62).
        let nameless = cfg!(target_os = "macos") && e["app"] == "t3_code" && e["project"].is_null();
        (e["ts"].as_f64().unwrap_or(0.0), (e["class"].clone(), if nameless { json!(project) } else { e["project"].clone() }))
    }).collect();
    // An app's window learns its project from the app's log, which kairosd reads every few seconds: in a new session
    // that is the first prompt.
    let from = if class == "agent_app" { from + LOOKS } else { from };
    for (ts, seen) in &focus {
        let away = closed.iter().any(|&(a, b)| (a..=b + LOOKS).contains(ts));
        if *ts <= from {
            before = Some(seen.clone());
        } else if *ts <= to && *seen != want && !away {
            problems.push(format!("{:.1} s after the first prompt the window in front became {} in project {}", ts - from, seen.0, seen.1));
        }
    }
    for &(_, back) in closed {
        match focus.iter().rev().find(|(ts, _)| *ts <= back + LOOKS) {
            Some((_, seen)) if *seen == want => {}
            seen => problems.push(format!("{LOOKS} s after the harness was opened again the window in front was {seen:?}, not {class} in proj")),
        }
    }
    match before {
        Some(seen) if seen == want => {}
        Some(seen) => problems.push(format!("at the first prompt the window in front was {} in project {}, not {class} in proj", seen.0, seen.1)),
        None => problems.push("Kairos reported no window before the first prompt".to_string()),
    }
    problems
}

/// `version` is the harness's, when the lab knows which one runs (an app brings its own).
fn check(h: &Harness, version: Option<&str>, kairosd: &str, scenario: &Scenario, esc: &[Option<f64>], all: &[Value], project: &Path) -> Result<Vec<String>> {
    check_with(h, version, kairosd, scenario, esc, all, project, None)
}

#[allow(clippy::too_many_arguments)]
fn check_with(
    h: &Harness,
    version: Option<&str>,
    kairosd: &str,
    scenario: &Scenario,
    esc: &[Option<f64>],
    all: &[Value],
    project: &Path,
    wsl: Option<&Wsl>,
) -> Result<Vec<String>> {
    let mine: Vec<&Value> = all.iter().filter(|e| e["harness"] == h.id).collect();
    let saves: Vec<&Value> = all.iter().filter(|e| e["kind"] == "file_save").collect();
    check_session_with(h, version, kairosd, scenario, esc, &mine, &saves, project, "proj", wsl)
}

/// One session's events (`mine`) against its script, and the file saves in its project, named `name` by Kairos.
#[allow(clippy::too_many_arguments)]
fn check_session(
    h: &Harness,
    version: Option<&str>,
    kairosd: &str,
    scenario: &Scenario,
    esc: &[Option<f64>],
    mine: &[&Value],
    saves: &[&Value],
    project: &Path,
    name: &str,
) -> Result<Vec<String>> {
    check_session_with(h, version, kairosd, scenario, esc, mine, saves, project, name, None)
}

#[allow(clippy::too_many_arguments)]
fn check_session_with(
    h: &Harness,
    version: Option<&str>,
    kairosd: &str,
    scenario: &Scenario,
    esc: &[Option<f64>],
    mine: &[&Value],
    saves: &[&Value],
    project: &Path,
    name: &str,
    wsl: Option<&Wsl>,
) -> Result<Vec<String>> {
    let marks = version.is_some_and(|v| h.marks(v));
    let mut problems = Vec::new();
    let files = scenario.files();
    for save in saves {
        for path in save["paths"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            if !files.contains_key(path) {
                problems.push(format!("file_save names {path}, a file the script never wrote"));
            }
        }
    }
    for (path, content) in files {
        let got = match wsl {
            Some(w) => wsl_read_file(w, &path).unwrap_or_default(),
            None => fs::read_to_string(project.join(&path)).unwrap_or_default(),
        };
        // Some agents on Windows (Copilot CLI) write the lines with Windows line endings.
        if got.replace("\r\n", "\n") != content {
            problems.push(format!("{path} on disk is not what the script wrote, so {} did not follow it", h.id));
        }
    }
    let log = if plain(scenario) {
        "init".to_string()
    } else if let Some(w) = wsl {
        wsl_run(&w.distro, &["git", "-C", &w.linux_project, "log", "--format=%H"])?
    } else {
        git(project, &["log", "--format=%H"])?
    };
    if log.lines().count() != 1 + scenario.commits() {
        problems.push(format!("the project has {} commits, the script makes {}", log.lines().count() - 1, scenario.commits()));
    }

    let mut turns: Vec<Vec<&Value>> = Vec::new();
    for e in mine.iter().copied() {
        if e["kind"] == "prompt" {
            turns.push(Vec::new());
        }
        match turns.last_mut() {
            Some(t) => t.push(e),
            None => problems.push(format!("a {} event came before any prompt", e["kind"])),
        }
    }
    if turns.len() != scenario.turns.len() {
        problems.push(format!("Kairos saw {} prompts, the lab typed {}", turns.len(), scenario.turns.len()));
    }
    for (i, (turn, got)) in scenario.turns.iter().zip(&turns).enumerate() {
        let (n, mut want) = (i + 1, turn.want());
        // A harness that steers answers the working turn and the prompts queued behind it in one reply, after the last.
        let lead = (0..=i).rev().find(|&j| !scenario.turns[j].queued).unwrap_or(0);
        let end = lead + scenario.turns[lead + 1..].iter().take_while(|t| t.queued).count();
        let steered = h.steers && end > lead;
        let reads_waits = |t: &Turn, w: &Want| {
            let reads = if h.reads_first { w.edits.len() - w.writes.len() } else { 0 };
            // Codex waits on its subagent with a call of its own.
            let waits = if h.id == "codex" { t.acts.iter().filter(|a| matches!(a, Act::Spawn { .. })).count() } else { 0 };
            reads + waits
        };
        let mut tools = want.tools + reads_waits(turn, &want);
        if steered {
            let group: Vec<(&Turn, Want)> = scenario.turns[lead..=end].iter().map(|t| (t, t.want())).collect();
            want.starts = if i == lead { usize::from(group.iter().any(|(_, w)| w.starts > 0)) } else { 0 };
            tools = group.iter().map(|(t, w)| w.tools + reads_waits(t, w)).sum();
            let mut paths: Vec<String> = group.iter().flat_map(|(_, w)| w.paths.clone()).collect();
            paths.sort();
            paths.dedup();
            want.files = paths.len();
        }
        let of = |kind: &str| got.iter().filter(|e| e["kind"] == kind).copied().collect::<Vec<_>>();
        // Claude Code and OpenCode run a subagent in the background and hand its report over once the turn has ended, so
        // the report wakes the agent for a turn of its own, with nothing left to do.
        let wakes = h.id == "claude-code" || (h.id == "opencode" && knows_wakes(kairosd));
        let woken = usize::from(wakes && turn.acts.iter().any(|a| matches!(a, Act::Spawn { .. })));
        let prompt = got[0];
        differ(&mut problems, n, "prompt.words", &prompt["words"], json!(want.prompt_words));
        differ(&mut problems, n, "prompt.pasted", &prompt["pasted"], json!(want.pasted));
        // Claude Code keeps what was pasted apart in its prompt history.
        if marks && want.paste_words > 0 {
            differ(&mut problems, n, "prompt.shape.marked", &prompt["shape"]["marked"], json!({ "pastes": 1, "words": want.paste_words }));
        }
        if let Some(v) = version {
            differ(&mut problems, n, "prompt.version", &prompt["version"], json!(v));
        }
        for e in got {
            let want = if e["kind"] == "agent_edit" { Some(name) } else { shown(scenario).map(|_| name) };
            differ(&mut problems, n, &format!("{}.project", e["kind"].as_str().unwrap_or("?")), &e["project"], json!(want));
        }
        problems.dedup();
        differ(&mut problems, n, "agent_start count", &json!(of("agent_start").len()), json!(want.starts + woken));
        let edits: Vec<Value> = of("agent_edit").iter().map(|e| json!([e["path"], e["added"], e["removed"]])).collect();
        // Pi logs a whole-file write without its lines, so Kairos can't tell a new file from one written over.
        let want_edits: Vec<_> = want.edits.iter().filter(|e| h.counts_writes || !want.writes.contains(e)).collect();
        differ(&mut problems, n, "agent edits [path, added, removed]", &json!(edits), json!(want_edits));
        let commits = of("agent_commit");
        differ(&mut problems, n, "agent_commit count", &json!(commits.len()), json!(want.commits));
        for c in commits {
            match c["sha"].as_str() {
                Some(sha) if log.lines().any(|l| l.starts_with(sha)) => {}
                sha => problems.push(format!("turn {n}: agent_commit sha {sha:?} is not a commit in the project")),
            }
        }
        let asks = of("answered");
        differ(&mut problems, n, "answered count", &json!(asks.len()), json!(if marks { want.asks } else { 0 }));
        for a in asks {
            differ(&mut problems, n, "answered.why", &a["why"], json!("permission"));
            let (asked, at) = (a["asked"].as_f64().unwrap_or(0.0), a["ts"].as_f64().unwrap_or(0.0));
            // The lab answers a second after the prompt comes up.
            if !(0.5..20.0).contains(&(at - asked)) {
                problems.push(format!("turn {n}: the answer came {:.1} s after the ask, the lab answered within a few seconds", at - asked));
            }
        }
        let done = of("reply_done");
        differ(&mut problems, n, "reply_done count", &json!(done.len()), json!(usize::from(!steered || i == end) + woken));
        if let (1, Some(w)) = (woken, done.get(1)) {
            differ(&mut problems, n, "wake reply_done.tools", &w["tools"], json!(0));
            differ(&mut problems, n, "wake reply_done.files_changed", &w["files_changed"], json!(0));
        }
        if let Some(d) = done.first() {
            // A subagent's report that reaches fx before its turn ends joins the turn, and the model has nothing to add to
            // it, so fx shows "Done." of its own. One that comes later starts a turn of its own.
            let joined = h.id == "fx" && turn.acts.iter().any(|a| matches!(a, Act::Spawn { .. })) && d["reply_words"] == json!(want.reply_words + 1);
            differ(&mut problems, n, "reply_done.reply_words", &d["reply_words"], json!(want.reply_words + usize::from(joined)));
            differ(&mut problems, n, "reply_done.tools", &d["tools"], json!(tools));
            differ(&mut problems, n, "reply_done.files_changed", &d["files_changed"], json!(want.files));
            if let Some(pressed) = esc.get(i).copied().flatten() {
                let off = d["ts"].as_f64().unwrap_or(0.0) - pressed;
                // Otherwise the turn ends at its last step, which came 3 s before Esc, in whole seconds.
                let fits = if h.writes_esc { (-1.5..3.0).contains(&off) } else { (-5.0..0.5).contains(&off) };
                if !fits {
                    problems.push(format!("turn {n}: the interrupted reply ended {off:.1} s from when Esc was pressed"));
                }
            }
            if got.last().map(|e| &e["kind"]) != Some(&json!("reply_done")) {
                problems.push(format!("turn {n}: something came after reply_done"));
            }
        }
    }
    Ok(problems)
}

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for e in fs::read_dir(from)? {
        let e = e?;
        if e.file_type()?.is_dir() {
            copy_dir(&e.path(), &to.join(e.file_name()))?;
        } else if let Err(err) = fs::copy(e.path(), to.join(e.file_name())) {
            // A harness still shutting down drops its lock files while they're copied.
            if err.kind() != std::io::ErrorKind::NotFound {
                return Err(err.into());
            }
        }
    }
    Ok(())
}

/// One run's folders: the home the harness and kairosd see, the project and kairosd's own folder.
struct Place {
    run: PathBuf,
    home: PathBuf,
    project: PathBuf,
    kd: PathBuf,
}

fn place(args: &Args, name: &str, version: &str, state: &[&str]) -> Result<Place> {
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let run = std::path::absolute(&args.work)?.join(format!("{name}-{version}-{stamp}"));
    // kairosd on Windows asks the system for the home folder, no variable moves it, so there the run uses the real one.
    let home = if args.real_home {
        if std::env::var_os("CI").is_none() {
            bail!("--real-home rewrites harness settings and sessions in this account's home, so it only runs in CI");
        }
        let home = PathBuf::from(std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).context("no home folder")?);
        // Every run starts as a first install, with nothing an earlier version left behind.
        for kept in state {
            let old = home.join(kept);
            let gone = if old.is_dir() { fs::remove_dir_all(&old) } else if old.is_file() { fs::remove_file(&old) } else { Ok(()) };
            if let Err(e) = gone {
                bail!("removing {}: {e}{}", old.display(), running());
            }
        }
        home
    } else {
        run.join("home")
    };
    let plain = args.scenario.ends_with("plain");
    let project = if plain {
        home.join("Documents").join("proj")
    } else if over::SCENARIOS.contains(&args.scenario.as_str()) {
        home.join("code").join("proj")
    } else {
        run.join("proj")
    };
    let kd = run.join("kd");
    for d in [&home, &kd] {
        fs::create_dir_all(d)?;
    }
    if plain {
        if project.exists() {
            fs::remove_dir_all(&project)?;
        }
        fs::create_dir_all(&project)?;
        // Open in VS Code, so its WakaTime plugin sends a heartbeat naming the folder.
        if args.scenario == "vscode-plain" {
            fs::write(project.join("notes.md"), "# notes\n")?;
        }
    } else {
        repo(&project)?;
    }
    Ok(Place { run, home, project, kd })
}

/// On Windows a file still open can't be removed: the programs running, the system's own left out.
fn running() -> String {
    if !cfg!(windows) {
        return String::new();
    }
    let list = "Get-Process | Where-Object { $_.Path -and $_.Path -notlike \"$env:SystemRoot\\*\" } | ForEach-Object { \"$($_.Id) $($_.Path)\" }";
    match Command::new("powershell").args(["-NoProfile", "-Command", list]).output() {
        Ok(o) => format!("\nrunning:\n{}", String::from_utf8_lossy(&o.stdout)),
        Err(_) => String::new(),
    }
}

/// The project Kairos names the agent's window and prompts after: none in a folder that is no project, where only the
/// agent's edits name one, unless VS Code has the folder open and its WakaTime plugin named it (0.1.39).
fn shown(scenario: &Scenario) -> Option<&'static str> {
    (scenario.name != "plain").then_some("proj")
}

/// Run in a folder with no git and no project file.
fn plain(scenario: &Scenario) -> bool {
    scenario.name.ends_with("plain")
}

/// A git repo with one commit, for the agent to work in.
fn repo(project: &Path) -> Result<()> {
    fs::create_dir_all(project)?;
    git(project, &["init", "-q", "-b", "main"])?;
    git(project, &["config", "user.name", "lab"])?;
    git(project, &["config", "user.email", "lab@example.invalid"])?;
    fs::write(project.join("README.md"), "# demo\n")?;
    git(project, &["add", "-A"])?;
    git(project, &["commit", "-q", "-m", "init"])?;
    Ok(())
}

/// kairosd for one run. It stops when the run ends, also when the run ends early on an error: one left running keeps the
/// local API port, and every run after it on that machine loses the editor's heartbeats.
pub struct Daemon(Child);

impl Daemon {
    pub fn stop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.stop();
    }
}

fn daemon(args: &Args, p: &Place) -> Result<Daemon> {
    daemon_with_home(args, p, &p.home)
}

fn daemon_with_home(args: &Args, p: &Place, home: &Path) -> Result<Daemon> {
    let log = |name: &str| OpenOptions::new().create(true).append(true).open(p.run.join(name));
    let mut daemon = Command::new(&args.kairosd);
    daemon.env("HOME", home).env("USERPROFILE", home).env("KAIROS_DIR", &p.kd);
    daemon.stdin(Stdio::null()).stdout(log("kairosd.out")?).stderr(log("kairosd.err")?);
    for k in STRAY_ENV {
        daemon.env_remove(k);
    }
    let mut child = daemon.spawn().context("starting kairosd")?;
    sleep(Duration::from_secs(1));
    if let Ok(Some(status)) = child.try_wait() {
        let err = fs::read_to_string(p.run.join("kairosd.err")).unwrap_or_default();
        bail!("kairosd quit right away ({status}): {}", err.lines().last().unwrap_or_default());
    }
    Ok(Daemon(child))
}

/// Keeps a good run for kairos-core's lab_samples test: what the harness wrote and what kairosd made of it.
fn sample(args: &Args, id: &str, harness: &str, version: &str, p: &Place, mine: &[Value]) -> Result<()> {
    let Some(save) = &args.save else { return Ok(()) };
    let dir = std::path::absolute(save)?.join(id).join(version).join(&args.scenario);
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
    }
    fs::create_dir_all(&dir)?;
    // OpenCode's database is 14 MB of mostly cache, so the store is kept packed, byte for byte as the harness left it.
    // Named without its drive, which tar on Windows takes for a host.
    let packed = Command::new("tar").args(["-czf", "store.tar.gz", "store"]).current_dir(&p.run).status()?;
    if !packed.success() {
        bail!("tar could not pack the sample's store");
    }
    fs::copy(p.run.join("store.tar.gz"), dir.join("store.tar.gz"))?;
    fs::remove_file(p.run.join("store.tar.gz"))?;
    let lines: String = mine.iter().map(|e| format!("{e}\n")).collect();
    fs::write(dir.join("events.jsonl"), lines)?;
    let about = json!({
        "harness": harness, "version": version, "scenario": args.scenario, "os": std::env::consts::OS,
        "home": p.home, "project": p.project, "kairosd": kairosd_version(&args.kairosd)?,
    });
    fs::write(dir.join("run.json"), serde_json::to_string_pretty(&about)?)?;
    Ok(())
}

/// Copies what the harness wrote next to the run, so a wrong event can be traced to the line it came from.
fn keep(p: &Place, stores: &[&str]) -> Result<()> {
    for store in stores {
        let (from, to) = (p.home.join(store), p.run.join("store").join(store));
        if from.is_dir() {
            copy_dir(&from, &to)?;
        } else if from.is_file() {
            fs::create_dir_all(to.parent().context("a store path with no folder")?)?;
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// The first kairosd that says when a queued OpenCode prompt was sent (credit_v13).
const SENT_FROM: &str = "0.1.47";

/// A candidate is a build of main, which keeps the version of the release before it until the bump.
fn knows_sent(kairosd: &str) -> bool {
    !older(kairosd, SENT_FROM) || std::env::var("CANDIDATE").is_ok_and(|c| !c.is_empty())
}

/// The first kairosd that reads OpenCode handing over a background subagent's report as a turn of its own.
const WAKES_FROM: &str = "0.1.57";

fn knows_wakes(kairosd: &str) -> bool {
    !older(kairosd, WAKES_FROM) || std::env::var("CANDIDATE").is_ok_and(|c| !c.is_empty())
}

/// What the events say about the prompts sent while the agent worked: when each arrived, and for OpenCode when it was
/// sent. `typed`: when the lab pressed Enter on each queued turn. The second list says what was seen, for a harness the
/// lab only watches.
fn queued(h: &Harness, kairosd: &str, scenario: &Scenario, typed: &[Option<(f64, f64)>], mine: &[Value]) -> (Vec<String>, Vec<String>) {
    let (mut problems, mut notes) = (Vec::new(), Vec::new());
    let sends = h.id == "opencode" && knows_sent(kairosd);
    for (i, (e, turn)) in mine.iter().filter(|e| e["kind"] == "prompt").zip(&scenario.turns).enumerate() {
        let (n, ts, sent) = (i + 1, e["ts"].as_f64().unwrap_or(0.0), e["sent"].as_f64());
        let enter = typed[i].map(|t| t.1);
        if let Some(at) = enter {
            notes.push(format!(
                "turn {n}: the prompt arrived {:.1} s after Enter, sent {}",
                ts - at,
                sent.map_or("not said".to_string(), |s| format!("{:+.1} s from Enter", s - at)),
            ));
        }
        if !sends {
            continue;
        }
        match (turn.queued, sent, enter) {
            (true, Some(s), Some(at)) => {
                if (s - at).abs() > 3.0 {
                    problems.push(format!("turn {n}: prompt.sent is {:+.1} s from when the lab pressed Enter", s - at));
                }
                if ts <= s {
                    problems.push(format!("turn {n}: the prompt arrived {:.1} s after it was sent", ts - s));
                }
            }
            (true, None, _) => problems.push(format!("turn {n}: prompt.sent is missing, the lab sent it while the agent worked")),
            (false, Some(s), _) => problems.push(format!("turn {n}: prompt.sent is {s}, it was not queued")),
            _ => {}
        }
    }
    (problems, notes)
}

/// A bug the lab caught, listed without failing the run so the nightly stays quiet about it.
struct Known {
    /// Its number in BUGS.md.
    bug: u32,
    /// Empty for every harness, or one harness, or one harness at one version ("copilot-cli 1.0.108-0").
    harness: &'static str,
    /// The first release with the fix, empty while it is open.
    fixed: &'static str,
    /// Text in the problem.
    text: &'static str,
}

const KNOWN: &[Known] = &[
    Known { bug: 23, harness: "", fixed: "0.1.20", text: "\"inner\"" },
    Known { bug: 29, harness: "antigravity", fixed: "0.1.20", text: "credit came while nobody had touched anything" },
    Known { bug: 24, harness: "opencode-desktop", fixed: "0.1.20", text: "in project null" },
    Known { bug: 24, harness: "opencode-desktop", fixed: "0.1.20", text: "s the person spent reading and typing" },
    Known { bug: 32, harness: "t3code-opencode", fixed: "0.1.21", text: "Kairos saw 6 prompts, the lab typed 5" },
    Known { bug: 34, harness: "antigravity-ide", fixed: "0.1.21", text: "\"testing\" in project" },
    Known { bug: 34, harness: "antigravity-ide", fixed: "0.1.21", text: "credit came while nobody had touched anything" },
    Known { bug: 136, harness: "antigravity-ide", fixed: "0.1.45", text: "\"agent_app\" in project" },
    Known { bug: 45, harness: "copilot-cli", fixed: "0.1.24", text: "is 0, the script says" },
    Known { bug: 45, harness: "copilot-cli", fixed: "0.1.24", text: "something came after reply_done" },
    Known { bug: 50, harness: "vscode", fixed: "", text: "Kairos saw 0 prompts, the lab typed 5" },
    Known { bug: 51, harness: "copilot-cli 1.0.108-0", fixed: "", text: "is 0, the script says" },
    Known { bug: 51, harness: "copilot-cli 1.0.108-0", fixed: "", text: "something came after reply_done" },
    Known { bug: 51, harness: "copilot-cli 1.0.108-0", fixed: "", text: "the interrupted reply ended" },
    Known { bug: 51, harness: "copilot-cli 1.0.108-0", fixed: "", text: "credit came while nobody had touched anything" },
    Known { bug: 52, harness: "codex-app", fixed: "", text: "came with app null in front" },
    Known { bug: 53, harness: "qwen-code", fixed: "", text: "agent_commit count is 0" },
    Known { bug: 53, harness: "qwen-code", fixed: "", text: "reply_done.files_changed is" },
    Known { bug: 53, harness: "qwen-code", fixed: "", text: "prompt.words is" },
    Known { bug: 54, harness: "qwen-code", fixed: "", text: "window in front" },
    Known { bug: 54, harness: "qwen-code", fixed: "", text: "credit came while nobody had touched anything" },
    Known { bug: 54, harness: "qwen-code", fixed: "", text: "of credit was testing in project" },
    Known { bug: 55, harness: "gemini-cli", fixed: "", text: "Kairos saw" },
    Known { bug: 55, harness: "gemini-cli", fixed: "", text: "turn " },
    Known { bug: 56, harness: "codex", fixed: "0.1.26", text: "Kairos saw 16 prompts, the lab typed 11" },
    Known { bug: 63, harness: "freebuff", fixed: "0.1.30", text: "Kairos saw" },
];

fn kairosd_version(kairosd: &Path) -> Result<String> {
    let out = Command::new(kairosd).arg("--version").stdin(Stdio::null()).output().context("kairosd --version")?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.split_whitespace().nth(1).map(str::to_string).context("kairosd --version gave no version")
}

fn older(a: &str, b: &str) -> bool {
    let parts = |v: &str| v.split('.').map(|p| p.parse::<u32>().unwrap_or(0)).collect::<Vec<_>>();
    parts(a) < parts(b)
}

/// True when nothing but known bugs went wrong.
fn report(name: &str, version: &str, scenario: &Scenario, kairosd: &str, mine: &[Value], problems: &[String]) -> bool {
    for e in mine {
        println!("{e}");
    }
    let known = |p: &String| {
        let at = format!("{name} {version}");
        KNOWN.iter().find(|k| (k.harness.is_empty() || k.harness == name || k.harness == at) && (k.fixed.is_empty() || older(kairosd, k.fixed)) && p.contains(k.text))
    };
    // A known extra or missing prompt moves every turn after it, so those turns can't be checked.
    let shifted = problems.iter().any(|p| p.starts_with("Kairos saw") && known(p).is_some());
    let real: Vec<&String> = problems.iter().filter(|p| !shifted && known(p).is_none()).collect();
    if real.is_empty() {
        println!("PASS {name} {version} {}: {} events match the script", scenario.name, mine.len());
    } else {
        println!("FAIL {name} {version} {}:", scenario.name);
        for p in &real {
            println!("  {p}");
        }
    }
    for p in problems {
        if shifted && known(p).is_none() {
            println!("  after a known extra or missing prompt: {p}");
            continue;
        }
        match known(p) {
            Some(k) if k.fixed.is_empty() => println!("  known open bug #{}: {p}", k.bug),
            Some(k) => println!("  known bug #{} in kairosd {kairosd}, fixed in {}: {p}", k.bug, k.fixed),
            None => {}
        }
    }
    real.is_empty()
}

/// Only the scripted model, for driving a harness by hand: each turn is armed once the one before has its answer.
fn serve(project: &str) -> Result<bool> {
    let scenario = Arc::new(scenario::basic());
    let model = Model::start(scenario.clone(), std::path::absolute(project)?)?;
    println!("{}", model.port);
    for i in 0..scenario.turns.len() {
        model.arm(i);
        while !model.said(i) && !model.stalled(i) {
            sleep(Duration::from_millis(200));
        }
        eprintln!("lab: turn {} answered", i + 1);
    }
    Ok(true)
}

/// The harness started the way a person starts it in a terminal.
/// What the Codex app does when a person archives a thread and opens it again later: the rollout moves out of the sessions
/// folder and comes back with a new modified time (#56). Apart long enough for kairosd to see it gone.
fn archive_and_back(bin: &Path, project: &Path, home: &Path) -> Result<()> {
    let (mut dirs, mut rollouts) = (vec![home.join(".codex").join("sessions")], Vec::new());
    while let Some(dir) = dirs.pop() {
        for e in fs::read_dir(&dir)?.flatten() {
            let p = e.path();
            if p.is_dir() {
                dirs.push(p);
            } else if p.extension().is_some_and(|x| x == "jsonl") {
                rollouts.push(p);
            }
        }
    }
    let newest = rollouts.into_iter().max_by_key(|p| fs::metadata(p).and_then(|m| m.modified()).ok()).context("Codex left no session")?;
    let stem = newest.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let id = stem.get(stem.len().saturating_sub(36)..).unwrap_or_default();
    for step in ["archive", "unarchive"] {
        let mut cmd = Command::new(bin);
        cmd.args([step, id]).current_dir(project).env("HOME", home).env("USERPROFILE", home).stdin(Stdio::null());
        for k in STRAY_ENV {
            cmd.env_remove(k);
        }
        let out = cmd.output().with_context(|| format!("codex {step}"))?;
        if !out.status.success() {
            bail!("codex {step} {id} failed: {}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        }
        sleep(Duration::from_secs(7));
    }
    Ok(())
}

struct Wsl {
    distro: String,
    linux_home: String,
    linux_project: String,
    linux_bin: String,
}

impl Drop for Wsl {
    fn drop(&mut self) {
        let _ = Command::new("wsl.exe").args(["--terminate", &self.distro]).stdin(Stdio::null()).output();
    }
}

fn wsl_cmd(distro: &str, args: &[&str]) -> Command {
    let mut cmd = Command::new("wsl.exe");
    cmd.arg("-d").arg(distro).arg("--").args(args).stdin(Stdio::null());
    cmd
}

fn wsl_run(distro: &str, args: &[&str]) -> Result<String> {
    let out = wsl_cmd(distro, args).output().with_context(|| format!("wsl {args:?}"))?;
    if !out.status.success() {
        bail!("wsl {args:?} failed ({}): {}{}", out.status, String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn wsl_sh(distro: &str, script: &str, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("wsl.exe");
    cmd.arg("-d").arg(distro).arg("--").args(["sh", "-s", "--"]).args(args);
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().with_context(|| format!("wsl sh {args:?}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(script.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("wsl sh {args:?} failed ({}): {}{}", out.status, String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn wsl_distro() -> Result<String> {
    let out = Command::new("wsl.exe").args(["-l", "-q"]).env("WSL_UTF8", "1").stdin(Stdio::null()).output().context("wsl.exe -l -q")?;
    if !out.status.success() {
        bail!("wsl.exe -l -q failed ({}): {}", out.status, String::from_utf8_lossy(&out.stderr));
    }
    let text = if out.stdout.contains(&0) {
        String::from_utf16_lossy(&out.stdout.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>())
    } else {
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    text.lines()
        .map(|l| l.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}'))
        .find(|l| !l.is_empty())
        .map(String::from)
        .context("no WSL distro installed")
}

fn wsl_read_file(w: &Wsl, rel: &str) -> Result<String> {
    let path = format!("{}/{}", w.linux_project.trim_end_matches('/'), rel.trim_start_matches('/'));
    let out = wsl_cmd(&w.distro, &["cat", &path]).output().with_context(|| format!("wsl cat {path}"))?;
    if !out.status.success() {
        bail!("wsl cat {path} failed");
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn tools_dir(root: &Path) -> Result<PathBuf> {
    match std::env::var_os("LAB_TOOLS").filter(|v| !v.is_empty()) {
        Some(dir) => Ok(std::path::absolute(dir)?),
        None => Ok(root.join("tools")),
    }
}

/// Codex's Linux build, with its version.
fn linux_codex(h: &Harness, args: &Args, root: &Path) -> Result<(PathBuf, String)> {
    let version = if args.version == "latest" || args.version.ends_with(".x") { h.newest(&args.version)? } else { args.version.clone() };
    let dir = tools_dir(root)?.join(format!("{}-linux-{version}", h.id));
    fs::create_dir_all(&dir)?;
    let archive = dir.join("codex-package.tar.gz");
    let url = format!("https://github.com/openai/codex/releases/download/rust-v{version}/codex-package-x86_64-unknown-linux-musl.tar.gz");
    if !archive.exists() {
        harness::output(harness::github(&url).args(["-o"]).arg(&archive)).with_context(|| url.clone())?;
    }
    Ok((archive, version))
}

fn linux_antigravity(args: &Args, root: &Path) -> Result<(PathBuf, String)> {
    let manifest = harness::antigravity_manifest_for("linux", "amd64")?;
    let version = manifest["version"].as_str().filter(|v| !v.is_empty()).context("agy's manifest has no version")?.to_string();
    if args.version != "latest" && args.version != version {
        bail!("Google only hands out the newest agy, {version}, not {}", args.version);
    }
    let url = manifest["url"].as_str().context("agy's manifest has no url")?;
    let dir = tools_dir(root)?.join(format!("antigravity-linux-{version}"));
    fs::create_dir_all(&dir)?;
    let archive = dir.join("agy.tar.gz");
    if !archive.exists() {
        harness::output(Command::new("curl").args(["-fsSL", "--retry", "3", "-o"]).arg(&archive).arg(url)).with_context(|| url.to_string())?;
    }
    Ok((archive, version))
}

fn wsl_setup(h: &Harness, args: &Args, root: &Path) -> Result<(Wsl, Place, String)> {
    let distro = wsl_distro()?;
    let (archive, version) = if h.id == "antigravity" { linux_antigravity(args, root)? } else { linux_codex(h, args, root)? };
    let linux_home = if args.scenario == "wsl-ssh" { over::WSL_HOME.into() } else { wsl_sh(&distro, "printf '%s' \"$HOME\"", &[])? };
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let run = root.join(format!("{}-{version}-{stamp}-wsl", h.id));
    let kd = run.join("kd");
    fs::create_dir_all(&kd)?;
    let linux_project = format!("{linux_home}/kairos-lab/{}-{version}-{stamp}/proj", h.id);
    let win_home = PathBuf::from(format!(r"\\wsl$\{distro}{}", linux_home.replace('/', r"\")));
    let win_project = PathBuf::from(format!(r"\\wsl$\{distro}{}", linux_project.replace('/', r"\")));
    let archive_win = archive.to_string_lossy().replace('\\', "/");
    let archive_linux = wsl_run(&distro, &["wslpath", "-u", &archive_win])?;
    let (linux_bin_dir, linux_bin, install, init) = if h.id == "antigravity" {
        let dir = format!("{linux_home}/.kairos-lab/antigravity-{version}");
        let bin = format!("{dir}/agy");
        let install = r#"set -eu
mkdir -p "$1"
rm -rf "$1"/*
tar -xzf "$2" -C "$1" antigravity
mv "$1/antigravity" "$1/agy"
chmod +x "$1/agy"
"$1/agy" --version"#;
        let init = r#"set -eu
rm -rf "$2/.gemini/antigravity-cli"
mkdir -p "$2/.gemini/antigravity-cli" "$1"
cd "$1"
git init -q -b main
git config user.name lab
git config user.email lab@example.invalid
printf '# demo\n' > README.md
git add -A
git commit -q -m init"#;
        (dir, bin, install, init)
    } else {
        let dir = format!("{linux_home}/.kairos-lab/codex-{version}");
        let bin = format!("{dir}/bin/codex");
        let install = r#"set -eu
mkdir -p "$1"
rm -rf "$1"/*
tar -xzf "$2" -C "$1"
chmod +x "$1/bin/"*
"$1/bin/codex" --version"#;
        let init = r#"set -eu
rm -rf "$2/.codex"
mkdir -p "$2/.codex" "$1"
cd "$1"
git init -q -b main
git config user.name lab
git config user.email lab@example.invalid
printf '# demo\n' > README.md
git add -A
git commit -q -m init"#;
        (dir, bin, install, init)
    };
    let reported = wsl_sh(&distro, install, &[&linux_bin_dir, &archive_linux])?;
    wsl_sh(&distro, init, &[&linux_project, &linux_home])?;
    let wslpath = wsl_run(&distro, &["wslpath", "-w", &linux_home]).unwrap_or_default();
    eprintln!(
        "lab: wsl distro={distro} linux_home={linux_home} win_home={} win_home_exists={} wslpath={wslpath}",
        win_home.display(),
        win_home.is_dir(),
    );
    eprintln!("lab: wsl {}={linux_bin} version={reported}", h.bin);
    let w = Wsl { distro, linux_home, linux_project, linux_bin };
    let p = Place { run, home: win_home, project: win_project, kd };
    Ok((w, p, version))
}

fn wsl_archive_and_back(w: &Wsl) -> Result<()> {
    let find = r#"find "$1/.codex/sessions" -name '*.jsonl' -printf '%T@ %f\n' | sort -n | tail -n 1 | cut -d' ' -f2-"#;
    let file = wsl_sh(&w.distro, find, &[&w.linux_home]).context("finding Codex session in WSL")?;
    let stem = file.strip_suffix(".jsonl").unwrap_or(&file);
    let id = stem.get(stem.len().saturating_sub(36)..).unwrap_or_default();
    if id.is_empty() {
        bail!("Codex left no session in WSL");
    }
    for step in ["archive", "unarchive"] {
        let out = Command::new("wsl.exe")
            .args(["-d", &w.distro, "--cd", &w.linux_project, "--", "env", &format!("HOME={}", w.linux_home), &w.linux_bin, step, id])
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("wsl codex {step}"))?;
        if !out.status.success() {
            bail!("wsl codex {step} {id} failed: {}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        }
        sleep(Duration::from_secs(7));
    }
    Ok(())
}

fn wsl_command(w: &Wsl, args: &[String], run: &Path, env: &[(String, String)]) -> CommandBuilder {
    let mut cmd = CommandBuilder::new("wsl.exe");
    cmd.args(["-d", &w.distro, "--cd", &w.linux_project, "--", "env"]);
    cmd.arg(format!("HOME={}", w.linux_home));
    for (k, v) in env {
        cmd.arg(format!("{k}={v}"));
    }
    cmd.arg("TERM=xterm-256color");
    cmd.arg(&w.linux_bin);
    cmd.args(args);
    cmd.cwd(run);
    cmd
}

fn wsl_keep(w: &Wsl, run: &Path, stores: &[&str]) -> Result<()> {
    let to_win = run.join("store");
    fs::create_dir_all(&to_win)?;
    let to_linux = wsl_run(&w.distro, &["wslpath", "-u", &to_win.to_string_lossy().replace('\\', "/")])?;
    for store in stores {
        let script = r#"if [ -e "$3/$1" ]; then mkdir -p "$2/$(dirname "$1")" && cp -rL "$3/$1" "$2/$(dirname "$1")/"; fi"#;
        wsl_sh(&w.distro, script, &[store, &to_linux, &w.linux_home])?;
    }
    Ok(())
}

fn command(bin: &Path, args: &[String], project: &Path, home: &Path, env: &[(String, String)]) -> CommandBuilder {
    // npm's launchers on Windows are batch files, which only cmd can start.
    let mut cmd = if bin.extension().is_some_and(|e| e == "cmd") {
        let mut cmd = CommandBuilder::new("cmd.exe");
        cmd.arg("/c");
        cmd.arg(bin);
        cmd
    } else {
        CommandBuilder::new(bin)
    };
    cmd.args(args);
    cmd.cwd(project);
    cmd.env("HOME", home);
    cmd.env("USERPROFILE", home);
    cmd.env("TERM", "xterm-256color");
    for k in STRAY_ENV {
        cmd.env_remove(k);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd
}

/// A person starts on the agent once it's up in their terminal. Kairos sees the new program a moment later (up to 15 s
/// when the window stays in front), and keys pressed before that count for whatever ran there first, the lab itself
/// here. Gives when Kairos saw it, or nothing after 30 s: the checks say what Kairos saw.
fn wait_focus(kd: &Path, class: &str, project: Option<&str>, since: f64) -> Result<Option<f64>> {
    let until = Instant::now() + Duration::from_secs(30);
    while Instant::now() < until {
        let seen = events(kd)?.iter().find_map(|e| {
            let ts = e["ts"].as_f64().filter(|&t| t >= since)?;
            (e["kind"] == "focus" && e["class"] == class && e["project"] == json!(project)).then_some(ts)
        });
        if seen.is_some() {
            return Ok(seen);
        }
        sleep(Duration::from_millis(300));
    }
    Ok(None)
}

fn run() -> Result<bool> {
    if std::env::args().nth(1).as_deref() == Some("pane") {
        let mut words = std::env::args().skip(2);
        let (Some(port), Some(away)) = (words.next(), words.next()) else { bail!("usage: lab pane <port> <folder> [editor]") };
        return pane::serve(&port, &away, words.next().as_deref() == Some("editor"));
    }
    if std::env::args().nth(1).as_deref() == Some("model") {
        return serve(&std::env::args().nth(2).context("usage: lab model <project folder>")?);
    }
    if std::env::args().nth(1).as_deref() == Some("credit") {
        credit::show(Path::new(&std::env::args().nth(2).context("usage: lab credit <kairosd folder>")?))?;
        return Ok(true);
    }
    let args = args()?;
    fs::create_dir_all(&args.work)?;
    // A run takes a few minutes. One that hangs fails by itself instead of taking the machine's whole report with it.
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(15 * 60));
        eprintln!("lab: still running after 15 minutes, gave up");
        std::process::exit(2);
    });
    if let Some(app) = app::find(&args.harness) {
        return app::run(app, &args);
    }
    let h = harness::find(&args.harness)?;
    if cfg!(windows) && h.id == "opencode" && args.version.starts_with("1.") {
        println!("SKIP {} {} {}: OpenCode 1.x never finishes a turn on Windows here (BUGS #111)", h.id, args.version, args.scenario);
        return Ok(true);
    }
    if cfg!(windows) && h.id == "fx" {
        println!("SKIP fx {} {}: no Windows build", args.version, args.scenario);
        return Ok(true);
    }
    if args.scenario == "remote-control" {
        return remote::control(h, &args);
    }
    if args.scenario == "fork" && h.id != "opencode" {
        bail!("the fork scenario only knows OpenCode's /fork, not {}", h.id);
    }
    if args.scenario == "two" {
        return two::run(h, &args);
    }
    let in_wsl = ["wsl", "wsl-ssh"].contains(&args.scenario.as_str());
    if in_wsl {
        if !cfg!(windows) {
            println!("SKIP {} {} {}: WSL only runs on Windows", h.id, args.version, args.scenario);
            return Ok(true);
        }
        if h.id != "codex" && h.id != "antigravity" {
            bail!("the wsl scenario only supports codex and antigravity, not {}", h.id);
        }
    }
    // Runs the agent in a pane of tmux or screen, whose server runs it away from the window.
    let mux = ["tmux", "screen"].into_iter().find(|m| args.scenario == *m);
    // Runs it in VS Code's own terminal, in VS Code's window.
    let in_editor = ["vscode", "vscode-plain"].contains(&args.scenario.as_str());
    // The agent runs on a server.
    let over = over::SCENARIOS.into_iter().find(|s| args.scenario == *s);
    let vm = over.is_some() && cfg!(target_os = "macos");
    if over.is_some() && (cfg!(windows) != in_wsl || vm && h.id != "codex") {
        println!("SKIP {} {} {}: no such server for it here", h.id, args.version, args.scenario);
        return Ok(true);
    }
    if !["basic", "plain", "sdk", "queued", "subagent", "fork", "wsl"].contains(&args.scenario.as_str()) && mux.is_none() && !in_editor && over.is_none() {
        bail!("no scenario {:?}, the lab knows basic, plain, sdk, queued, subagent, fork, two, tmux, screen, vscode, vscode-plain and wsl", args.scenario);
    }
    if in_editor && !args.window {
        bail!("the vscode scenario runs the agent in VS Code's window, so it needs --window");
    }
    if let Some(m) = mux {
        if cfg!(windows) || Command::new("sh").args(["-c", &format!("command -v {m}")]).output().map_or(true, |o| !o.status.success()) {
            println!("SKIP {} {m}: no {m} here", h.id);
            return Ok(true);
        }
    }
    let root = std::path::absolute(&args.work)?;
    let tools = tools_dir(&root)?;
    let (wsl, bin, version, p) = if in_wsl {
        let (w, p, version) = wsl_setup(h, &args, &root)?;
        let bin = PathBuf::from(&w.linux_bin);
        (Some(w), bin, version, p)
    } else {
        let (bin, version) = if vm {
            let (archive, version) = linux_codex(h, &args, &root)?;
            let dir = archive.with_file_name("package");
            fs::create_dir_all(&dir)?;
            harness::output(Command::new("tar").arg("-xzf").arg(&archive).arg("-C").arg(&dir))?;
            (dir.join("bin").join("codex"), version)
        } else {
            h.install(&args.version, &tools)?
        };
        let p = place(&args, h.id, &version, h.state)?;
        (None, bin, version, p)
    };
    let Place { run, home, project, kd } = &p;

    let mut scenario = if args.scenario.ends_with("plain") {
        scenario::plain()
    } else if args.scenario == "queued" {
        scenario::queued()
    } else if args.scenario == "subagent" {
        scenario::subagent()
    } else if args.scenario == "fork" {
        scenario::fork()
    } else {
        scenario::basic()
    };
    if let Some(m) = mux {
        scenario.name = m;
    }
    if in_editor {
        scenario.name = if args.scenario == "vscode" { "vscode" } else { "vscode-plain" };
    }
    if args.scenario == "sdk" {
        scenario.name = "sdk";
    }
    if in_wsl {
        scenario.name = "wsl";
    }
    if let Some(name) = over {
        scenario.name = name;
    }
    if args.quick {
        scenario.turns.truncate(3);
        scenario.turns.iter_mut().for_each(|t| t.wait = 0);
    }
    let scenario = Arc::new(scenario);
    let model_project = wsl.as_ref().map_or_else(|| project.clone(), |w| PathBuf::from(&w.linux_project));
    let model_addr = if in_wsl { "0.0.0.0:0" } else { "127.0.0.1:0" };
    let model = Model::start_on(model_addr, scenario.clone(), model_project)?.reads_first(h.reads_first).renames_calls(h.renames_calls);
    // The VM's name for this side. agy only allows plain HTTP gateway URLs to loopback, so in WSL2 NAT a relay forwards
    // 127.0.0.1:<port> inside the distro to the Windows host gateway.
    let host = if vm {
        "192.168.5.2".to_string()
    } else if let Some(w) = &wsl {
        let relay = r#"set -eu
port=$1
if curl -sS -m 1 "http://127.0.0.1:$port/" >/dev/null 2>&1; then
  printf 127.0.0.1
  exit 0
fi
host=$(ip route show default 2>/dev/null | awk '{print $3; exit}')
[ -n "$host" ] || host=$(awk '/^nameserver/ {print $2; exit}' /etc/resolv.conf)
[ -n "$host" ] || { echo "no WSL host gateway" >&2; exit 1; }
nohup python3 -c '
import socket, sys, threading
p, h = int(sys.argv[1]), sys.argv[2]
def pipe(a, b):
    try:
        while (d := a.recv(65536)):
            b.sendall(d)
    except OSError:
        pass
    try:
        b.shutdown(socket.SHUT_WR)
    except OSError:
        pass
def handle(c):
    try:
        u = socket.create_connection((h, p))
    except OSError:
        c.close()
        return
    t = threading.Thread(target=pipe, args=(c, u), daemon=True)
    t.start()
    pipe(u, c)
    t.join()
    c.close()
    u.close()
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", p))
s.listen(64)
while True:
    c, _ = s.accept()
    threading.Thread(target=handle, args=(c,), daemon=True).start()
' "$port" "$host" </dev/null >/dev/null 2>&1 &
for _ in $(seq 30); do
  curl -sS -m 1 "http://127.0.0.1:$port/" >/dev/null 2>&1 && break
  sleep 0.1
done
curl -sS -m 2 "http://127.0.0.1:$port/" >/dev/null
printf 127.0.0.1"#;
        wsl_sh(&w.distro, relay, &[&model.port.to_string()])?
    } else {
        "127.0.0.1".to_string()
    };
    let url = format!("http://{host}:{}", model.port);
    eprintln!("lab: model url={url}");
    eprintln!("lab: {} {version}, scenario {}, run folder {}", h.id, scenario.name, run.display());

    let code = if in_editor { Some(app::Editor::install(&tools)?) } else { None };
    let person = if args.quick { Person::here() } else { Person::new(args.window)? };
    let server = over.map(|_| over::Server::start(run, home, wsl.as_ref().map(|w| w.distro.as_str()))).transpose()?;
    if let Some(s) = &server {
        s.set_up(&args.scenario, &args.kairosd, kd)?;
    }
    let daemon_home = if in_wsl {
        std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(|| run.join("win-home"))
    } else if server.is_some() {
        fs::create_dir_all(run.join("laptop"))?;
        run.join("laptop")
    } else {
        home.clone()
    };
    let start = || daemon_with_home(&args, &p, &daemon_home);
    let mut daemon = start()?;
    sleep(Duration::from_secs(2));

    let prepare_project = wsl.as_ref().map(|w| Path::new(&w.linux_project)).unwrap_or(project.as_path());
    let mut launch = (h.prepare)(home, prepare_project, &url, &version)?;
    // Claude Code typed in, but marked as driven by a program, the way some people set it up (BUGS #143).
    if args.scenario == "sdk" {
        launch.env.push(("CLAUDE_CODE_ENTRYPOINT".into(), "sdk-cli".into()));
    }
    let panes = pane::Panes::listen()?;
    let mut editor = match &code {
        Some(exe) => Some(app::Editor::open(exe, &args, &p, &url, panes.port)?),
        None => None,
    };
    // The run's own server.
    let sock = format!("lab-{}", std::process::id());
    let conf = run.join("mux.conf");
    match mux {
        Some("tmux") => fs::write(&conf, "set -g status off\nset -sg escape-time 0\n")?,
        Some(_) => fs::write(&conf, "startup_message off\nmaptimeout 0\n")?,
        None => {}
    }
    // TITLES in lab.yml: the window shows the title the agent sets, as a person's terminal would.
    let titles = std::env::var("TITLES").is_ok_and(|v| !v.is_empty());
    // Windows knows a WSL terminal by its window and title alone, so on a desktop it gets a window of its own, like a
    // person's, instead of the window the lab was started from (BUGS #173).
    let away = std::env::temp_dir().join(format!("lab-away-{}", std::process::id()));
    let own_window = in_wsl && args.window && cfg!(windows);
    if own_window {
        fs::create_dir_all(&away)?;
    }
    let mut open = |args: &[String], raw: &str| -> Result<Term> {
        if let Some(w) = &wsl {
            let cmd = match (&server, over) {
                (Some(server), Some(over)) => {
                    let mut cmd = server.command(over, &w.linux_bin, args, &w.linux_project, &launch.env)?;
                    cmd.cwd(run);
                    cmd
                }
                _ => wsl_command(w, args, run, &launch.env),
            };
            if own_window {
                let mut pane = pane::Pane::open(run, &away)?;
                pane::raise(&pane.window)?;
                return pane.start_titled(&cmd, &run.join(raw));
            }
            return Term::spawn_titled(cmd, &run.join(raw));
        }
        if let (Some(server), Some(over)) = (&server, over) {
            return Term::spawn(server.command(over, &bin.to_string_lossy(), args, &project.to_string_lossy(), &launch.env)?, &run.join(raw));
        }
        if let Some(editor) = editor.as_mut() {
            // A new terminal in the editor, and the agent typed into it.
            let mut pane = editor.terminal(&panes)?;
            return pane.start(&command(&bin, args, project, home, &launch.env), &run.join(raw));
        }
        let Some(m) = mux else {
            let cmd = command(&bin, args, project, home, &launch.env);
            return if titles { Term::spawn_titled(cmd, &run.join(raw)) } else { Term::spawn(cmd, &run.join(raw)) };
        };
        let mut all: Vec<String> = if m == "tmux" {
            vec!["-L".into(), sock.clone(), "-f".into(), conf.to_string_lossy().into(), "new-session".into(), "--".into()]
        } else {
            vec!["-S".into(), sock.clone(), "-c".into(), conf.to_string_lossy().into()]
        };
        all.push(bin.to_string_lossy().into());
        all.extend(args.iter().cloned());
        let mut cmd = command(Path::new(m), &all, project, home, &launch.env);
        cmd.env_remove("TMUX");
        cmd.env_remove("STY");
        Term::spawn(cmd, &run.join(raw))
    };
    let window = if in_editor { "editor" } else { "agent_terminal" };
    let mut term = open(&launch.args, "pty.raw")?;
    if args.window {
        // In a plain folder the window has a project only once the WakaTime plugin, which first fetches wakatime-cli, has
        // sent a heartbeat.
        let tries = if plain(&scenario) && in_editor { 4 } else { 1 };
        for _ in 0..tries {
            if wait_focus(kd, window, shown(&scenario), 0.0)?.is_some() {
                break;
            }
        }
    }
    // Codex takes up to two minutes to start there, and loses a prompt sent before it has. It shows its model once it has.
    if h.id == "codex" && (vm || args.scenario == "wsl-ssh") {
        let until = Instant::now() + Duration::from_secs(240);
        while !term.screen().contains("gpt-5.1-codex") && !term.exited() && Instant::now() < until {
            sleep(Duration::from_millis(250));
        }
    }
    let mut reopen = || {
        if launch.archive && !vm {
            match &wsl {
                Some(w) => wsl_archive_and_back(w)?,
                None => archive_and_back(&bin, project, home)?,
            }
        }
        open(&launch.resume, "pty2.raw")
    };
    let mut restart = || -> Result<()> {
        daemon.stop();
        daemon = start()?;
        Ok(())
    };
    let drove = drive(h, &mut term, &model, &scenario, &person, Stage { restart: &mut restart, reopen: &mut reopen });
    let done_at = now();
    // Readers look every 3 s and saves are batched for 2 s.
    sleep(Duration::from_secs(8));
    if drove.is_ok() && args.window && !args.quick {
        // Still reading the last reply until kairosd writes down the minute, which it does once a minute.
        let until = Instant::now() + Duration::from_secs(65);
        while Instant::now() < until && !events(kd)?.iter().any(|e| e["kind"] == "present" && e["ts"].as_f64().is_some_and(|t| t > done_at)) {
            sleep(Duration::from_millis(250));
        }
    }
    person.busy(false);
    fs::write(run.join("screen.txt"), term.screen())?;
    term.kill();
    if drove.is_err() {
        if let Some(editor) = editor.as_mut() {
            let _ = fs::write(run.join("page.txt"), editor.text());
        }
    }
    if let Some(m) = mux {
        let stop: &[&str] = if m == "tmux" { &["-L", &sock, "kill-server"] } else { &["-S", &sock, "-X", "quit"] };
        let _ = Command::new(m).args(stop).status();
    }
    if !launch.after.is_empty() {
        let mut stop = Command::new(&bin);
        stop.args(&launch.after).current_dir(project).env("HOME", home).env("USERPROFILE", home).stdin(Stdio::null());
        for k in STRAY_ENV {
            stop.env_remove(k);
        }
        let _ = stop.output();
    }
    if let Some(server) = &server {
        server.doctor(&args.kairosd, kd)?;
        if let Ok(err) = fs::read_to_string(run.join("kairosd.err")) {
            err.lines().filter(|l| l.contains("remote")).for_each(|l| eprintln!("lab: {l}"));
        }
    }
    daemon.stop();
    // Once kairosd is gone: with VS Code closed the lab's own window is in front, in the lab's checkout.
    drop(editor.take());
    // Codex leaves a server running from the run's own home.
    #[cfg(unix)]
    let _ = Command::new("pkill").arg("-f").arg(run).status();
    let requests: String = model.requests().iter().map(|r| format!("{r}\n")).collect();
    fs::write(run.join("requests.jsonl"), requests)?;
    match &wsl {
        Some(w) => wsl_keep(w, run, h.stores)?,
        None => keep(&p, h.stores)?,
    }
    if drove.is_err() {
        if let Some(w) = &wsl {
            eprintln!("lab: model requests={}", model.requests().len());
            if let Ok(info) = wsl_sh(
                &w.distro,
                "ls -la \"$1/.gemini/antigravity-cli\" 2>&1; echo '--- curl ---'; curl -sS -m 5 -i \"$2/v1/models\" 2>&1 | head -n 5 || true; echo '--- cli.log ---'; tail -n 30 \"$1/.gemini/antigravity-cli/cli.log\" 2>&1 || true; echo '--- pty/screen ---'; ls -la \"$1/.gemini/antigravity-cli/brain\" 2>&1 || true",
                &[&w.linux_home, &url],
            ) {
                info.lines().for_each(|l| eprintln!("lab: {l}"));
            }
            if let Ok(text) = fs::read_to_string(kd.join("sources.json")) {
                if let Ok(v) = serde_json::from_str::<Value>(&text) {
                    if let Some(m) = v.as_object() {
                        let keys: Vec<&str> = m.keys().map(String::as_str).collect();
                        eprintln!("lab: sources.json keys: {keys:?}");
                    }
                }
            }
            if let Ok(all) = events(kd) {
                eprintln!("lab: events={} mine={}", all.len(), all.iter().filter(|e| e["harness"] == h.id).count());
                for e in all.iter().filter(|e| e["kind"] == "focus").take(10) {
                    eprintln!("lab: focus class={} project={} app={}", e["class"], e["project"], e["app"]);
                }
            }
        }
    }
    let done = drove?;

    let all = events(kd)?;
    let mine: Vec<Value> = all.iter().filter(|e| e["harness"] == h.id).cloned().collect();
    let mut problems = model.problems();
    problems.extend(check_with(h, h.writes_version.then_some(version.as_str()), &kairosd_version(&args.kairosd)?, &scenario, &done.esc, &all, project, wsl.as_ref())?);
    problems.extend(hashes(kd, &kairosd_version(&args.kairosd)?, &mine, &scenario));
    let mut summary = None;
    if args.window {
        problems.extend(front(&all, h.id, window, shown(&scenario), &done.closed));
        if !args.quick {
            let (wrong, said) = credit::check(kd, h.id, "proj", &person, &done.closed)?;
            problems.extend(wrong);
            summary = Some(said);
        }
    }
    drop(wsl);
    let mut notes = Vec::new();
    if args.scenario == "fork" {
        let sessions: Vec<&Value> = mine.iter().filter(|e| e["kind"] == "prompt").map(|e| &e["session"]).collect();
        let at = scenario.turns.iter().position(|t| t.fork).unwrap_or(0);
        if let (Some(first), Some(forked)) = (sessions.first(), sessions.get(at)) {
            if first == forked {
                problems.push("the turns after the fork are in the session it was forked from".to_string());
            }
        }
    }
    if args.scenario == "queued" {
        let kairosd = kairosd_version(&args.kairosd)?;
        let (wrong, said) = queued(h, &kairosd, &scenario, &done.queued, &mine);
        problems.extend(wrong);
        notes = said;
        let typed: Vec<(usize, f64, f64)> = done.queued.iter().enumerate().filter_map(|(i, t)| t.map(|(a, b)| (i + 1, a, b))).collect();
        if args.window && h.id == "opencode" && knows_sent(&kairosd) {
            let (wrong, said) = credit::queued(kd, "proj", &typed)?;
            problems.extend(wrong);
            notes.extend(said);
        }
    }
    let passed = report(h.id, &version, &scenario, &kairosd_version(&args.kairosd)?, &mine, &problems);
    if in_wsl {
        let t0 = all.first().and_then(|e| e["ts"].as_f64()).unwrap_or(0.0);
        for e in all.iter().filter(|e| matches!(e["kind"].as_str(), Some("start" | "present" | "reader" | "idle"))) {
            let dt = e["ts"].as_f64().unwrap_or(0.0) - t0;
            println!("  daemon +{dt:.1}s kind={} harness={} {e}", e["kind"], e["harness"]);
        }
        for e in all.iter().filter(|e| e["kind"] == "focus") {
            let dt = e["ts"].as_f64().unwrap_or(0.0) - t0;
            println!("  focus +{dt:.1}s class={} project={} testing={} app={}", e["class"], e["project"], e["testing"], e["app"]);
        }
        for e in &mine {
            let dt = e["ts"].as_f64().unwrap_or(0.0) - t0;
            println!("  {} +{dt:.1}s kind={} project={}", h.id, e["kind"], e["project"]);
        }
        for (a, b) in &done.closed {
            println!("  closed +{:.1}s..+{:.1}s", a - t0, b - t0);
        }
        if let Ok(text) = fs::read_to_string(kd.join("sources.json")) {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                if let Some(m) = v.as_object() {
                    let keys: Vec<&str> = m.keys().map(String::as_str).collect();
                    println!("  sources.json keys: {keys:?}");
                }
            }
        }
        if let Ok(err) = fs::read_to_string(run.join("kairosd.err")) {
            for line in err.lines().filter(|l| !l.trim().is_empty()).take(20) {
                println!("  kairosd.err: {line}");
            }
        }
    }
    if let Some(said) = summary {
        println!("  {said}");
    }
    for note in notes {
        println!("  {note}");
    }
    if problems.is_empty() {
        sample(&args, h.id, h.id, &version, &p, &mine)?;
    }
    Ok(passed)
}
