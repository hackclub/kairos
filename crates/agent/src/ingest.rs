use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::Duration;

use kairos_core::event::{Event, Kind, VERSION};
use anyhow::{bail, Result};

use crate::diag::diag;
use crate::{now, Msg};

fn accept(line: &str) -> Option<Event> {
    let mut e: Event = serde_json::from_str(line).ok()?;
    let allowed = matches!(e.kind, Kind::Prompt { .. } | Kind::AgentStart { .. } | Kind::ReplyDone { .. });
    if e.v != VERSION || !allowed {
        return None;
    }
    if !e.ts.is_finite() || e.ts <= 0.0 {
        e.ts = now();
    }
    Some(e)
}

/// `replacing`: this one took over from another kairosd, which can still hold its socket for a moment, or for good when a
/// driver keeps one of its threads.
pub fn listen(sock: PathBuf, replacing: bool, tx: Sender<Msg>) -> Result<()> {
    if sock.exists() {
        if !replacing && UnixStream::connect(&sock).is_ok() {
            bail!("another kairosd is already listening on {}", sock.display());
        }
        let _ = fs::remove_file(&sock);
    }
    // Only hooks use it, so without it (no runtime folder, a path too long for a socket) tracking goes on.
    let listener = match UnixListener::bind(&sock) {
        Ok(l) => l,
        Err(e) => {
            diag!("kairosd: hooks can't reach it, no socket at {}: {e}", sock.display());
            return Ok(());
        }
    };
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o600))?;
    thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let tx = tx.clone();
            thread::spawn(move || {
                let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
                for line in BufReader::new(conn).lines().map_while(Result::ok) {
                    if let Some(e) = accept(&line) {
                        let _ = tx.send(Msg::Hook(e));
                    }
                }
            });
        }
    });
    Ok(())
}

pub fn drain_spool(spool: &Path, tx: &Sender<Msg>) {
    let taken = spool.with_extension("jsonl.ingest");
    if fs::rename(spool, &taken).is_err() && !taken.exists() {
        return;
    }
    let Ok(text) = fs::read_to_string(&taken) else { return };
    let mut n = 0;
    for e in text.lines().filter_map(accept) {
        let _ = tx.send(Msg::Hook(e));
        n += 1;
    }
    let _ = fs::remove_file(&taken);
    diag!("kairosd: ingested {n} spooled events");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracking_goes_on_without_a_place_for_the_socket() {
        let gone = std::env::temp_dir().join(format!("kairos-no-runtime-{}", std::process::id()));
        assert!(listen(gone.join("kairos.sock"), false, std::sync::mpsc::channel().0).is_ok());
    }

    #[test]
    fn one_that_takes_over_gets_the_socket_the_old_one_still_holds() {
        use std::io::Write;
        let sock = std::env::temp_dir().join(format!("kairos-held-{}.sock", std::process::id()));
        let _ = fs::remove_file(&sock);
        let _old = UnixListener::bind(&sock).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        assert!(listen(sock.clone(), false, tx.clone()).is_err(), "another one is running");
        listen(sock.clone(), true, tx).unwrap();
        let hook = Event::new(5.0, None, Kind::AgentStart { session: "s".into() });
        writeln!(UnixStream::connect(&sock).unwrap(), "{}", serde_json::to_string(&hook).unwrap()).unwrap();
        assert!(matches!(rx.recv_timeout(Duration::from_secs(5)), Ok(Msg::Hook(_))));
        let _ = fs::remove_file(&sock);
    }
}
