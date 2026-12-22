//! The agent runs on a Linux server reached over ssh or mosh, with Kairos only on this side of it. On Linux the server is
//! this machine itself, through an sshd of the run's own whose logins have the run's home. On Windows it is WSL (whose
//! home is one Kairos doesn't look for there) and on a Mac a Linux VM called box that lab.yml starts, which has
//! /tmp/lima in common with the Mac. It needs root there and rewrites the account's ssh config, so it only runs in CI.

use std::cell::Cell;
use std::fs;
use std::io::Write;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use portable_pty::CommandBuilder;

use crate::harness::output;

/// ssh-direct has no ssh config to go by. ssh-add adds the server by hand, the others wait for Kairos to find it.
/// ssh-names reaches it by another address once the agent is opened again.
pub const SCENARIOS: [&str; 9] = ["ssh", "mosh", "ssh-tmux", "ssh-screen", "ssh-shared", "ssh-direct", "ssh-names", "ssh-add", "wsl-ssh"];
/// The home in WSL. Kairos on Windows reads the homes it knows there by itself.
pub const WSL_HOME: &str = "/opt/box";

pub struct Server {
    /// The WSL distro.
    distro: Option<String>,
    /// The run's folder for it on this side, with the key.
    dir: PathBuf,
    /// The folder it reads its own files from, as this side and as it names it.
    files: PathBuf,
    there: String,
    /// `-p PORT user@host`, for a person who types it all.
    address: Vec<String>,
    opened: Cell<bool>,
}

/// What a plain `ssh` starts, on Windows its own and not Git's.
pub fn ssh() -> PathBuf {
    match std::env::var_os("SystemRoot") {
        Some(root) if cfg!(windows) => PathBuf::from(root).join("System32").join("OpenSSH").join("ssh.exe"),
        _ => "ssh".into(),
    }
}

