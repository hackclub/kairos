//! kairosd as people run it, with a worker that hangs (see `stuck.rs` in kairosd, a debug build only).
#![cfg(debug_assertions)]

use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use kairos_core::event::{log_files, verify_chain, GENESIS};

const LONG: Duration = Duration::from_secs(60);

struct Kairosd {
    child: Child,
    dir: PathBuf,
}

impl Drop for Kairosd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // The one that took over isn't a child of this test.
        if let Some(pid) = pid(&self.dir).filter(|p| *p != self.child.id()) {
            let pid = pid.to_string();
            let (program, args) = if cfg!(windows) { ("taskkill", vec!["/PID", &pid, "/F"]) } else { ("kill", vec!["-9", &pid]) };
            let _ = Command::new(program).args(args).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
        thread::sleep(Duration::from_millis(500));
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn pid(dir: &Path) -> Option<u32> {
    fs::read_to_string(dir.join("kairosd.pid")).ok()?.trim().parse().ok()
}

fn log(dir: &Path) -> String {
    fs::read_to_string(dir.join("kairosd.log")).unwrap_or_default()
}

fn start(name: &str, stuck: &str, env: &[(&str, &str)]) -> Kairosd {
    let dir = std::env::temp_dir().join(format!("kairos-stuck-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kairosd"));
    cmd.env("KAIROS_DIR", &dir).env("KAIROS_SOCK", dir.join("kairos.sock")).env("KAIROS_TEST_STUCK", stuck);
    cmd.env("HOME", dir.join("home")).env("WAKATIME_HOME", dir.join("home"));
    for unset in ["INVOCATION_ID", "XPC_SERVICE_NAME"] {
        cmd.env_remove(unset);
    }
    // On Windows kairosd opens its log itself.
    let log = || OpenOptions::new().create(true).append(true).open(dir.join("kairosd.log")).unwrap();
    let err = if cfg!(windows) { Stdio::null() } else { log().into() };
    let child = cmd.envs(env.iter().copied()).stdin(Stdio::null()).stdout(Stdio::null()).stderr(err).spawn().unwrap();
    Kairosd { child, dir }
}

fn until(what: &str, dir: &Path, done: impl Fn() -> bool) {
    let begun = Instant::now();
    while !done() {
        assert!(begun.elapsed() < LONG, "{what}: {}", log(dir));
        thread::sleep(Duration::from_millis(50));
    }
}

fn ended(k: &mut Kairosd) -> ExitStatus {
    let begun = Instant::now();
    loop {
        if let Some(s) = k.child.try_wait().unwrap() {
            return s;
        }
        assert!(begun.elapsed() < LONG, "still running: {}", log(&k.dir));
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_stuck_worker_has_kairosd_start_itself_again_once() {
    let mut k = start("alone", "agent reader", &[]);
    let first = k.child.id();
    let dir = k.dir.clone();
    until("no other kairosd took over", &dir, || pid(&dir).is_some_and(|p| p != first) && log(&dir).matches("kairosd: started").count() == 2);
    assert!(log(&dir).contains("the agent reader got stuck, starting again"), "{}", log(&dir));
    assert!(ended(&mut k).success());

    // The new one gets stuck the same way, and stays until tomorrow.
    let second = pid(&dir);
    thread::sleep(Duration::from_secs(8));
    assert_eq!(pid(&dir), second);
    assert_eq!(log(&dir).matches("got stuck").count(), 1, "{}", log(&dir));

    let text: String = log_files(&dir).iter().map(|f| fs::read_to_string(f).unwrap()).collect();
    assert!(!text.is_empty());
    verify_chain(text.lines(), Some(GENESIS)).unwrap();
}

#[test]
fn under_launchd_it_exits_the_way_that_has_it_started_again() {
    let mut k = start("launchd", "uploader", &[("XPC_SERVICE_NAME", "dev.obayy.kairos")]);
    let dir = k.dir.clone();
    assert_eq!(ended(&mut k).code(), Some(75), "{}", log(&dir));
    assert!(log(&dir).contains("the uploader got stuck, exiting so launchd starts it again"));
}
