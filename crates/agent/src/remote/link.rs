//! One ssh login to a machine that stays open and runs one script after another, so a look costs a round trip and not a
//! sign-in, on Windows too, where ssh can't share a connection between runs.

use std::io::{BufRead, BufReader, Error, ErrorKind, Read, Result, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, sync_channel, Receiver, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use kairos_core::child;

const READY: &[u8] = b"kairos-ready";
const DONE: &[u8] = b"kairos-done";
const SIGN_IN: Duration = Duration::from_secs(15);
const LONGEST_LINE: u64 = 1 << 20;

pub struct Link {
    child: Option<Child>,
    stdin: ChildStdin,
    out: BufReader<Pipe>,
}

impl Link {
    /// `cmd` runs a shell that reads its script from stdin. The error is what it said about why it couldn't.
    pub fn open(mut cmd: Command) -> std::result::Result<Link, String> {
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
        let (Some(stdin), Some(out), Some(mut err)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
            return Err("no pipes".into());
        };
        let (said, says) = channel();
        thread::spawn(move || {
            let mut text = Vec::new();
            let _ = (&mut err).take(4096).read_to_end(&mut text);
            let _ = said.send(String::from_utf8_lossy(&text).trim().to_string());
            let _ = std::io::copy(&mut err, &mut std::io::sink());
        });
        let mut link = Link { child: Some(child), stdin, out: BufReader::new(Pipe::new(out, SIGN_IN)) };
        match link.start() {
            Ok(()) => Ok(link),
            Err(e) => {
                drop(link);
                let why = says.recv_timeout(Duration::from_secs(1)).unwrap_or_default();
                Err(if why.is_empty() { e.to_string() } else { why })
            }
        }
    }

    // A login's own startup files can print first.
    fn start(&mut self) -> Result<()> {
        self.stdin.write_all(&[b"echo; echo ", READY, b"\n"].concat())?;
        while whole_line(&mut self.out)? != READY {}
        Ok(())
    }

    /// Runs `script` and hands what it prints to `read`, which reads with `line` until that says there's no more. It fails
    /// when nothing comes for `quiet`. A link that failed is no use anymore.
    pub fn run<T>(&mut self, script: &[u8], quiet: Duration, read: impl FnOnce(&mut dyn BufRead) -> Result<T>) -> Result<T> {
        self.out.get_mut().quiet = quiet;
        // A subshell is read to its end before it runs, so nothing in it takes the rest of the script for its input.
        self.stdin.write_all(&[b"(\n", script, b"\n) </dev/null 2>/dev/null\necho ", DONE, b"\n"].concat())?;
        read(&mut self.out)
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        if let Some(c) = self.child.take() {
            child::stop(c);
        }
    }
}

fn whole_line(r: &mut dyn BufRead) -> Result<Vec<u8>> {
    let mut l = Vec::new();
    r.take(LONGEST_LINE).read_until(b'\n', &mut l)?;
    match l.pop() {
        Some(b'\n') => Ok(l),
        _ => Err(ErrorKind::UnexpectedEof.into()),
    }
}

/// The next line the script printed, or None after its last.
pub fn line(r: &mut dyn BufRead) -> Result<Option<String>> {
    let l = whole_line(r)?;
    if l == DONE {
        return Ok(None);
    }
    String::from_utf8(l).map(Some).map_err(|_| Error::new(ErrorKind::InvalidData, "not text"))
}

/// All the script printed.
pub fn lines(r: &mut dyn BufRead) -> Result<Vec<String>> {
    std::iter::from_fn(|| line(r).transpose()).collect()
}

/// What a process prints, with a limit on how long it can say nothing.
struct Pipe {
    chunks: Receiver<Vec<u8>>,
    chunk: Vec<u8>,
    at: usize,
    quiet: Duration,
}

impl Pipe {
    fn new(mut from: impl Read + Send + 'static, quiet: Duration) -> Pipe {
        let (tx, chunks) = sync_channel(16);
        thread::spawn(move || {
            let mut buf = vec![0; 1 << 16];
            while let Ok(n @ 1..) = from.read(&mut buf) {
                if tx.send(buf[..n].to_vec()).is_err() {
                    return;
                }
            }
        });
        Pipe { chunks, chunk: Vec::new(), at: 0, quiet }
    }
}

impl Read for Pipe {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        if self.at == self.chunk.len() {
            match self.chunks.recv_timeout(self.quiet) {
                Ok(c) => (self.chunk, self.at) = (c, 0),
                Err(RecvTimeoutError::Timeout) => return Err(ErrorKind::TimedOut.into()),
                Err(RecvTimeoutError::Disconnected) => return Ok(0),
            }
        }
        let n = buf.len().min(self.chunk.len() - self.at);
        buf[..n].copy_from_slice(&self.chunk[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

/// Whether ssh reached the machine and wasn't let in. Servers count those and lock an address out after a few, the
/// person's own logins with it.
pub fn refused(why: &str) -> bool {
    ["Permission denied", "Too many authentication failures", "Host key verification failed"].iter().any(|s| why.contains(s))
}

/// How long to leave a machine alone after `failed` tries in a row.
pub fn pause(failed: u32, refused: bool) -> Duration {
    let secs = match (refused, failed) {
        (_, 0) => 0,
        (true, 1) => 60,
        (true, 2) => 5 * 60,
        (true, 3) => 10 * 60,
        (true, 4) => 30 * 60,
        (true, _) => 2 * 3600,
        // The network can be a moment late after the computer wakes up.
        (false, 1) => 2,
        (false, n) => 10 << (n - 2).min(4),
    };
    Duration::from_secs(secs)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(before: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &format!("{before}\nexec sh")]);
        cmd
    }

    #[test]
    fn one_login_runs_script_after_script() {
        let mut l = Link::open(sh("echo Welcome; printf 'no newline'")).unwrap();
        let quiet = Duration::from_secs(5);
        assert_eq!(l.run(b"X=1; echo \"a $X\"; cat; exit 3", quiet, lines).unwrap(), ["a 1"], "reading its input gets nothing");
        assert_eq!(l.run(b"echo \"b $X\"", quiet, lines).unwrap(), ["b "], "and nothing is left of it");
        let long = "x".repeat(300_000);
        let script = format!("K=$(cat <<'L'\n{long}\nL\n)\nprintf '%s\\n' \"$K\" | wc -c");
        assert_eq!(l.run(script.as_bytes(), quiet, lines).unwrap()[0].trim(), "300001");
        assert!(l.run(b"sleep 5; echo late", Duration::from_millis(200), lines).is_err(), "it said nothing for too long");
    }

    #[test]
    fn a_login_that_fails_says_why() {
        let why = Link::open(sh("echo 'ada@box: Permission denied (publickey).' >&2; exit 255")).err().unwrap();
        assert!(refused(&why), "{why}");
        assert!(!refused("ssh: connect to host box port 22: Connection refused"));
        let mut l = Link::open(sh("")).unwrap();
        assert!(l.run(b"kill -9 $$", Duration::from_secs(5), lines).is_err(), "the connection went away");
    }

    #[test]
    fn a_machine_that_refuses_is_left_alone_for_longer_each_time() {
        let tries_in = |secs: u64, refused: bool| {
            let (mut at, mut n) = (0, 0);
            while at <= secs {
                n += 1;
                at += pause(n, refused).as_secs();
            }
            n
        };
        assert_eq!(tries_in(600, true), 3, "fail2ban's usual limit is 5 in 10 minutes");
        assert!(tries_in(600, false) < 10);
        assert_eq!(pause(40, false), Duration::from_secs(160));
        assert_eq!(pause(0, true), Duration::ZERO);
    }
}
