//! Hard-kills Codex mid-turn after a real edit, starts a new Codex session in the same project (which deletes the dead
//! lock file), and checks that kairosd closes the dead turn at its last rollout line after LOCK_GONE while recording the
//! new session normally.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use kairos_core::credit::agent_turns;
use serde_json::Value;

use crate::credit;
use crate::harness::Harness;
use crate::model::Model;
use crate::person::Person;
use crate::scenario::{self, Scenario};
use crate::term::{Term, ENTER};
use crate::{check_session, command, daemon, events, hashes, kairosd_version, now, place, ready, report, wait_focus, Args, Hands};

const LOCK_WAIT_SECS: u64 = 240;

pub(crate) fn parse_rfc3339(s: &str) -> Option<f64> {
    let s = s.trim();
    if s.len() < 20 {
        return None;
    }
    let y: i64 = s.get(0..4)?.parse().ok()?;
    let m: u32 = s.get(5..7)?.parse().ok()?;
    let d: u32 = s.get(8..10)?.parse().ok()?;
    let hh: i64 = s.get(11..13)?.parse().ok()?;
    let mm: i64 = s.get(14..16)?.parse().ok()?;
    let ss: i64 = s.get(17..19)?.parse().ok()?;
    let rest = s.get(19..)?;
    let (frac, tz) = if let Some(after) = rest.strip_prefix('.') {
        let end = after.find(|c: char| !c.is_ascii_digit()).unwrap_or(after.len());
        let frac: f64 = format!("0.{}", &after[..end]).parse().ok()?;
        (frac, &after[end..])
    } else {
        (0.0, rest)
    };
    let offset = if tz == "Z" || tz == "z" {
        0i64
    } else if tz.len() == 6 && (tz.starts_with('+') || tz.starts_with('-')) {
        let sign = if tz.starts_with('-') { -1 } else { 1 };
        let oh: i64 = tz.get(1..3)?.parse().ok()?;
        let om: i64 = tz.get(4..6)?.parse().ok()?;
        sign * (oh * 3600 + om * 60)
    } else {
        return None;
    };
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some((days * 86400 + hh * 3600 + mm * 60 + ss - offset) as f64 + frac)
}

pub(crate) fn find_rollouts(home: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![home.join(".codex").join("sessions")];
    let mut out = Vec::new();
    while let Some(dir) = dirs.pop() {
        for e in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                dirs.push(p);
            } else if p.extension().is_some_and(|x| x == "jsonl") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

pub(crate) fn rollout_session_id(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines().take(5) {
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            if v["type"] == "session_meta" {
                if let Some(id) = v["payload"]["id"].as_str().or_else(|| v["payload"]["session_id"].as_str()) {
                    return Some(id.to_string());
                }
            }
        }
    }
    let stem = path.file_stem()?.to_string_lossy();
    stem.get(stem.len().saturating_sub(36)..).map(str::to_string)
}

fn rollout_times(path: &Path) -> (usize, Option<f64>, Option<f64>, String) {
    let text = fs::read_to_string(path).unwrap_or_default();
    let (mut count, mut last_line, mut last_work, mut last_kind) = (0usize, None, None, String::new());
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        count += 1;
        let Some(ts) = v["timestamp"].as_str().and_then(parse_rfc3339) else { continue };
        let ty = v["type"].as_str().unwrap_or("");
        let pt = v["payload"]["type"].as_str().unwrap_or("");
        last_line = Some(ts);
        last_kind = if pt.is_empty() { ty.to_string() } else { format!("{ty}/{pt}") };
        let work = matches!((ty, pt), ("response_item", "function_call" | "custom_tool_call" | "local_shell_call"))
            || (ty == "response_item" && pt == "message" && v["payload"]["role"] == "assistant")
            || (ty == "event_msg" && pt == "item_completed" && v["payload"]["item"]["type"] == "FileChange");
        if work {
            last_work = Some(ts);
        }
    }
    (count, last_line, last_work, last_kind)
}

