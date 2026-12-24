//! The distros WSL has on this device, which of them run, and readers for the agents people run inside them. A distro
//! that isn't running is never touched, since reaching into it could start it.

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kairos_core::sources::wsl::{distro_root, windows_path, Copied, Wsl};
use kairos_core::sources::{antigravity, claude, codex, opencode, Source};
use serde_json::Value;

const CHECK_EVERY: Duration = Duration::from_secs(60);
const LIST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Distros {
    /// The registry key's id (a GUID in braces) and the distro's name.
    pub all: Vec<(String, String)>,
    pub default: Option<String>,
}

impl Distros {
    pub fn by_id(&self, id: &str) -> Option<&str> {
        let bare = |s: &str| s.trim_matches(|c| c == '{' || c == '}').to_ascii_lowercase();
        self.all.iter().find(|(i, _)| bare(i) == bare(id)).map(|(_, n)| n.as_str())
    }

    pub fn by_name(&self, name: &str) -> Option<&str> {
        self.all.iter().find(|(_, n)| n.eq_ignore_ascii_case(name)).map(|(_, n)| n.as_str())
    }

    pub fn default_name(&self) -> Option<&str> {
        self.default.as_deref().and_then(|d| self.by_id(d))
    }
}

#[cfg(windows)]
pub fn installed() -> Distros {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ, RRF_RT_REG_SZ,
    };

    const LXSS: &str = r"Software\Microsoft\Windows\CurrentVersion\Lxss";
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let get = |key: &str, name: &str| -> Option<String> {
        let (key, name) = (wide(key), wide(name));
        let mut buf = [0u16; 512];
        let mut len = (buf.len() * 2) as u32;
        let rc = unsafe {
            RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, null_mut(), buf.as_mut_ptr().cast(), &mut len)
        };
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        (rc == ERROR_SUCCESS).then(|| String::from_utf16_lossy(&buf[..end]))
    };
    let mut h: HKEY = null_mut();
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, wide(LXSS).as_ptr(), 0, KEY_READ, &mut h) } != ERROR_SUCCESS {
        return Distros::default();
    }
    let mut ids = Vec::new();
    for i in 0.. {
        let mut buf = [0u16; 256];
        let mut len = buf.len() as u32;
        let rc = unsafe { RegEnumKeyExW(h, i, buf.as_mut_ptr(), &mut len, null(), null_mut(), null_mut(), null_mut()) };
        if rc != ERROR_SUCCESS {
            break;
        }
        ids.push(String::from_utf16_lossy(&buf[..len as usize]));
    }
    unsafe { RegCloseKey(h) };
    let all = ids.into_iter().filter_map(|id| Some((id.clone(), get(&format!(r"{LXSS}\{id}"), "DistributionName")?))).collect();
    Distros { all, default: get(LXSS, "DefaultDistribution") }
}

#[cfg(not(windows))]
pub fn installed() -> Distros {
    Distros::default()
}

/// What `wsl.exe --list` prints: UTF-16 unless WSL_UTF8 is set, one name a line.
fn parse_list(out: &[u8]) -> Vec<String> {
    let text = if out.contains(&0) {
        String::from_utf16_lossy(&out.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>())
    } else {
        String::from_utf8_lossy(out).into_owned()
    };
    text.lines().map(|l| l.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')).filter(|l| !l.is_empty()).map(String::from).collect()
}

/// The installed distros running now. wsl.exe only runs when the registry lists a distro, so a device without WSL never
/// starts it.
fn running(d: &Distros) -> Vec<String> {
    if d.all.is_empty() {
        return Vec::new();
    }
    let mut cmd = Command::new("wsl.exe");
    cmd.args(["--list", "--running", "--quiet"]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
    let Ok(mut child) = cmd.spawn() else { return Vec::new() };
    let Some(mut out) = child.stdout.take() else {
        let _ = child.kill();
        return Vec::new();
    };
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    let deadline = Instant::now() + LIST_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Vec::new();
            }
        }
    };
    // It exits with an error when no distro runs.
    let Ok(out) = rx.recv_timeout(Duration::from_secs(2)) else { return Vec::new() };
    if !status.success() {
        return Vec::new();
    }
    parse_list(&out).iter().filter_map(|n| d.by_name(n).map(String::from)).collect()
}

