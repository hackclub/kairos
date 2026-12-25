//! Editor time for VS Code connected to WSL. The WakaTime plugin runs inside the distro in such a window, and WSL's
//! localhost isn't Windows'. So Kairos puts a forwarder in the distro that VS Code starts with its server, and points the
//! plugin at it through the environment, which leaves the distro's WakaTime config alone. See `wsl_editor/`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde_json::Value;

use crate::sources::wsl::{distro_root, windows_path};

/// On localhost inside WSL.
pub const PORT: u16 = 24818;
/// On a heartbeat request `kairos wsl-relay` brought: the distro whose paths it names.
pub const HEADER: &str = "X-Kairos-Wsl";

/// How long kairosd may take over a distro's heartbeats. `kairos wsl-relay` waits a little longer, so what it gave up on
/// is never passed on as well.
pub const PATIENCE: Duration = Duration::from_secs(12);

/// In Kairos's data folder, there once a distro has been set up: a random UUID the forwarder knows its callers by.
pub const TOKEN_FILE: &str = "wsl-editor.key";

/// For `sh -s -- <kairos.exe> <token>` inside the distro.
pub fn install_script() -> String {
    let port = PORT.to_string();
    [
        ("@ENV@", include_str!("wsl_editor/env.sh")),
        ("@FORWARD_SH@", include_str!("wsl_editor/forward.sh")),
        ("@FORWARD_JS@", include_str!("wsl_editor/forward.js")),
        ("@REMOVE@", include_str!("wsl_editor/remove.sh")),
    ]
    .iter()
    .fold(include_str!("wsl_editor/install.sh").to_string(), |script, (mark, file)| script.replace(mark, file.trim_end()))
    .replace("@PORT@", &port)
    .replace('\r', "")
}

/// For `sh -s` inside the distro.
pub fn remove_script() -> String {
    include_str!("wsl_editor/remove.sh").replace('\r', "")
}

const WAIT: Duration = Duration::from_secs(30);

pub fn command() -> Command {
    let mut cmd = Command::new("wsl.exe");
    cmd.env("WSL_UTF8", "1").env_remove("WSLENV");
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
    cmd
}

/// Runs `script` as the owner of `home` and gives what it exited with. `wsl.exe -d` starts a distro that isn't running,
/// so only call this for one that is.
pub fn run(distro: &str, home: &str, script: &str, args: &[&str]) -> Result<i32> {
    let user = home.rsplit('/').next().unwrap_or_default();
    let mut cmd = command();
    cmd.args(["-d", distro, "-u", user, "-e", "sh", "-s", "--"]).args(args);
    cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = cmd.spawn().context("running wsl.exe")?;
    let mut stdin = child.stdin.take().context("no stdin for wsl.exe")?;
    let script = script.to_string();
    thread::spawn(move || stdin.write_all(script.as_bytes()));
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            return status.code().context("wsl.exe was stopped");
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    bail!("wsl.exe did not finish")
}

/// The share of the distro a request names, when the name can only be a distro's.
pub fn share(distro: &str) -> Option<PathBuf> {
    let named = distro.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    (named && !distro.trim_matches('.').is_empty()).then(|| distro_root(distro))
}

/// Heartbeats from inside the distro at `root` with their Linux paths as this side reaches them, so they're filed under
/// the same projects as the agents' work there.
pub fn local(body: &Value, root: &Path) -> Value {
    match body {
        Value::Array(list) => Value::Array(list.iter().map(|h| local_one(h, root)).collect()),
        one => local_one(one, root),
    }
}