fn log_locks(label: &str, locks: &Path) -> Vec<String> {
    if !locks.exists() {
        println!("lab: locks [{label}] {}: missing", locks.display());
        return Vec::new();
    }
    let mut entries: Vec<_> = fs::read_dir(locks).into_iter().flatten().flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    let mut names = Vec::new();
    let mut parts = Vec::new();
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        names.push(name.clone());
        let meta = e.metadata().ok();
        let len = meta.as_ref().map_or(0, |m| m.len());
        let mtime = meta.as_ref().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64());
        let body = if len == 0 {
            "empty".to_string()
        } else if len <= 256 {
            match fs::read(e.path()) {
                Ok(b) => match String::from_utf8(b) {
                    Ok(s) => format!("{:?}", s.trim()),
                    Err(err) => format!("binary({}B)", err.into_bytes().len()),
                },
                Err(err) => format!("err({err})"),
            }
        } else {
            format!("{len}B")
        };
        parts.push(format!("{name} ({len}B, mtime={mtime:.1}, {body})"));
    }
    println!("lab: locks [{label}] {}: [{}]", locks.display(), parts.join("; "));
    names
}

#[cfg(unix)]
fn descendants(root: u32) -> Vec<u32> {
    let out = match Command::new("ps").args(["-A", "-o", "pid=,ppid="]).output() {
        Ok(o) => String::from_utf8_lossy(&o.stdout).into_owned(),
        Err(_) => return Vec::new(),
    };
    let mut children: std::collections::HashMap<u32, Vec<u32>> = std::collections::HashMap::new();
    for line in out.lines() {
        let mut it = line.split_whitespace();
        if let (Some(p), Some(pp)) = (it.next().and_then(|s| s.parse().ok()), it.next().and_then(|s| s.parse().ok())) {
            children.entry(pp).or_default().push(p);
        }
    }
    let mut found = Vec::new();
    let mut stack = vec![root];
    while let Some(p) = stack.pop() {
        if let Some(cs) = children.get(&p) {
            for &c in cs {
                found.push(c);
                stack.push(c);
            }
        }
    }
    found.reverse();
    found
}

#[cfg(unix)]
fn kill_hard(pid: u32) {
    let mut targets = descendants(pid);
    targets.push(pid);
    let pid_list: Vec<String> = targets.iter().map(u32::to_string).collect();
    if let Ok(o) = Command::new("ps").args(["-o", "pid=,ppid=,args=", "-p", &pid_list.join(",")]).output() {
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            println!("lab: kill_hard target: {}", line.trim());
        }
    }
    let status = Command::new("kill").arg("-9").args(&pid_list).status();
    println!("lab: kill -9 {:?} -> {:?}", pid_list, status.ok().and_then(|s| s.code()));
    sleep(Duration::from_secs(1));
    if let Ok(o) = Command::new("ps").args(["-o", "pid=,stat=,args=", "-p", &pid_list.join(",")]).output() {
        let left: Vec<_> = String::from_utf8_lossy(&o.stdout).lines().map(|l| l.trim().to_string()).collect();
        if !left.is_empty() {
            println!("lab: kill_hard remaining: {left:?}");
        }
    }
}