/// The Linux homes in a running distro that Windows can read.
fn homes(distro: &str) -> Vec<String> {
    let root = distro_root(distro);
    let mut homes: Vec<String> = fs::read_dir(root.join("home"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().to_str().map(|n| format!("/home/{n}")))
        .collect();
    if fs::read_dir(root.join("root")).is_ok() {
        homes.push("/root".into());
    }
    homes
}

/// The Linux home `home` as Windows reaches it in each distro, when it's one whose logs are read here.
pub fn homes_at(home: &str) -> Vec<PathBuf> {
    if home != "/root" && !home.starts_with("/home/") {
        return Vec::new();
    }
    installed().all.iter().filter_map(|(_, distro)| windows_path(&distro_root(distro), home)).collect()
}

/// Whether `host`, as a prompt shows it (up to the first dot), is the distro itself and not a machine reached over ssh.
pub fn own_host(root: &Path, host: &str) -> bool {
    let name = fs::read_to_string(root.join("etc").join("hostname")).ok().or_else(|| std::env::var("COMPUTERNAME").ok());
    name.is_some_and(|n| n.trim().split('.').next().is_some_and(|n| n.eq_ignore_ascii_case(host)))
}

fn file_name(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' { c } else { '_' }).collect()
}

/// Claude Code, Codex, OpenCode and Antigravity as they keep their logs in a Linux home. OpenCode's database is read from
/// a copy in `copies`.
fn readers(distro: &str, home: &str, copies: &Path) -> Vec<Box<dyn Source>> {
    let Some(win) = windows_path(&distro_root(distro), home) else { return Vec::new() };
    let db = [".local", "share", "opencode", "opencode.db"].iter().fold(win.clone(), |p, c| p.join(c));
    let copy = copies.join(file_name(distro)).join(file_name(home)).join("opencode.db");
    let inside = |inner: Box<dyn Source>| -> Box<dyn Source> { Box::new(Wsl::new(distro, home, inner)) };
    vec![
        inside(Box::new(claude::Claude::in_wsl(vec![win.join(".claude").join("projects")], distro_root(distro)))),
        inside(Box::new(codex::Codex::without_t3(vec![win.join(".codex").join("sessions")]))),
        inside(Box::new(Copied::new(db, copy.clone(), Box::new(opencode::OpenCode::new(copy))))),
        inside(Box::new(antigravity::Antigravity::in_wsl(vec![win.join(".gemini").join("antigravity-cli")]))),
    ]
}

pub struct Readers {
    copies: PathBuf,
    made: HashSet<(String, String)>,
    sources: Vec<(String, Box<dyn Source>)>,
    running: Vec<String>,
    checked: Option<Instant>,
}

impl Readers {
    pub fn new(copies: PathBuf) -> Readers {
        Readers { copies, made: HashSet::new(), sources: Vec::new(), running: Vec::new(), checked: None }
    }

    /// Once a minute: which distros run, and readers for homes not seen before, picking up from `saved`.
    pub fn refresh(&mut self, saved: &Value) {
        if self.checked.is_some_and(|t| t.elapsed() < CHECK_EVERY) {
            return;
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        let last = self.checked.map(|t| now - t.elapsed().as_secs_f64());
        self.checked = Some(Instant::now());
        self.running = running(&installed());
        for distro in &self.running {
            for home in homes(distro) {
                if !self.made.insert((distro.clone(), home.clone())) {
                    continue;
                }
                for mut s in readers(distro, &home, &self.copies) {
                    if let Some(v) = saved.get(s.name()) {
                        s.restore(v);
                    } else if let Some(t) = last {
                        // Not there at the last look, while kairosd ran: what it holds from since then is work.
                        s.start_at(t);
                    }
                    self.sources.push((distro.clone(), s));
                }
            }
        }
    }

    /// The readers whose distro runs.
    pub fn running(&mut self) -> impl Iterator<Item = &mut Box<dyn Source>> {
        let on = &self.running;
        self.sources.iter_mut().filter(move |(d, _)| on.contains(d)).map(|(_, s)| s)
    }

    pub fn all(&self) -> impl Iterator<Item = &Box<dyn Source>> {
        self.sources.iter().map(|(_, s)| s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_distros_come_from_what_wsl_prints() {
        let utf16: Vec<u8> = "Ubuntu-24.04\r\ndocker-desktop\r\n\r\n".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(parse_list(&utf16), ["Ubuntu-24.04", "docker-desktop"]);
        assert_eq!(parse_list(b"\xef\xbb\xbfDebian\n"), ["Debian"]);
        assert!(parse_list(b"").is_empty());
    }

    #[test]
    fn distros_are_found_by_id_or_name() {
        let d = Distros {
            all: vec![("{0A1B}".into(), "Ubuntu-24.04".into()), ("{FFEE}".into(), "Debian".into())],
            default: Some("{ffee}".into()),
        };
        assert_eq!(d.by_id("0a1b"), Some("Ubuntu-24.04"));
        assert_eq!(d.by_id("{0A1B}"), Some("Ubuntu-24.04"));
        assert_eq!(d.by_name("ubuntu-24.04"), Some("Ubuntu-24.04"));
        assert_eq!(d.by_name("Arch"), None);
        assert_eq!(d.default_name(), Some("Debian"));
    }

    #[test]
    fn each_home_gets_its_own_readers_saved_under_their_own_names() {
        let names: Vec<_> = readers("Ubuntu", "/home/ada", Path::new("/k/wsl")).iter().map(|s| (s.name(), s.harness())).collect();
        assert_eq!(
            names,
            [
                ("claude_code@wsl:Ubuntu:/home/ada", "claude-code"),
                ("codex@wsl:Ubuntu:/home/ada", "codex"),
                ("opencode@wsl:Ubuntu:/home/ada", "opencode"),
                ("antigravity@wsl:Ubuntu:/home/ada", "antigravity"),
            ]
        );
    }

    #[test]
    fn a_prompt_from_another_machine_is_not_the_distro() {
        let root = std::env::temp_dir().join(format!("kairos-wsl-host-{}", std::process::id()));
        fs::create_dir_all(root.join("etc")).unwrap();
        fs::write(root.join("etc").join("hostname"), "DESKTOP-ADA.lan\n").unwrap();
        assert!(own_host(&root, "desktop-ada"));
        assert!(!own_host(&root, "server"));
        let _ = fs::remove_dir_all(&root);
    }
}