fn quoted(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

impl Server {
    pub fn start(run: &Path, home: &Path, distro: Option<&str>) -> Result<Server> {
        if std::env::var_os("CI").is_none() {
            bail!("the ssh scenarios rewrite this account's ssh config, so they only run in CI");
        }
        let dir = run.join("server");
        fs::create_dir_all(&dir)?;
        let (files, there, home_there) = match distro {
            Some(d) => (PathBuf::from(format!(r"\\wsl$\{d}\opt\box-sshd")), "/opt/box-sshd".to_string(), WSL_HOME.to_string()),
            None => (dir.clone(), dir.display().to_string(), home.display().to_string()),
        };
        fs::create_dir_all(&files)?;
        let mut server = Server { distro: distro.map(String::from), dir, files, there, address: Vec::new(), opened: Cell::new(false) };
        let keygen = ssh().with_file_name(if cfg!(windows) { "ssh-keygen.exe" } else { "ssh-keygen" });
        output(Command::new(keygen).args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(server.dir.join("key")))?;
        if distro.is_some() {
            fs::copy(server.dir.join("key.pub"), server.files.join("key.pub"))?;
        }

        let port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
        let at = |name: &str| format!("{}/{name}", server.there);
        let conf = format!(
            "Port {port}\nHostKey {}\nPidFile {}\nAuthorizedKeysFile {}\nStrictModes no\nUsePAM no\n\
             PasswordAuthentication no\nPermitRootLogin yes\nSetEnv HOME={home_there} LANG=C.UTF-8\n",
            at("host"), at("pid"), at("key.pub")
        );
        fs::write(server.files.join("sshd_config"), conf)?;
        // What many a login prints before anything else.
        fs::write(home.join(".bashrc"), "echo Welcome to box\n")?;
        // Without this screen waits after Esc for more of a longer key.
        fs::write(home.join(".screenrc"), "startup_message off\nmaptimeout 0\n")?;
        // An account with no password set can't sign in without PAM.
        let user = if distro.is_some() { "root".into() } else { output(Command::new("id").arg("-un"))? };
        // On Linux it's this machine, whose kairosd isn't to be seen from there.
        let own = if cfg!(target_os = "linux") { "setsid unshare -pf --mount-proc" } else { "" };
        server.root(&format!(
            "mkdir -p /run/sshd; usermod -p '*' {user}; rm -f {0} {0}.pub; ssh-keygen -q -t ed25519 -N '' -f {0} || exit 1
             if [ -n '{own}' ]; then {own} /usr/sbin/sshd -D -f {1} -E {2} </dev/null >/dev/null 2>&1 & else /usr/sbin/sshd -f {1} -E {2}; fi",
            at("host"), at("sshd_config"), at("sshd.log")
        ))?;

        let ip = if cfg!(target_os = "macos") {
            server.root("ip -4 -o addr show lima0 | awk '{print $4}' | cut -d/ -f1")?
        } else {
            "127.0.0.1".into()
        };
        server.address = vec!["-p".into(), port.to_string(), format!("{user}@{ip}")];
        let own = PathBuf::from(std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).context("no home folder")?).join(".ssh");
        fs::create_dir_all(&own)?;
        let conf = format!(
            "Host box\n  HostName {ip}\n  Port {port}\n  User {user}\n  IdentityFile {}\n  StrictHostKeyChecking no\n  UserKnownHostsFile /dev/null\n  LogLevel ERROR\n",
            server.dir.join("key").display().to_string().replace('\\', "/")
        );
        fs::write(own.join("config"), conf)?;
        let until = Instant::now() + Duration::from_secs(10);
        while let Err(e) = output(Command::new(ssh()).args(["box", "true"])) {
            if Instant::now() > until {
                bail!("the lab's sshd lets nobody in: {e}: {}", fs::read_to_string(server.files.join("sshd.log")).unwrap_or_default());
            }
            sleep(Duration::from_millis(300));
        }
        Ok(server)
    }

    /// Runs a script there as root.
    fn root(&self, script: &str) -> Result<String> {
        let mut cmd = match &self.distro {
            Some(d) => {
                let mut c = Command::new("wsl.exe");
                c.args(["-d", d, "-u", "root", "--", "sh"]);
                c
            }
            None if cfg!(target_os = "macos") => {
                let mut c = Command::new("limactl");
                c.args(["shell", "--workdir", "/", "box", "sudo", "sh"]);
                c
            }
            None => {
                let mut c = Command::new("sudo");
                c.args(["-n", "sh"]);
                c
            }
        };
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        child.stdin.take().context("no stdin")?.write_all(script.as_bytes())?;
        let out = child.wait_with_output()?;
        if !out.status.success() {
            bail!("{script}: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// What a person does once.
    pub fn set_up(&self, scenario: &str, kairosd: &Path, kd: &Path) -> Result<()> {
        if scenario == "ssh-add" {
            return self.kairos(&["remote", "add", "box"], kairosd, kd, |_| true);
        }
        // What kairosd writes once it's on in settings. The run's kairosd has no account to follow.
        fs::create_dir_all(kd)?;
        fs::write(kd.join("remotes.json"), r#"{"on":true,"machines":[]}"#).context("remotes.json")
    }

    pub fn doctor(&self, kairosd: &Path, kd: &Path) -> Result<()> {
        self.kairos(&["doctor"], kairosd, kd, |l| l.starts_with("remote"))
    }

    fn kairos(&self, words: &[&str], kairosd: &Path, kd: &Path, show: impl Fn(&str) -> bool) -> Result<()> {
        let kairos = kairosd.with_file_name(if cfg!(windows) { "kairos.exe" } else { "kairos" });
        let said = Command::new(&kairos).args(words).env("KAIROS_DIR", kd).output().context("kairos")?;
        let said = String::from_utf8_lossy(&said.stdout).into_owned() + &String::from_utf8_lossy(&said.stderr);
        said.lines().filter(|l| show(l)).for_each(|l| eprintln!("lab: {l}"));
        Ok(())
    }

    /// A terminal that signs in and starts the agent from the shell there.
    pub fn command(&self, scenario: &str, bin: &str, args: &[String], project: &str, env: &[(String, String)]) -> Result<CommandBuilder> {
        let path = if cfg!(target_os = "linux") { std::env::var("PATH")? } else { "/usr/local/bin:/usr/bin:/bin".into() };
        let mut script = format!("cd {}\nexport PATH={}\n", quoted(project), quoted(&path));
        for (k, v) in env {
            script += &format!("export {k}={}\n", quoted(v));
        }
        let words: Vec<String> = std::iter::once(bin.to_string()).chain(args.iter().cloned()).map(|w| quoted(&w)).collect();
        script += &format!("{}\nexit 0\n", words.join(" "));
        fs::write(self.files.join("agent.sh"), script)?;
        let script = format!("{}/agent.sh", self.there);
        let run = format!("bash {script}");
        let mut cmd = if scenario == "mosh" { CommandBuilder::new("mosh") } else { CommandBuilder::new(ssh()) };
        match scenario {
            "mosh" => cmd.args(["box", "--", "bash", &script]),
            "ssh-tmux" => cmd.args(["-t", "box", &format!("tmux new-session {}", quoted(&run))]),
            "ssh-screen" => cmd.args(["-t", "box", &format!("screen {run}")]),
            // The window's ssh goes through a connection another one opened, so it has none of its own.
            "ssh-shared" => {
                let shared = self.shared();
                let _ = Command::new(ssh())
                    .args(["-o", "ControlMaster=auto", "-o", "ControlPersist=600", "-S", &shared, "box", "true"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                cmd.args(["-S", &shared, "-t", "box", &run])
            }
            "ssh-names" if self.opened.get() => cmd.args(["-t", "-o", "HostName=127.0.0.2", "box", &run]),
            "ssh-direct" => {
                cmd.args(["-t", "-i", "key", "-o", "StrictHostKeyChecking=no", "-o", "UserKnownHostsFile=/dev/null", "-o", "LogLevel=ERROR"]);
                cmd.args(&self.address);
                cmd.arg(&run);
                cmd.cwd(&self.dir);
            }
            _ => cmd.args(["-t", "box", &run]),
        }
        self.opened.set(true);
        cmd.env("TERM", "xterm-256color");
        if cfg!(unix) {
            cmd.env("LANG", if cfg!(target_os = "macos") { "en_US.UTF-8" } else { "C.UTF-8" });
        }
        cmd.env_remove("TMUX");
        cmd.env_remove("STY");
        Ok(cmd)
    }

    // A socket's path can't be long.
    fn shared(&self) -> String {
        std::env::temp_dir().join(format!("lab-shared-{}", std::process::id())).display().to_string()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = Command::new(ssh()).args(["box", "tmux kill-server; screen -X quit; pkill mosh-server"]).output();
        if cfg!(unix) {
            let _ = Command::new("ssh").args(["-S", &self.shared(), "-O", "exit", "box"]).output();
        }
        // CI keeps the run's folder and can't read root's files.
        let kill = if cfg!(target_os = "linux") { "pkill -KILL -f 'sshd -D -f '" } else { "kill $(cat pid)" };
        let _ = self.root(&format!("cd {} && {kill}; rm -f host; chmod a+r *", self.there));
        let _ = fs::remove_file(self.dir.join("key"));
    }
}
