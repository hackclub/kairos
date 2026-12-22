use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use crate::classify::{normalize, Procs, Tree};

pub struct ProcFs {
    tree: Tree,
    ttys: HashMap<u32, u64>,
}

fn parse_stat_ppid_tty(buf: &[u8]) -> Option<(u32, u64)> {
    let rparen = buf.iter().rposition(|&b| b == b')')?;
    let rest = std::str::from_utf8(buf.get(rparen + 1..)?).ok()?;
    let mut fields = rest.split_ascii_whitespace();
    let _state = fields.next()?;
    let ppid = fields.next()?.parse::<u32>().ok()?;
    let _pgrp = fields.next()?;
    let _session = fields.next()?;
    let tty = fields.next().and_then(|s| s.parse::<i64>().ok()).and_then(|t| u64::try_from(t).ok()).unwrap_or(0);
    Some((ppid, tty))
}

impl ProcFs {
    pub fn scan() -> ProcFs {
        let mut tree = Tree::default();
        let mut ttys = HashMap::new();
        let mut path = String::with_capacity(32);
        let mut buf = [0u8; 512];
        for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
            let name = entry.file_name();
            let Some(pid) = name.to_str().and_then(|n| n.parse::<u32>().ok()) else {
                continue;
            };
            path.clear();
            let _ = write!(&mut path, "/proc/{pid}/stat");
            let Ok(mut f) = File::open(&path) else { continue };
            let Ok(n) = f.read(&mut buf) else { continue };
            let Some((pp, tty)) = parse_stat_ppid_tty(&buf[..n]) else { continue };
            tree.insert(pid, pp);
            if tty != 0 {
                ttys.insert(pid, tty);
            }
        }
        ProcFs { tree, ttys }
    }

    pub fn show(&mut self, owner: u32, pids: &[u32]) {
        self.tree.show(owner, pids);
    }
}

/// When the pty was last read, from `/dev/pts`.
pub fn tty_atime(dev: u64) -> Option<f64> {
    let matching = |p: PathBuf| fs::metadata(&p).ok().filter(|m| m.rdev() == dev);
    let minor = (dev & 0xff) | ((dev >> 12) & 0xfff00);
    let meta = matching(PathBuf::from(format!("/dev/pts/{minor}")))
        .or_else(|| fs::read_dir("/dev/pts").ok()?.flatten().find_map(|e| matching(e.path())))?;
    crate::platform::ttys::secs(meta.accessed().ok()?)
}

impl Procs for ProcFs {
    const TITLE_HINTS: bool = false;

    fn tree(&self) -> &Tree {
        &self.tree
    }

    fn name(&self, pid: u32) -> String {
        self.exe(pid)
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .map(|n| normalize(n.trim_end_matches(" (deleted)")))
            .unwrap_or_default()
    }

    fn comm(&self, pid: u32) -> String {
        fs::read_to_string(format!("/proc/{pid}/comm")).map(|s| normalize(s.trim())).unwrap_or_default()
    }

    fn exe(&self, pid: u32) -> Option<PathBuf> {
        fs::read_link(format!("/proc/{pid}/exe")).ok()
    }

    fn cwd(&self, pid: u32) -> Option<PathBuf> {
        fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }

    fn local_port(&self, pid: u32) -> Option<u16> {
        crate::ports::connected_port(pid)
    }

    // kairosd starts with the desktop, before a shell's startup files start or find an ssh-agent.
    fn agent_socket(&self, pid: u32) -> Option<String> {
        let env = fs::read(format!("/proc/{pid}/environ")).ok()?;
        let value = env.split(|&c| c == 0).find_map(|v| v.strip_prefix(b"SSH_AUTH_SOCK="))?;
        Some(String::from_utf8_lossy(value).into_owned())
    }

    fn cmdline(&self, pid: u32) -> Vec<String> {
        fs::read(format!("/proc/{pid}/cmdline"))
            .map(|b| {
                b.split(|&c| c == 0)
                    .filter(|a| !a.is_empty())
                    .map(|a| String::from_utf8_lossy(a).into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn tty(&self, pid: u32) -> Option<u64> {
        self.ttys.get(&pid).copied()
    }

    fn typed_into(&self, tty: u64) -> bool {
        // No backend tells keys from other input, so a read within the idle window stands in for the last keystroke.
        // Linux moves a terminal's read time in 8 s steps (it hides typing rhythm), so allow one more step.
        let recent = super::presence::IDLE_AFTER.as_secs_f64() + 8.0;
        tty_atime(tty).is_some_and(|read| read >= crate::now() - recent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::Procs;

    #[test]
    fn a_pty_read_is_seen_and_its_process_named() {
        crate::platform::ttys::check_a_real_terminal(tty_atime, |pid| ProcFs::scan().tty(pid));
    }
}

