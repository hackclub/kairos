//! Machines the person works on over ssh or mosh, from a terminal here. Kairos can't see the processes there, so while a
//! terminal window's ssh or mosh is connected to one it asks the machine over ssh which programs that login runs (see the
//! agent's `remote`), and it reads the agents' logs from a copy it keeps here, the way WSL homes are read through `\\wsl$`.
//! Everything else (the window in front, presence) is this device's own.
//!
//! Each machine is a line of `remotes.json` in the data folder:
//! `[{"name": "box", "ssh": "box", "home": "/home/ada", "mount": "<data>/remotes/box"}]`.

use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct Remote {
    pub name: String,
    /// What `ssh` is given to reach the machine: a host from ~/.ssh/config or user@host.
    pub ssh: String,
    /// The home folder there, where the agents keep their logs.
    pub home: String,
    /// Where the copy of that home's agent logs and repo configs is kept here.
    pub mount: PathBuf,
}

pub fn load() -> Vec<Remote> {
    load_from(&crate::paths::data_dir().join("remotes.json"))
}

pub fn save(all: &[Remote]) -> anyhow::Result<()> {
    let file = crate::paths::data_dir().join("remotes.json");
    let part = file.with_extension("json.part");
    std::fs::write(&part, serde_json::to_string_pretty(all)? + "\n")?;
    std::fs::rename(part, file)?;
    Ok(())
}

/// ssh, with no console window on Windows.
pub fn ssh() -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new("ssh");
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
    cmd
}

/// `machine` is a host from ssh's config or user@host, and `agent` the ssh-agent the person's own ssh uses: the one
/// kairosd was started with can be another, or none.
pub fn login(machine: &str, agent: Option<&str>) -> Command {
    let mut cmd = ssh();
    // A connection of its own: one that shares the person's keeps their ssh from closing. What their config adds for
    // working there (forwarded ports, a command to run) isn't for this one.
    cmd.args(["-T", "-a", "-x"]);
    for o in [
        "BatchMode=yes",
        "ConnectTimeout=5",
        "ServerAliveInterval=15",
        "ControlMaster=no",
        "ControlPath=none",
        "ClearAllForwardings=yes",
        "PermitLocalCommand=no",
        "RemoteCommand=none",
        "Compression=yes",
        "LogLevel=ERROR",
    ] {
        cmd.args(["-o", o]);
    }
    cmd.args(["--", machine, "exec sh"]);
    if let Some(a) = agent {
        cmd.env("SSH_AUTH_SOCK", a);
    }
    cmd
}

/// Where ssh goes.
#[derive(Clone, Debug, PartialEq)]
pub struct Endpoint {
    user: String,
    host: String,
    port: String,
}

/// Where ssh would go with `args`, from its own reading of its config (`ssh -G`, which connects to nothing).
pub fn endpoint(args: &[String]) -> Option<Endpoint> {
    let out = ssh().arg("-G").args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok().filter(|o| o.status.success())?;
    let text = String::from_utf8_lossy(&out.stdout);
    let value = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix(' ').map(str::to_lowercase));
    Some(Endpoint { user: value("user")?, host: value("hostname")?, port: value("port")? })
}

/// Where the copy of the home of the machine called `name` is kept.
pub fn mount(name: &str) -> PathBuf {
    crate::paths::data_dir().join("remotes").join(name)
}

/// The copied home that `path` is in, if it's in one.
pub fn home_of(path: &Path) -> Option<PathBuf> {
    let all = crate::paths::data_dir().join("remotes");
    match path.strip_prefix(&all).ok()?.components().next()? {
        Component::Normal(name) => Some(all.join(name)),
        _ => None,
    }
}

fn load_from(file: &Path) -> Vec<Remote> {
    std::fs::read_to_string(file).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

impl Remote {
    /// The folder here for the absolute path `there` on the machine, when it's inside the home.
    pub fn local(&self, there: &str) -> Option<PathBuf> {
        let rest = Path::new(there).strip_prefix(self.home.trim_end_matches('/')).ok()?;
        // One at a time: Windows would keep the `/` between them.
        Some(rest.components().fold(self.mount.clone(), |p, c| p.join(c)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_in_the_home_map_into_the_mount() {
        let r = Remote { name: "box".into(), ssh: "box".into(), home: "/home/ada/".into(), mount: PathBuf::from("/m/box") };
        assert_eq!(r.local("/home/ada/code/app"), Some(PathBuf::from("/m/box/code/app")));
        assert_eq!(r.local("/home/ada"), Some(PathBuf::from("/m/box")));
        assert_eq!(r.local("/home/adam/x"), None, "whole names only");
        assert_eq!(r.local("/srv/x"), None);
        assert_eq!(home_of(&mount("box").join("code/app")), Some(mount("box")));
        assert_eq!(home_of(&mount("box")), Some(mount("box")));
        assert_eq!(home_of(Path::new("/home/ada")), None);
    }

    #[test]
    fn a_missing_or_broken_file_is_no_remotes() {
        let dir = std::env::temp_dir().join(format!("kairos-remotes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("remotes.json");
        assert!(load_from(&f).is_empty());
        std::fs::write(&f, "not json").unwrap();
        assert!(load_from(&f).is_empty());
        std::fs::write(&f, r#"[{"name":"b","ssh":"u@b","home":"/home/u","mount":"/m"}]"#).unwrap();
        assert_eq!(load_from(&f)[0].ssh, "u@b");
    }
}
