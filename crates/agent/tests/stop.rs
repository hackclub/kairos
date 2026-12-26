#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::io::{BufRead, BufReader};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use kairos_core::event::{log_files, Event, Kind};

struct Kairosd {
    child: Child,
    log: Receiver<String>,
    dir: PathBuf,
}

impl Drop for Kairosd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn start(name: &str, ignoring: Option<libc::c_int>) -> Kairosd {
    let dir = std::env::temp_dir().join(format!("kairos-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    run(dir, ignoring)
}

fn run(dir: PathBuf, ignoring: Option<libc::c_int>) -> Kairosd {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kairosd"));
    cmd.env("KAIROS_DIR", dir.join("data"))
        .env("KAIROS_SOCK", dir.join("kairos.sock"))
        .env("HOME", dir.join("home"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(sig) = ignoring {
        // SAFETY: signal is async-signal-safe, so the child may call it before exec.
        unsafe {
            cmd.pre_exec(move || {
                libc::signal(sig, libc::SIG_IGN);
                Ok(())
            })
        };
    }
    let mut child = cmd.spawn().unwrap();
    let (tx, log) = mpsc::channel();
    let stderr = BufReader::new(child.stderr.take().unwrap());
    thread::spawn(move || stderr.lines().map_while(Result::ok).for_each(|l| drop(tx.send(l))));
    let k = Kairosd { child, log, dir };
    let begun = Instant::now();
    while !k.log.recv_timeout(Duration::from_secs(1)).is_ok_and(|l| l.contains("kairosd: started")) {
        assert!(begun.elapsed() < Duration::from_secs(30), "kairosd never started");
    }
    k
}

fn send(k: &Kairosd, sig: libc::c_int) {
    // SAFETY: sends a signal to the child this test started.
    unsafe { libc::kill(k.child.id() as libc::pid_t, sig) };
}

fn ended_within(k: &mut Kairosd, wait: Duration) -> Option<ExitStatus> {
    let sent = Instant::now();
    loop {
        if let Some(s) = k.child.try_wait().unwrap() {
            return Some(s);
        }
        if sent.elapsed() > wait {
            return None;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn sigterm_still_ends_kairosd_by_that_signal() {
    let mut k = start("stop", None);
    send(&k, libc::SIGTERM);
    let status = ended_within(&mut k, Duration::from_secs(10)).expect("kairosd kept running after SIGTERM");
    assert_eq!(status.signal(), Some(libc::SIGTERM));
    assert!(k.log.try_iter().any(|l| l.contains("signal 15, stopping")), "kairosd wrote the minute before it ended");
}

#[test]
fn a_signal_kairosd_was_started_ignoring_stays_ignored() {
    let mut k = start("nohup", Some(libc::SIGHUP));
    send(&k, libc::SIGHUP);
    assert!(ended_within(&mut k, Duration::from_secs(3)).is_none(), "kairosd started with nohup outlives a hangup");
    send(&k, libc::SIGTERM);
    let status = ended_within(&mut k, Duration::from_secs(10)).expect("kairosd kept running after SIGTERM");
    assert_eq!(status.signal(), Some(libc::SIGTERM));
}

/// A kairosd as launchd starts it, over the data of `k`.
fn from_launchd(k: &Kairosd) -> Child {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kairosd"));
    cmd.env("KAIROS_DIR", k.dir.join("data")).env("KAIROS_SOCK", k.dir.join("kairos.sock")).env("HOME", k.dir.join("home"));
    cmd.env("XPC_SERVICE_NAME", "dev.obayy.kairos").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    cmd.spawn().unwrap()
}

#[test]
fn launchd_starts_kairosd_again_once_the_one_that_ran_instead_is_gone() {
    let mut k = start("instead", None);
    let mut second = from_launchd(&k);
    thread::sleep(Duration::from_secs(9));
    assert!(second.try_wait().unwrap().is_none(), "an exit with 0 is one launchd leaves it at");
    k.child.kill().unwrap();
    k.child.wait().unwrap();
    k.child = second;
    let status = ended_within(&mut k, Duration::from_secs(20)).expect("still waiting for a kairosd that is gone");
    assert_eq!(status.code(), Some(75));
}

#[test]
fn quitting_the_one_that_runs_ends_the_one_launchd_started_too() {
    let mut k = start("both", None);
    let mut second = from_launchd(&k);
    thread::sleep(Duration::from_secs(4));
    assert!(second.try_wait().unwrap().is_none());
    std::fs::write(k.dir.join("data").join("kairosd.quit"), "").unwrap();
    k.child.kill().unwrap();
    k.child.wait().unwrap();
    k.child = second;
    let status = ended_within(&mut k, Duration::from_secs(20)).expect("still waiting after a quit");
    assert_eq!(status.code(), Some(0));
}

#[cfg(target_os = "macos")]
#[test]
fn a_quit_that_macos_asks_for_is_not_one_launchd_leaves_it_at() {
    let mut k = start("asked", None);
    let ask = format!(
        "ObjC.import('AppKit'); $.NSRunningApplication.runningApplicationWithProcessIdentifier({}).terminate",
        k.child.id()
    );
    let status = (0..10).find_map(|_| {
        let _ = Command::new("osascript").args(["-l", "JavaScript", "-e", &ask]).status();
        ended_within(&mut k, Duration::from_secs(3))
    });
    assert_eq!(status.expect("kairosd kept running").code(), Some(75));
    assert!(k.log.try_iter().any(|l| l.contains("macOS asked it to quit, stopping")));
}

#[test]
fn a_start_after_days_off_finds_the_prompts_from_then_and_has_the_tray_say_so() {
    const DAY: u64 = 86400;
    let mut k = start("off", None);
    let data = k.dir.join("data");
    let read = |name: &str| std::fs::read_to_string(data.join(name)).unwrap_or_default();
    let until = |name: &str, has: &str| {
        let begun = Instant::now();
        while !read(name).contains(has) {
            assert!(begun.elapsed() < Duration::from_secs(60), "{name}: {}", read(name));
            thread::sleep(Duration::from_millis(100));
        }
    };
    until("sources.json", "claude_code");
    k.child.kill().unwrap();
    k.child.wait().unwrap();

    // The same device had run Kairos from ten days ago to five days ago.
    log_files(&data).iter().for_each(|f| std::fs::remove_file(f).unwrap());
    let ago = |days: u64| SystemTime::now() - Duration::from_secs(days * DAY);
    let secs = |t: SystemTime| t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
    let mut first = Event::new(secs(ago(10)) as f64, None, Kind::Start { version: "0".into(), os: "linux".into() });
    first.seal(kairos_core::event::GENESIS);
    std::fs::write(data.join("events-2020-01-01.jsonl"), serde_json::to_string(&first).unwrap() + "\n").unwrap();
    for f in ["events-2020-01-01.jsonl", "sources.json"] {
        std::fs::File::options().write(true).open(data.join(f)).unwrap().set_modified(ago(5)).unwrap();
    }
    let chats = k.dir.join("home/.claude/projects/p");
    std::fs::create_dir_all(&chats).unwrap();
    let typed = |days: u64| {
        let at = chrono::DateTime::from_timestamp(secs(ago(days)) as i64, 0).unwrap().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        serde_json::json!({"type": "user", "message": {"role": "user", "content": "please fix the failing parser test now"}, "timestamp": at,
            "origin": {"kind": "human"}, "promptSource": "queued", "entrypoint": "cli", "cwd": k.dir, "sessionId": "s1"}).to_string() + "\n"
    };
    std::fs::write(chats.join("s1.jsonl"), typed(12) + &typed(2)).unwrap();

    let _second = run(k.dir.clone(), None);
    until("was-off.json", "\"tell\":[");
    let sent: Vec<Event> = log_files(&data).iter().flat_map(|f| kairos_core::event::load_events(f).unwrap()).collect();
    let prompts: Vec<f64> = sent.iter().filter(|e| matches!(e.kind, Kind::Prompt { .. })).map(|e| e.ts).collect();
    assert!(prompts.iter().all(|t| *t > first.ts), "one from before Kairos first ran here went out");
}