#[cfg(windows)]
fn kill_hard(pid: u32) {
    let script = format!(
        "function Tree($p) {{ Get-CimInstance Win32_Process | Where-Object {{ $_.ParentProcessId -eq $p }} | ForEach-Object {{ \"$($_.ProcessId) $($_.ParentProcessId) $($_.Name) $($_.CommandLine)\"; Tree $_.ProcessId }} }}; \
         Get-CimInstance Win32_Process -Filter \"ProcessId={pid}\" | ForEach-Object {{ \"$($_.ProcessId) $($_.ParentProcessId) $($_.Name) $($_.CommandLine)\" }}; Tree {pid}"
    );
    if let Ok(o) = Command::new("powershell").args(["-NoProfile", "-Command", &script]).output() {
        for line in String::from_utf8_lossy(&o.stdout).lines().filter(|l| !l.trim().is_empty()) {
            println!("lab: kill_hard target: {}", line.trim());
        }
    }
    match Command::new("taskkill").args(["/F", "/T", "/PID", &pid.to_string()]).output() {
        Ok(o) => println!(
            "lab: taskkill /F /T /PID {pid} -> {:?} {} {}",
            o.status.code(),
            String::from_utf8_lossy(&o.stdout).trim(),
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Err(e) => println!("lab: taskkill failed: {e}"),
    }
}

fn send_prompt(h: &Harness, term: &mut Term, hands: &mut Hands, model: &Model, i: usize, turn: &scenario::Turn, done: impl Fn(&Model) -> bool, person: &Person) -> Result<()> {
    person.busy(true);
    term.type_text(turn.prompt)?;
    sleep(Duration::from_millis(400));
    person.busy(false);
    person.press();
    term.send(ENTER)?;
    let until = Instant::now() + Duration::from_secs(300);
    while !done(model) {
        if term.exited() {
            bail!("{} quit during turn {}", h.id, i + 1);
        }
        if Instant::now() > until {
            bail!("turn {} never reached target. Screen:\n{}", i + 1, term.screen());
        }
        let (screen, still) = hands.look(term, h.during)?;
        if h.id == "codex" && still > Duration::from_secs(20) && !screen.contains("Waiting for startup") {
            println!("lab: turn {}: Codex didn't send it, pressed Enter again", i + 1);
            person.press();
            term.send(ENTER)?;
            hands.since = Instant::now();
        }
        sleep(Duration::from_millis(200));
    }
    Ok(())
}

pub fn run(h: &'static Harness, args: &Args) -> Result<bool> {
    if h.id != "codex" {
        bail!("the killed scenario only supports codex, not {}", h.id);
    }
    let root = std::path::absolute(&args.work)?;
    let (bin, version) = h.install(&args.version, &crate::tools_dir(&root)?)?;
    let p = place(args, h.id, &version, h.state)?;
    let full = Arc::new(scenario::killed());
    let model = Model::by_text(full.clone(), p.project.clone())?;
    let url = format!("http://127.0.0.1:{}", model.port);
    let locks = p.home.join(".codex").join("thread-writer-locks");
    eprintln!("lab: {} {version}, scenario killed, run folder {}", h.id, p.run.display());

    let person = if args.quick { Person::here() } else { Person::new(args.window)? };
    let daemon = daemon(args, &p)?;
    sleep(Duration::from_secs(2));
    let launch = (h.prepare)(&p.home, &p.project, &url, &version)?;

    let mut term1 = Term::spawn(command(&bin, &launch.args, &p.project, &p.home, &launch.env), &p.run.join("pty.raw"))?;
    if args.window {
        let _ = wait_focus(&p.kd, "agent_terminal", Some("proj"), 0.0)?;
    }
    let mut hands1 = Hands::new(&person);
    let drove = (|| -> Result<(String, PathBuf, f64, Option<f64>)> {
        ready(h, &mut term1, &mut hands1)?;
        send_prompt(h, &mut term1, &mut hands1, &model, 0, &full.turns[0], |m| m.stalled(0), &person)?;
        // Let Codex write the tool result and let kairosd poll while the thread lock file is still held.
        sleep(Duration::from_secs(8));
        if !p.project.join("hello.py").exists() {
            bail!("hello.py was not written before kill");
        }
        let rollouts1 = find_rollouts(&p.home);
        let rollout1 = rollouts1.first().cloned().context("Codex left no rollout before kill")?;
        let session1 = rollout_session_id(&rollout1).context("Codex rollout had no session id")?;
        let (lines_before, last_line_before, last_work_before, last_kind_before) = rollout_times(&rollout1);
        println!(
            "lab: killed session1={session1} rollout={} lines={lines_before} last_line={last_line_before:?} ({last_kind_before}) last_work={last_work_before:?}",
            rollout1.display()
        );
        let before_names = log_locks("before kill", &locks);
        let pid1 = term1.pid().context("first Codex process has no pid")?;
        let kill_at = now();
        kill_hard(pid1);
        term1.kill();
        sleep(Duration::from_secs(2));
        let after_names = log_locks("after kill", &locks);
        let s1_lock = format!("{session1}.lock");
        let mut gone_at = (before_names.contains(&s1_lock) && !after_names.contains(&s1_lock)).then_some(now());

        let mut term2 = Term::spawn(command(&bin, &launch.args, &p.project, &p.home, &launch.env), &p.run.join("pty2.raw"))?;
        let mut hands2 = Hands::new(&person);
        ready(h, &mut term2, &mut hands2)?;
        let ready_names = log_locks("after new codex ready", &locks);
        if gone_at.is_none() && !ready_names.contains(&s1_lock) {
            gone_at = Some(now());
        }
        send_prompt(h, &mut term2, &mut hands2, &model, 1, &full.turns[1], |m| m.said(1), &person)?;
        sleep(Duration::from_secs(4));
        let turn2_names = log_locks("after new codex turn", &locks);
        if gone_at.is_none() && !turn2_names.contains(&s1_lock) {
            gone_at = Some(now());
        }
        fs::write(p.run.join("screen.txt"), term2.screen())?;
        term2.kill();

        let wait_secs = if args.quick { 20 } else { LOCK_WAIT_SECS };
        let wait_start = gone_at.unwrap_or_else(now);
        println!("lab: waiting up to {wait_secs} s for session1 reply_done (lock gone_at={gone_at:?})");
        let until = Instant::now() + Duration::from_secs(wait_secs);
        while Instant::now() < until {
            let cur_names = log_locks_quiet(&locks);
            if gone_at.is_none() && !cur_names.contains(&s1_lock) {
                let _ = log_locks("lock disappeared during wait", &locks);
                gone_at = Some(now());
            }
            if events(&p.kd)?.iter().any(|e| e["harness"] == h.id && e["kind"] == "reply_done" && e["session"] == session1.as_str()) {
                println!("lab: session1 reply_done appeared after {:.1} s from wait_start", now() - wait_start);
                break;
            }
            sleep(Duration::from_secs(2));
        }
        log_locks("at end", &locks);
        Ok((session1, rollout1, kill_at, gone_at))
    })();
    if drove.is_err() {
        let _ = fs::write(p.run.join("screen.txt"), term1.screen());
        term1.kill();
    }
    person.busy(false);
    drop(daemon);
    #[cfg(unix)]
    let _ = Command::new("pkill").arg("-f").arg(&p.run).status();
    let requests: String = model.requests().iter().map(|r| format!("{r}\n")).collect();
    fs::write(p.run.join("requests.jsonl"), requests)?;
    crate::keep(&p, &[".codex/sessions", ".codex/thread-writer-locks"])?;
    let (session1, rollout1, kill_at, gone_at) = drove?;

    let (lines_end, last_line_ts, last_work_ts, last_kind) = rollout_times(&rollout1);
    println!(
        "lab: rollout1 end lines={lines_end} last_line={last_line_ts:?} ({last_kind}) last_work={last_work_ts:?} kill_at={kill_at:.3} gone_at={gone_at:?}"
    );
    let all = events(&p.kd)?;
    let mine: Vec<Value> = all.iter().filter(|e| e["harness"] == h.id).cloned().collect();
    let saves: Vec<&Value> = all.iter().filter(|e| e["kind"] == "file_save").collect();
    let kairosd = kairosd_version(&args.kairosd)?;
    let mut problems = model.problems();

    let s1: Vec<&Value> = mine.iter().filter(|e| e["session"] == session1.as_str()).collect();
    let s2: Vec<&Value> = mine.iter().filter(|e| e["session"].as_str().is_some_and(|s| s != session1)).collect();
    let s1_prompts: Vec<&&Value> = s1.iter().filter(|e| e["kind"] == "prompt").collect();
    let s1_starts: Vec<&&Value> = s1.iter().filter(|e| e["kind"] == "agent_start").collect();
    let s1_edits: Vec<&&Value> = s1.iter().filter(|e| e["kind"] == "agent_edit").collect();
    let s1_done: Vec<&&Value> = s1.iter().filter(|e| e["kind"] == "reply_done").collect();

    if s1_prompts.len() != 1 {
        problems.push(format!("session1 had {} prompts, expected 1", s1_prompts.len()));
    }
    if s1_starts.len() != 1 {
        problems.push(format!("session1 had {} agent_start events, expected 1", s1_starts.len()));
    }
    if s1_edits.len() != 1 {
        problems.push(format!("session1 had {} agent_edit events, expected 1", s1_edits.len()));
    }
    if s1_done.len() != 1 {
        problems.push(format!("session1 had {} reply_done events, expected 1", s1_done.len()));
    } else if let (Some(d), Some(last_line)) = (s1_done[0]["ts"].as_f64(), last_line_ts) {
        let diff_line = d - last_line;
        let diff_kill = d - kill_at;
        let diff_work = last_work_ts.map(|w| d - w);
        println!("lab: session1 reply_done ts={d:.3} (vs last_line={diff_line:+.3}s, vs last_work={diff_work:?}, vs kill_at={diff_kill:+.3}s)");
        if diff_line.abs() > 5.0 {
            problems.push(format!("session1 reply_done.ts is {diff_line:+.1} s from the rollout's last line ({diff_kill:+.1} s from kill)"));
        }
        let mut credit_problems = Vec::new();
        let all_typed = credit::read(&p.kd, &mut credit_problems)?;
        problems.extend(credit_problems);
        let without_s2: Vec<_> = all_typed.into_iter().filter(|e| !s2_has(&s2, e.kind.session())).collect();
        let turns = agent_turns(&without_s2);
        println!("lab: session1 agent_turns={turns:?}");
        for ((start, end), _) in &turns {
            if *end > d + 1.0 {
                problems.push(format!("session1 agent time ran until {:.1} s past reply_done (turn {start:.3}..{end:.3})", end - d));
            }
        }
    }

    let s2_scenario = Scenario { name: "killed-session2", turns: full.turns.iter().skip(1).map(|t| scenario::Turn {
        prompt: t.prompt,
        acts: t.acts.clone(),
        say: t.say,
        ..scenario::Turn::default()
    }).collect() };
    let s2_saves: Vec<&Value> = saves.into_iter().filter(|s| {
        s["paths"].as_array().is_some_and(|a| a.iter().any(|p| p == "after.py"))
    }).collect();
    problems.extend(check_session(h, h.writes_version.then_some(version.as_str()), &kairosd, &s2_scenario, &[], &s2, &s2_saves, &p.project, "proj")?);
    let s2_mine: Vec<Value> = s2.into_iter().cloned().collect();
    problems.extend(hashes(&p.kd, &kairosd, &s2_mine, &s2_scenario));
    if !p.project.join("hello.py").exists() {
        problems.push("hello.py from session1 is missing on disk".to_string());
    }
    let passed = report(h.id, &version, &full, &kairosd, &mine, &problems);
    Ok(passed)
}

fn s2_has(s2: &[&Value], session: Option<&str>) -> bool {
    let Some(session) = session else { return false };
    s2.iter().any(|e| e["session"] == session)
}

fn log_locks_quiet(locks: &Path) -> Vec<String> {
    fs::read_dir(locks).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()
}
