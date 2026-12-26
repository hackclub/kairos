//! Machines the person works on over ssh or mosh, from a terminal here. Kairos can't see the processes there, so while a
//! terminal window's ssh or mosh is connected to one it asks the machine over ssh which programs that login runs (see the
//! agent's `remote`), and it reads the agents' logs from a copy it keeps here, the way WSL homes are read through `\\wsl$`.
//! Everything else (the window in front, presence) is this device's own.
//!
//! `remotes.json` in the data folder has the machines and whether kairosd finds more of them by itself:
//! `{"on": true, "machines": [{"name": "box", "ssh": ["box"], "home": "/home/ada", "mount": "<data>/remotes/box"}]}`.

use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::child;

/// ssh's config can run programs of the person's own (`Match exec`).
const CONFIG_LIMIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
pub struct Remotes {
    /// On in settings: a machine is added once a window here that is signed in to it shows an agent.
    pub on: bool,
    pub machines: Vec<Remote>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
pub struct Remote {
    pub name: String,
    /// What `ssh` is given to reach the machine: options like `-p 2222`, then a host from ~/.ssh/config or user@host.
    pub ssh: Vec<String>,
    /// The other ways the person reached it: by its address, or by its name in another network.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also: Vec<Vec<String>>,
    /// `Look::id`, empty when it isn't known.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    /// The home folder there, where the agents keep their logs.
    pub home: String,
    /// Where the copy of that home's agent logs and repo configs is kept here.
    pub mount: PathBuf,
    /// Removed while `on`: left alone from then on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skip: bool,
}

impl Remotes {
    /// Turned on or off in settings. Off, only the machines to leave alone are kept, for when it's on again.
    pub fn turned(mut self, on: bool) -> Remotes {
        self.on = on;
        self.machines.retain(|r| on || r.skip);
        self
    }
}

/// None until it was on once, or the first `kairos remote` command.
pub fn load() -> Option<Remotes> {
    load_from(&crate::paths::data_dir().join("remotes.json"))
}

pub fn save(all: &Remotes) -> anyhow::Result<()> {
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

/// `machine` is a `Remote`'s `ssh`, and `agent` the ssh-agent the person's own ssh uses: the one kairosd was started with
/// can be another, or none.
pub fn login(machine: &[String], agent: Option<&str>) -> Command {
    let mut cmd = ssh();
    let (host, options) = machine.split_last().map_or(("", machine), |(h, o)| (h.as_str(), o));
    // A connection of its own: one that shares the person's keeps their ssh from closing. What their config adds for
    // working there (forwarded ports, a command to run) isn't for this one. ssh goes by the first of each option it's given.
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
    cmd.args(options).args(["--", host, "exec sh"]);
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
    let mut cmd = ssh();
    cmd.arg("-G").args(args).stdin(Stdio::null()).stderr(Stdio::null());
    let text = child::text(&mut cmd, CONFIG_LIMIT)?;
    let value = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix(' ').map(str::to_lowercase));
    Some(Endpoint { user: value("user")?, host: value("hostname")?, port: value("port")? })
}

const LOGS: [&str; 5] =
    [".claude/projects", ".codex/sessions", ".gemini/antigravity/brain", ".gemini/antigravity-cli/brain", ".gemini/antigravity-ide/brain"];
pub const OPENCODE: &str = ".local/share/opencode/opencode.db";
pub const KILO: &str = ".local/share/kilo/kilo.db";

/// A script for `look`, which reads what it prints.
pub fn look_script() -> String {
    format!(
        r#"uname -s
cd && pwd -P
find / -maxdepth 0 -printf 'find\n' 2>/dev/null || echo
pgrep -u "$(id -u)" -x kairosd >/dev/null && echo kairosd || echo
s=$(df -P . 2>/dev/null | awk 'NR > 1 {{print $1}}')
case $s in *:/*) ;; *) s=$(cat /etc/machine-id 2>/dev/null); s=${{s:+"$s $(uname -n)"}};; esac
echo "$s"
for d in {}; do find "$d" -type f -name '*.jsonl' -printf '%T@\t%p\n' 2>/dev/null | sort -rn | head -n 1; done
find {OPENCODE} {KILO} -printf '%T@\t%p\n' 2>/dev/null
"#,
        LOGS.join(" ")
    )
}

/// What a login tells about its machine.
#[derive(Debug, PartialEq)]
pub struct Look {
    pub home: String,
    /// Kairos runs there too.
    pub kairosd: bool,
    /// The same whatever name the home was reached by: the machine's own id and name, or where a network home is kept,
    /// and the home's path. Empty when the machine has no id, as in many containers.
    pub id: String,
    /// The last written log of each agent and when that was.
    newest: Vec<(f64, String)>,
}

/// The error is why Kairos can't work with the machine.
pub fn look(said: &[String]) -> Result<Look, String> {
    let [os, home, find, kairosd, id, newest @ ..] = said else { return Err("it gave no answer".into()) };
    if os != "Linux" {
        return Err(format!("it runs {os}, and Kairos works with Linux servers for now"));
    }
    if find != "find" {
        return Err("it needs GNU find, from the findutils package".into());
    }
    let newest = newest.iter().filter_map(|l| l.split_once('\t').and_then(|(t, p)| Some((t.parse().ok()?, p.to_string())))).collect();
    let id = if id.is_empty() { String::new() } else { format!("{id} {home}") };
    Ok(Look { home: home.clone(), kairosd: !kairosd.is_empty(), id, newest })
}

impl Look {
    /// Whether an agent's logs there are the ones in `home` here, which are read already: the machine is this device, or a
    /// container that has folders of it.
    pub fn same_logs(&self, home: &Path) -> bool {
        self.newest.iter().any(|(there, rel)| {
            let written = std::fs::metadata(home.join(rel)).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
            let Some(here) = written.map(|d| d.as_secs_f64()) else { return false };
            // A session's log has a name nothing else has, and may have been written since. A database has the same name everywhere.
            if rel.ends_with(".jsonl") { here > there - 1.0 } else { (here - there).abs() < 0.001 }
        })
    }
}

pub fn copies() -> PathBuf {
    crate::paths::data_dir().join("remotes")
}

/// Where the copy of the home of the machine called `name` is kept.
pub fn mount(name: &str) -> PathBuf {
    copies().join(name)
}

/// The copied home that `path` is in, if it's in one.
pub fn home_of(path: &Path) -> Option<PathBuf> {
    let all = copies();
    match path.strip_prefix(&all).ok()?.components().next()? {
        Component::Normal(name) => Some(all.join(name)),
        _ => None,
    }
}

fn load_from(file: &Path) -> Option<Remotes> {
    std::fs::read_to_string(file).ok().and_then(|t| serde_json::from_str(&t).ok())
}

impl Remote {
    /// The folder here for the absolute path `there` on the machine, when it's inside the home.
    pub fn local(&self, there: &str) -> Option<PathBuf> {
        let rest = Path::new(there).strip_prefix(self.home.trim_end_matches('/')).ok()?;
        // One at a time: Windows would keep the `/` between them.
        rest.components().all(|c| matches!(c, Component::Normal(_))).then(|| rest.components().fold(self.mount.clone(), |p, c| p.join(c)))
    }

    /// Every way to reach it.
    pub fn ways(&self) -> impl Iterator<Item = &Vec<String>> {
        std::iter::once(&self.ssh).chain(&self.also)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_in_the_home_map_into_the_mount() {
        let r = Remote { home: "/home/ada/".into(), mount: PathBuf::from("/m/box"), ..Remote::default() };
        assert_eq!(r.local("/home/ada/code/app"), Some(PathBuf::from("/m/box/code/app")));
        assert_eq!(r.local("/home/ada"), Some(PathBuf::from("/m/box")));
        assert_eq!(r.local("/home/adam/x"), None, "whole names only");
        assert_eq!(r.local("/srv/x"), None);
        assert_eq!(r.local("/home/ada/../../etc"), None);
        assert_eq!(home_of(&mount("box").join("code/app")), Some(mount("box")));
        assert_eq!(home_of(&mount("box")), Some(mount("box")));
        assert_eq!(home_of(Path::new("/home/ada")), None);
    }

    #[test]
    fn a_missing_or_broken_file_is_no_choice_yet() {
        let dir = std::env::temp_dir().join(format!("kairos-remotes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("remotes.json");
        assert_eq!(load_from(&f), None);
        std::fs::write(&f, "not json").unwrap();
        assert_eq!(load_from(&f), None);
        std::fs::write(&f, r#"{"on":false,"machines":[{"name":"b","ssh":["-p","22","u@b"],"home":"/home/u","mount":"/m"}]}"#).unwrap();
        let got = load_from(&f).unwrap();
        assert!(!got.on && got.machines[0].ssh == ["-p", "22", "u@b"] && !got.machines[0].skip);
    }

    #[test]
    fn a_login_goes_where_the_persons_own_went_with_options_of_its_own_first() {
        let cmd = login(&["-p".into(), "2222".into(), "-oCompression=no".into(), "ada@box".into()], None);
        let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        assert!(args.ends_with(&["-p", "2222", "-oCompression=no", "--", "ada@box", "exec sh"]), "{args:?}");
        assert!(args.starts_with(&["-T"]));
    }

    #[test]
    fn turned_off_only_the_machines_to_leave_alone_are_kept() {
        let m = |name: &str, skip| Remote { name: name.into(), skip, ..Remote::default() };
        let all = Remotes { on: true, machines: vec![m("box", false), m("work", true)] };
        let off = all.clone().turned(false);
        assert_eq!(off, Remotes { on: false, machines: vec![m("work", true)] });
        assert_eq!(off.turned(true), Remotes { on: true, machines: vec![m("work", true)] });
        assert_eq!(all.clone().turned(true), all);
    }

    #[test]
    fn a_machine_kairos_cant_work_with_says_why() {
        let said = |text: &str| look(&text.lines().map(String::from).collect::<Vec<_>>());
        let empty = Look { home: "/home/ada".into(), kairosd: false, id: String::new(), newest: Vec::new() };
        assert_eq!(said("Linux\n/home/ada\nfind\n\n\n"), Ok(empty));
        assert!(said("Linux\n/home/ada\nfind\nkairosd\n\n").unwrap().kairosd);
        assert!(said("Darwin\n/Users/ada\n\n\n\n").unwrap_err().contains("runs Darwin"));
        assert!(said("Linux\n/root\n\n\n\n").unwrap_err().contains("findutils"));
        assert!(said("").is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_machine_has_one_id_however_it_was_reached() {
        let base = std::env::temp_dir().join(format!("kairos-look-id-{}", std::process::id()));
        let bin = base.join("bin");
        let ask = |home: &str, disk: &str, id: &str| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::create_dir_all(base.join(home)).unwrap();
            std::fs::create_dir_all(&bin).unwrap();
            for (name, says) in [("df", format!("Filesystem Blocks\\n{disk} 1")), ("cat", id.to_string()), ("uname", "box".into())] {
                std::fs::write(bin.join(name), format!("#!/bin/sh\nprintf '{says}\\n'\n")).unwrap();
                std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let script = look_script().replacen("uname -s", "echo Linux", 1);
            let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
            let out = Command::new("sh").args(["-c", &script]).env("HOME", base.join(home)).env("PATH", path).output().unwrap();
            look(&String::from_utf8(out.stdout).unwrap().lines().map(String::from).collect::<Vec<_>>()).unwrap().id
        };
        let ada = ask("ada", "/dev/sda1", "4f2a");
        assert_eq!(ada, format!("4f2a box {}", base.join("ada").canonicalize().unwrap().display()));
        assert_eq!(ada, ask("ada", "/dev/sdb1", "4f2a"));
        assert_ne!(ada, ask("bob", "/dev/sda1", "4f2a"), "another person's home there");
        assert_ne!(ada, ask("ada", "/dev/sda1", "77c1"));
        assert_eq!(ask("ada", "overlay", ""), "", "a container without one");
        assert_eq!(ask("ada", "nas:/home", "4f2a"), ask("ada", "nas:/home", "77c1"), "one home that two machines share");
        std::fs::remove_dir_all(base).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_machine_with_this_devices_own_logs_is_told_from_one_with_a_copy_of_old_ones() {
        let base = std::env::temp_dir().join(format!("kairos-same-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (here, there) = (base.join("here"), base.join("there"));
        let put = |home: &Path, rel: &str, ago: u64| {
            let f = home.join(rel);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            let f = std::fs::File::create(f).unwrap();
            f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(ago)).unwrap();
        };
        let ask = |home: &Path| {
            let out = Command::new("sh").args(["-c", &look_script()]).env("HOME", home).output().unwrap();
            look(&String::from_utf8(out.stdout).unwrap().lines().map(String::from).collect::<Vec<_>>()).unwrap()
        };
        put(&here, ".claude/projects/p/a.jsonl", 500);
        put(&here, OPENCODE, 500);
        put(&there, ".claude/projects/p/a.jsonl", 500);
        put(&there, OPENCODE, 300);
        assert!(ask(&here).same_logs(&here));
        assert!(ask(&there).same_logs(&here), "the last session there is one of this device's");
        put(&there, ".claude/projects/p/b.jsonl", 100);
        assert!(!ask(&there).same_logs(&here), "it has a newer session of its own");
        put(&there, ".codex/sessions/2026/c.jsonl", 100);
        put(&here, ".codex/sessions/2026/c.jsonl", 0);
        assert!(ask(&there).same_logs(&here), "one agent's folder is enough, and it was written to since");
        assert_eq!(ask(&there).home, there.canonicalize().unwrap().display().to_string());
        std::fs::remove_dir_all(base).unwrap();
    }
}
