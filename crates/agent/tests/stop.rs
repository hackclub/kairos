#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::io::{BufRead, BufReader};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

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
