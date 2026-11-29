#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::io::{BufRead, BufReader};
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

#[test]
fn sigterm_still_ends_kairosd_by_that_signal() {
    let dir = std::env::temp_dir().join(format!("kairos-stop-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    let data = dir.join("data");
    let mut kairosd = Command::new(env!("CARGO_BIN_EXE_kairosd"))
        .env("KAIROS_DIR", &data)
        .env("KAIROS_SOCK", dir.join("kairos.sock"))
        .env("HOME", dir.join("home"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (tx, log) = mpsc::channel();
    let stderr = BufReader::new(kairosd.stderr.take().unwrap());
    thread::spawn(move || stderr.lines().map_while(Result::ok).for_each(|l| drop(tx.send(l))));
    let begun = Instant::now();
    while !log.recv_timeout(Duration::from_secs(1)).is_ok_and(|l| l.contains("kairosd: started")) {
        if begun.elapsed() > Duration::from_secs(30) {
            let _ = kairosd.kill();
            panic!("kairosd never started");
        }
    }
    unsafe { libc::kill(kairosd.id() as libc::pid_t, libc::SIGTERM) };
    let sent = Instant::now();
    let status = loop {
        if let Some(s) = kairosd.try_wait().unwrap() {
            break s;
        }
        if sent.elapsed() > Duration::from_secs(10) {
            let _ = kairosd.kill();
            panic!("kairosd kept running after SIGTERM");
        }
        thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.signal(), Some(libc::SIGTERM));
    assert!(log.try_iter().any(|l| l.contains("signal 15, stopping")), "kairosd wrote the minute before it ended");
    let _ = std::fs::remove_dir_all(&dir);
}