fn local_one(heartbeat: &Value, root: &Path) -> Value {
    let mut out = heartbeat.clone();
    let Some(entity) = heartbeat.get("entity").and_then(Value::as_str) else { return out };
    let Some(here) = windows_path(root, entity) else { return out };
    out["entity"] = Value::from(here.to_string_lossy().into_owned());
    // wakatime-cli's count of slashes up to the project folder, counted again in the path it is here.
    let folder = heartbeat.get("project_root_count").and_then(Value::as_u64).and_then(|n| {
        let end = entity.match_indices('/').nth(usize::try_from(n).ok()?.checked_sub(1)?)?.0;
        windows_path(root, &entity[..end])
    });
    if let Some(folder) = folder {
        out["project_root_count"] = Value::from(folder.to_string_lossy().matches(['\\', '/']).count() + 1);
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn linux_paths_become_the_shares_and_the_project_folder_keeps_its_place() {
        let root = share("Ubuntu-24.04").unwrap();
        let body = json!([
            { "entity": "/home/ada/my proj/src/main.rs", "project_root_count": 4, "time": 5.0, "lineno": 3, "is_write": true },
            { "entity": "/mnt/c/Users/ada/site/a.js", "project_root_count": 6 },
            { "entity": "Claude 0505d47f", "type": "app" },
        ]);
        assert_eq!(
            local(&body, &root),
            json!([
                { "entity": r"\\wsl$\Ubuntu-24.04\home\ada\my proj\src\main.rs", "project_root_count": 7, "time": 5.0, "lineno": 3, "is_write": true },
                // A drive WSL mounts is that drive itself.
                { "entity": r"C:\Users\ada\site\a.js", "project_root_count": 4 },
                { "entity": "Claude 0505d47f", "type": "app" },
            ])
        );
        let one = json!({ "entity": "/root/x.py" });
        assert_eq!(local(&one, &root), json!({ "entity": r"\\wsl$\Ubuntu-24.04\root\x.py" }));
    }

    #[test]
    fn only_a_distros_name_makes_a_share() {
        for bad in ["", ".", "..", r"a\b", "a/b", "a b", "$x"] {
            assert_eq!(share(bad), None, "{bad:?}");
        }
        assert_eq!(share("Debian"), Some(PathBuf::from(r"\\wsl$\Debian")));
    }

    #[test]
    fn the_install_script_carries_every_file() {
        let script = install_script();
        for part in ["server-env-setup", "ask on", "server.listen(24818, '127.0.0.1')", "rm -rf .kairos-wsl", "--install-extension hackatime.hackatime-time-tracker"] {
            assert!(script.contains(part), "{part}");
        }
        assert!(!script.contains("@PORT@") && !script.contains("@ENV@") && !script.contains("@REMOVE@") && !script.contains("@FORWARD"), "{script}");
    }

    /// The scripts as they run in a distro, with shell stand-ins for wslpath, kairos.exe and VS Code's server.
    #[cfg(target_os = "linux")]
    struct Distro {
        dir: PathBuf,
    }

    #[cfg(target_os = "linux")]
    impl Distro {
        fn new(tag: &str) -> Distro {
            let dir = std::env::temp_dir().join(format!("kairos-wsl-editor-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let d = Distro { dir };
            for folder in ["home/.vscode-server", "bin", "c/Kairos", "c/Windows"] {
                std::fs::create_dir_all(d.path(folder)).unwrap();
            }
            d.program("bin/wslpath", &format!("case \"$2\" in 'C:\\') echo '{0}/c/';; *) echo '{0}/c/Kairos/kairos.exe';; esac", d.dir.display()));
            d.kairos("on hackatime");
            d
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.dir.join(rel)
        }

        fn program(&self, rel: &str, script: &str) {
            use std::os::unix::fs::PermissionsExt;
            std::fs::create_dir_all(self.path(rel).parent().unwrap()).unwrap();
            std::fs::write(self.path(rel), format!("#!/bin/sh\n{script}\n")).unwrap();
            std::fs::set_permissions(self.path(rel), std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        /// A kairos.exe that says yes to the questions in `yes`.
        fn kairos(&self, yes: &str) {
            self.program("c/Kairos/kairos.exe", &format!("case \" {yes} \" in *\" $2 \"*) exit 0;; esac\nexit 1"));
        }

        fn server(&self) {
            let ext = self.path("home/.vscode-server/extensions/hackatime.hackatime-time-tracker-1.0.0");
            let log = self.path("home/code.log");
            self.program(
                "home/.vscode-server/bin/c1/bin/code-server",
                &format!("echo \"$1\" >> '{}'\ncase $1 in --install-extension) mkdir -p '{1}';; *) rm -rf '{1}';; esac", log.display(), ext.display()),
            );
            self.program("home/.vscode-server/bin/c1/node", "[ \"$1\" = -e ] || echo \"$@\" > \"$HOME/forwarded\"");
        }

        fn sh(&self, script: &str, args: &[&str]) -> (i32, String) {
            let mut child = Command::new("sh")
                .args(["-s", "--"])
                .args(args)
                .env_clear()
                .env("HOME", self.path("home"))
                .env("PATH", format!("{}:/usr/bin:/bin", self.path("bin").display()))
                .env("WSL_DISTRO_NAME", "Ubuntu-24.04")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(script.as_bytes()).unwrap();
            let out = child.wait_with_output().unwrap();
            (out.status.code().unwrap(), String::from_utf8(out.stdout).unwrap())
        }

        fn install(&self) -> i32 {
            self.sh(&install_script(), &[r"C:\Kairos\kairos.exe", "tok-1"]).0
        }

        /// The environment VS Code's server gets, started the way Remote-WSL's wslServer.sh does it.
        fn env(&self) -> Vec<String> {
            let start = r#"[ -f "$HOME/.vscode-server/server-env-setup" ] && . "$HOME/.vscode-server/server-env-setup"
env | grep -E '^(WAKATIME|HACKATIME)_' | sort
true"#;
            self.sh(start, &[]).1.lines().map(String::from).collect()
        }

        /// A server start, waiting for what env.sh leaves running beside it.
        fn start(&self) -> Vec<String> {
            let _ = std::fs::remove_file(self.path("home/forwarded"));
            let env = self.env();
            if env.iter().any(|v| v == URL) {
                for _ in 0..100 {
                    let added = ["home/.vscode-server/extensions", "home/.kairos-wsl/added.vscode-server"].iter().any(|p| self.path(p).exists());
                    if self.path("home/forwarded").exists() && added {
                        break;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                thread::sleep(Duration::from_millis(100));
            }
            env
        }

        fn read(&self, rel: &str) -> Option<String> {
            std::fs::read_to_string(self.path(rel)).ok()
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for Distro {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[cfg(target_os = "linux")]
    const EXT: &str = "home/.vscode-server/extensions/hackatime.hackatime-time-tracker-1.0.0";
    #[cfg(target_os = "linux")]
    const URL: &str = "WAKATIME_API_URL=http://127.0.0.1:24818/tok-1/Ubuntu-24.04/wakatime/v1";

    #[cfg(target_os = "linux")]
    #[test]
    fn installing_keeps_their_setup_and_a_server_start_adds_the_plugin_once() {
        let d = Distro::new("install");
        d.server();
        std::fs::write(d.path("home/.vscode-server/server-env-setup"), "export THEIRS=1").unwrap();
        assert_eq!(d.install(), 0);
        assert_eq!(d.install(), 0);
        assert_eq!(
            d.read("home/.vscode-server/server-env-setup").unwrap(),
            "export THEIRS=1\n# kairos: editor time in WSL\n[ -f \"$HOME/.kairos-wsl/env.sh\" ] && . \"$HOME/.kairos-wsl/env.sh\"\n"
        );
        assert_eq!(d.read("home/code.log"), None, "nothing is added to a server that's already running");
        d.start();
        assert_eq!(d.read("home/code.log").unwrap(), "--install-extension\n");
        std::fs::remove_dir_all(d.path(EXT)).unwrap();
        d.start();
        assert!(!d.path(EXT).exists(), "taken out by the person");

        // Deleting VS Code's folder is the usual fix for a broken WSL connection.
        std::fs::remove_dir_all(d.path("home/.vscode-server")).unwrap();
        d.server();
        assert_eq!(d.install(), 0);
        d.start();
        assert!(d.path(EXT).exists());

        let theirs = Distro::new("has-plugin");
        theirs.server();
        std::fs::create_dir_all(theirs.path("home/.vscode-server/extensions/wakatime.vscode-wakatime-30.0.0")).unwrap();
        theirs.install();
        theirs.start();
        assert_eq!(theirs.read("home/code.log"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_server_is_pointed_at_kairos_only_when_that_loses_nothing() {
        let d = Distro::new("env");
        d.server();
        d.install();
        let with_key = ["HACKATIME_API_KEY=tok-1".to_string(), "WAKATIME_API_KEY=tok-1".into(), URL.into()];
        assert_eq!(d.start(), with_key);
        let forwarded = d.read("home/forwarded").expect("the forwarder was started");
        assert!(forwarded.contains(".kairos-wsl/forward.js ") && forwarded.trim().ends_with("/c/Kairos/kairos.exe tok-1"), "{forwarded}");
        let over_ssh = r#"unset WSL_DISTRO_NAME; . "$HOME/.vscode-server/server-env-setup"; env | grep -E '^(WAKATIME|HACKATIME)_'; true"#;
        assert_eq!(d.sh(over_ssh, &[]).1, "");

        let cfg = |text: &str| std::fs::write(d.path("home/.wakatime.cfg"), text).unwrap();
        let hackatime = "[settings]\napi_url = https://hackatime.hackclub.com/api/hackatime/v1\napi_key = abc\n";
        cfg(hackatime);
        assert_eq!(d.env(), [URL], "their own key, and no second one beside it");
        d.kairos("on");
        assert_eq!(d.env(), [""; 0], "Windows doesn't pass on to Hackatime");
        d.kairos("on hackatime");
        cfg("[settings]\napi_key = waka_abc\n");
        assert_eq!(d.env(), [""; 0], "their heartbeats go to WakaTime.com");
        cfg(&format!("{hackatime}proxy = http://10.0.0.1:3128\n"));
        assert_eq!(d.env(), [""; 0]);
        std::fs::remove_file(d.path("home/.wakatime.cfg")).unwrap();
        d.kairos("on");
        let own = r#"export WAKATIME_API_KEY=mine token=t; . "$HOME/.vscode-server/server-env-setup"; echo "$WAKATIME_API_KEY $token $WAKATIME_API_URL""#;
        assert_eq!(d.sh(own, &[]).1, "mine t \n", "a key from their shell's setup");
        assert!(d.path("home/.kairos-wsl").exists() && d.path(EXT).exists());
        d.program("c/Kairos/kairos.exe", "exit 3");
        assert_eq!(d.env(), [""; 0], "kairos wakatime off");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_forwarder_hands_kairos_only_the_plugins_calls_and_goes_offline_when_it_cant() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};

        // VS Code brings its own node into a distro. A machine without one has nothing to run this with.
        if Command::new("node").arg("-v").output().is_err() {
            return;
        }
        let d = Distro::new("forward");
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let run = d.path("run");
        std::fs::create_dir_all(&run).unwrap();
        let script = include_str!("wsl_editor/forward.js").replace("@PORT@", &port.to_string()).replace("/run/WSL", run.to_str().unwrap());
        std::fs::write(d.path("forward.js"), script).unwrap();
        // The session it was started from has ended, and another one is open.
        let open = run.join(format!("{}_interop", std::process::id()));
        for socket in [&open, &run.join("4194999_interop")] {
            std::fs::write(socket, "").unwrap();
        }
        d.program("kairos", "echo \"$WSL_INTEROP\" > \"$HOME/interop\"\necho \"$@\" >> \"$HOME/asked\"\n[ \"$(cat)\" = gone ] && exit 1\nprintf '202\\n{\"ok\":1}'");
        let node = || {
            let mut c = Command::new("node");
            c.arg(d.path("forward.js")).arg(d.path("kairos")).arg("tok").env("HOME", d.path("home")).env("WSL_INTEROP", run.join("4194998_interop"));
            c.spawn().unwrap()
        };
        let mut first = node();
        let ask = |path: &str, extra: &str, body: &str| {
            let mut stream = (0..100)
                .find_map(|_| TcpStream::connect(("127.0.0.1", port)).map_err(|_| thread::sleep(Duration::from_millis(50))).ok())
                .expect("the forwarder listens");
            let head = format!("POST {path} HTTP/1.1\r\nhost: x\r\nuser-agent: cli/1\r\nx-machine-name: box\r\nconnection: close\r\n{extra}content-length: {}\r\n\r\n", body.len());
            stream.write_all(format!("{head}{body}").as_bytes()).unwrap();
            let mut answer = String::new();
            stream.read_to_string(&mut answer).unwrap();
            (answer[9..12].to_string(), answer)
        };
        let beats = "/tok/Ubuntu-24.04/wakatime/v1/users/current/heartbeats.bulk";
        let (status, answer) = ask(beats, "", "[]");
        assert!(status == "202" && answer.contains(r#"{"ok":1}"#), "{answer}");
        assert_eq!(d.read("home/asked").unwrap().trim_end(), "wsl-relay POST /wakatime/v1/users/current/heartbeats.bulk Ubuntu-24.04 cli/1 box");
        assert_eq!(d.read("home/interop").unwrap().trim_end(), open.to_str().unwrap());
        assert_eq!(ask(beats, "", "gone").0, "503");
        assert_eq!(ask(&beats.replace("tok", "other"), "", "[]").0, "404");
        assert_eq!(ask(beats, "origin: http://evil.example\r\n", "[]").0, "404");
        assert_eq!(ask("/tok/Ubuntu-24.04/wakatime/v1/users/current/projects", "", "[]").0, "404");
        assert_eq!(d.read("home/asked").unwrap().lines().count(), 2);
        assert!((0..100).any(|_| {
            thread::sleep(Duration::from_millis(50));
            d.path("forward.pid").exists()
        }));
        assert!(node().wait().unwrap().success(), "one forwarder is enough");
        let _ = first.kill();
        let _ = first.wait();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn turned_off_takes_the_added_plugin_out_until_it_is_on_again() {
        let d = Distro::new("off");
        d.server();
        d.install();
        d.start();
        assert!(d.path(EXT).exists());
        d.program("c/Kairos/kairos.exe", "exit 1");
        let kept = d.env();
        assert_eq!((kept.len(), kept.last().map(String::as_str)), (3, Some(URL)), "Kairos was quit, so the plugin keeps its heartbeats");
        assert!(d.path(EXT).exists());
        d.program("c/Kairos/kairos.exe", "exec sleep 60");
        let asked = Instant::now();
        assert_eq!(d.env().len(), 3);
        assert!(asked.elapsed() < Duration::from_secs(20), "VS Code waits for it");
        d.program("c/Kairos/kairos.exe", "exit 3");
        assert_eq!(d.env(), [""; 0]);
        assert!(!d.path(EXT).exists() && d.path("home/.kairos-wsl").exists());
        d.kairos("on");
        d.start();
        assert!(d.path(EXT).exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn once_kairos_is_uninstalled_it_takes_itself_out_of_the_distro() {
        let d = Distro::new("gone");
        d.server();
        std::fs::write(d.path("home/.vscode-server/server-env-setup"), "export THEIRS=1\n").unwrap();
        d.install();
        d.start();
        // An update swaps kairos.exe while kairosd.exe stays.
        std::fs::write(d.path("c/Kairos/kairosd.exe"), "").unwrap();
        std::fs::remove_file(d.path("c/Kairos/kairos.exe")).unwrap();
        assert_eq!(d.env().len(), 3);
        assert!(d.path("home/.kairos-wsl").exists());
        std::fs::remove_file(d.path("c/Kairos/kairosd.exe")).unwrap();
        assert_eq!(d.env(), [""; 0]);
        assert!(!d.path("home/.kairos-wsl").exists() && !d.path(EXT).exists());
        assert_eq!(d.read("home/.vscode-server/server-env-setup").unwrap(), "export THEIRS=1\n");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_lost_config_and_a_linked_setup_file_do_no_harm() {
        let d = Distro::new("harm");
        d.server();
        std::fs::write(d.path("home/dotfile"), "export THEIRS=1\n").unwrap();
        let setup = d.path("home/.vscode-server/server-env-setup");
        std::os::unix::fs::symlink(d.path("home/dotfile"), &setup).unwrap();
        assert_eq!(d.install(), 0);
        assert!(d.read("home/dotfile").unwrap().contains("kairos-wsl/env.sh"));
        std::fs::remove_file(d.path("home/.kairos-wsl/config")).unwrap();
        let server = r#". "$HOME/.vscode-server/server-env-setup"; echo "server $THEIRS""#;
        assert_eq!(d.sh(server, &[]), (0, "server 1\n".into()));
        assert_eq!(d.sh(&remove_script(), &[]).0, 0);
        assert!(setup.is_symlink());
        assert_eq!(d.read("home/dotfile").unwrap(), "export THEIRS=1\n");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn removing_leaves_the_plugin_where_their_own_key_keeps_it_working() {
        let d = Distro::new("remove");
        d.server();
        d.install();
        d.start();
        std::fs::write(d.path("home/.wakatime.cfg"), "[settings]\napi_key = abc\n").unwrap();
        assert_eq!(d.sh(&remove_script(), &[]).0, 0);
        assert!(!d.path("home/.kairos-wsl").exists() && d.path(EXT).exists());
        assert_eq!(d.read("home/.vscode-server/server-env-setup"), None, "only Kairos's lines were in it");
    }
}
