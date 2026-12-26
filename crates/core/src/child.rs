//! Waits for a program that hold to their limit. Windows can't end a process a driver is holding, nor unix one that waits
//! on a dead network share, so a `wait` after `kill` can last forever. So can reading what a program printed, while
//! another one it started has its output open.

use std::io::{self, Read};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const MOMENT: Duration = Duration::from_secs(2);

/// Kills `child`. One that doesn't end in a moment is waited for on a thread of its own.
pub fn stop(mut child: Child) {
    let _ = child.kill();
    reap(child, MOMENT, |c| !matches!(c.try_wait(), Ok(None)), |mut c| drop(c.wait()));
}

fn reap<C: Send + 'static>(mut child: C, limit: Duration, ended: impl Fn(&mut C) -> bool, wait: impl FnOnce(C) + Send + 'static) {
    let deadline = Instant::now() + limit;
    while !ended(&mut child) {
        if Instant::now() >= deadline {
            let _ = thread::Builder::new().name("reaper".into()).spawn(move || wait(child));
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// How `child` ended, none when it took longer than `limit` and was stopped.
pub fn finish(mut child: Child, limit: Duration) -> io::Result<Option<ExitStatus>> {
    let deadline = Instant::now() + limit;
    let mut pause = Duration::from_millis(1);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            stop(child);
            return Ok(None);
        }
        thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(50));
    }
}

/// How `cmd` ended and what it printed, none when that took longer than `limit`.
pub fn output(cmd: &mut Command, limit: Duration) -> io::Result<Option<(ExitStatus, Vec<u8>)>> {
    let mut child = cmd.stdout(Stdio::piped()).spawn()?;
    let out = child.stdout.take();
    let (tx, printed) = mpsc::channel();
    thread::spawn(move || {
        let mut text = Vec::new();
        let _ = out.map(|mut o| o.read_to_end(&mut text));
        let _ = tx.send(text);
    });
    let Some(status) = finish(child, limit)? else { return Ok(None) };
    Ok(printed.recv_timeout(MOMENT).ok().map(|text| (status, text)))
}

/// What `cmd` printed, if it went well within `limit`.
pub fn text(cmd: &mut Command, limit: Duration) -> Option<String> {
    let (status, text) = output(cmd, limit).ok()??;
    status.success().then(|| String::from_utf8_lossy(&text).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_that_cannot_be_ended_is_waited_for_elsewhere() {
        let (_until, over) = mpsc::channel::<()>();
        let (tx, waiting) = mpsc::channel();
        let (done, back) = mpsc::channel();
        thread::spawn(move || {
            reap(over, Duration::from_millis(50), |_| false, move |over| {
                let _ = tx.send(thread::current().id());
                let _ = over.recv();
            });
            let _ = done.send(thread::current().id());
        });
        let caller = back.recv_timeout(Duration::from_secs(5)).expect("the caller goes on");
        assert_ne!(waiting.recv_timeout(Duration::from_secs(5)).unwrap(), caller);
    }

    #[cfg(unix)]
    #[test]
    fn every_wait_ends_in_time() {
        let sh = |script: &str| {
            let mut c = Command::new("sh");
            c.args(["-c", script]).stdin(Stdio::null());
            c
        };
        let secs = Duration::from_secs;
        let (status, text) = output(&mut sh("echo hi; exit 3"), secs(10)).unwrap().unwrap();
        assert_eq!((status.code(), text.as_slice()), (Some(3), b"hi\n".as_slice()));
        let started = Instant::now();
        assert!(output(&mut sh("exec sleep 30"), Duration::from_millis(100)).unwrap().is_none());
        assert!(output(&mut sh("sleep 30 & echo hi"), secs(10)).unwrap().is_none(), "what it left running holds the pipe");
        assert!(finish(sh("exec sleep 30").spawn().unwrap(), Duration::from_millis(100)).unwrap().is_none());
        assert!(started.elapsed() < secs(15), "{:?}", started.elapsed());
    }
}
