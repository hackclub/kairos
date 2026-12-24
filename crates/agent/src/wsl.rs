//! The distros WSL has on this device, which of them are held open by another process, and readers for the agents people
//! run inside them. A distro with no live wslhost.exe is left alone after draining, since touching `\\wsl$` wakes it or
//! keeps it from idling out.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kairos_core::sources::wsl::{distro_root, windows_path, Copied, Wsl};
use kairos_core::sources::{claude, codex, opencode, Source};
use serde_json::Value;

const HOMES_EVERY: Duration = Duration::from_secs(60);
pub const TAIL_PASSES: u8 = 2;

#[derive(Default)]
pub struct Drain {
    tail: HashMap<String, u8>,
}

impl Drain {
    pub fn touch(&mut self, distro: &str) {
        self.tail.insert(distro.to_ascii_lowercase(), TAIL_PASSES);
    }

    pub fn expired(&mut self, watched: &[String], held: &[String]) -> Vec<String> {
        let mut drop = Vec::new();
        for d in watched {
            let key = d.to_ascii_lowercase();
            if held.iter().any(|h| h.eq_ignore_ascii_case(d)) {
                self.tail.insert(key, TAIL_PASSES);
            } else {
                let left = self.tail.entry(key.clone()).or_insert(TAIL_PASSES);
                if *left == 0 {
                    self.tail.remove(&key);
                    drop.push(d.clone());
                } else {
                    *left -= 1;
                }
            }
        }
        self.tail.retain(|k, _| watched.iter().any(|w| w.eq_ignore_ascii_case(k)));
        drop
    }
}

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

#[cfg(any(windows, test))]
pub fn distro_id_flag(args: &[String]) -> Option<&str> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a.eq_ignore_ascii_case("--distro-id") {
            return it.next().map(String::as_str).filter(|s| !s.is_empty());
        }
        if let Some((k, v)) = a.split_once('=') {
            if k.eq_ignore_ascii_case("--distro-id") && !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

fn held(d: &Distros, host_ids: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for id in host_ids {
        if let Some(name) = d.by_id(id) {
            if !out.iter().any(|n: &String| n == name) {
                out.push(name.to_string());
            }
        }
    }
    out
}

pub fn held_distros() -> Vec<String> {
    let d = installed();
    if d.all.is_empty() {
        return Vec::new();
    }
    held(&d, &crate::platform::wsl_host_ids())
}

pub fn path_distro(path: &Path) -> Option<String> {
    let raw = path.to_string_lossy();
    let norm = raw.replace('/', "\\");
    let rest = norm.strip_prefix(r"\\?\UNC\").or_else(|| norm.strip_prefix(r"\\"))?;
    let (host, tail) = rest.split_once('\\')?;
    if !host.eq_ignore_ascii_case("wsl$") && !host.eq_ignore_ascii_case("wsl.localhost") {
        return None;
    }
    let distro = tail.split('\\').next().filter(|d| !d.is_empty())?;
    Some(distro.to_string())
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

/// Claude Code, Codex and OpenCode as they keep their logs in a Linux home. OpenCode's database is read from a copy in
/// `copies`.
fn readers(distro: &str, home: &str, copies: &Path) -> Vec<Box<dyn Source>> {
    let Some(win) = windows_path(&distro_root(distro), home) else { return Vec::new() };
    let db = [".local", "share", "opencode", "opencode.db"].iter().fold(win.clone(), |p, c| p.join(c));
    let copy = copies.join(file_name(distro)).join(file_name(home)).join("opencode.db");
    let inside = |inner: Box<dyn Source>| -> Box<dyn Source> { Box::new(Wsl::new(distro, home, inner)) };
    vec![
        inside(Box::new(claude::Claude::in_wsl(vec![win.join(".claude").join("projects")], distro_root(distro)))),
        inside(Box::new(codex::Codex::without_t3(vec![win.join(".codex").join("sessions")]))),
        inside(Box::new(Copied::new(db, copy.clone(), Box::new(opencode::OpenCode::new(copy))))),
    ]
}

pub struct Readers {
    copies: PathBuf,
    made: HashSet<(String, String)>,
    sources: Vec<(String, Box<dyn Source>)>,
    polling: Vec<String>,
    tail: HashMap<String, u8>,
    homes_at: HashMap<String, Instant>,
    since: HashMap<String, f64>,
    checked: Option<Instant>,
}

impl Readers {
    pub fn new(copies: PathBuf) -> Readers {
        Readers {
            copies,
            made: HashSet::new(),
            sources: Vec::new(),
            polling: Vec::new(),
            tail: HashMap::new(),
            homes_at: HashMap::new(),
            since: HashMap::new(),
            checked: None,
        }
    }

    /// Which distros have a live wslhost.exe (plus two draining passes after the last one exits), and readers for homes
    /// not seen before, picking up from `saved`.
    pub fn refresh(&mut self, saved: &Value) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        let held = held_distros();
        let copies = self.copies.clone();
        self.refresh_with(saved, Instant::now(), now, &held, homes, |distro, home| readers(distro, home, &copies));
    }

    fn refresh_with(
        &mut self,
        saved: &Value,
        at: Instant,
        now: f64,
        held: &[String],
        mut list_homes: impl FnMut(&str) -> Vec<String>,
        mut make_readers: impl FnMut(&str, &str) -> Vec<Box<dyn Source>>,
    ) {
        let last = self.checked.map(|t| now - at.saturating_duration_since(t).as_secs_f64());
        self.checked = Some(at);

        let mut polling = Vec::new();
        for distro in held {
            if !polling.contains(distro) {
                polling.push(distro.clone());
            }
            self.tail.insert(distro.clone(), TAIL_PASSES);
        }
        self.tail.retain(|distro, left| {
            if polling.contains(distro) {
                return true;
            }
            if *left == 0 {
                return false;
            }
            *left -= 1;
            polling.push(distro.clone());
            true
        });
        self.polling = polling;

        for distro in held {
            if self.homes_at.get(distro).is_some_and(|t| at.saturating_duration_since(*t) < HOMES_EVERY) {
                continue;
            }
            if let Some(t) = last {
                self.since.entry(distro.clone()).or_insert(t);
            }
            let found = list_homes(distro);
            if found.is_empty() {
                continue;
            }
            self.homes_at.insert(distro.clone(), at);
            let start = self.since.remove(distro).or(last);
            for home in found {
                if !self.made.insert((distro.clone(), home.clone())) {
                    continue;
                }
                for mut s in make_readers(distro, &home) {
                    if let Some(v) = saved.get(s.name()) {
                        s.restore(v);
                    } else if let Some(t) = start {
                        // Not there at the last look, while kairosd ran: what it holds from since then is work.
                        s.start_at(t);
                    }
                    self.sources.push((distro.clone(), s));
                }
            }
        }
    }

    /// The readers whose distro is held open or draining after its last wslhost.exe exited.
    pub fn running(&mut self) -> impl Iterator<Item = &mut Box<dyn Source>> {
        let on = &self.polling;
        self.sources.iter_mut().filter(move |(d, _)| on.contains(d)).map(|(_, s)| s)
    }

    pub fn all(&self) -> impl Iterator<Item = &Box<dyn Source>> {
        self.sources.iter().map(|(_, s)| s)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    use kairos_core::sources::Found;
    use serde_json::json;

    use super::*;

    struct FakeSource {
        name: &'static str,
        polls: Arc<AtomicU32>,
        offset: u64,
        started: Option<f64>,
    }

    impl Source for FakeSource {
        fn name(&self) -> &'static str {
            self.name
        }
        fn harness(&self) -> &'static str {
            "codex"
        }
        fn poll(&mut self) -> Vec<Found> {
            self.polls.fetch_add(1, Ordering::Relaxed);
            self.offset += 10;
            Vec::new()
        }
        fn state(&self) -> Value {
            json!({ "offset": self.offset, "started": self.started })
        }
        fn restore(&mut self, state: &Value) {
            self.offset = state.get("offset").and_then(Value::as_u64).unwrap_or(0);
        }
        fn start_at(&mut self, t: f64) {
            self.started = Some(t);
        }
    }

    #[test]
    fn distro_ids_come_from_wslhost_command_lines() {
        let session = vec!["--distro-id".into(), "{0A1B}".into(), "--vm-id".into(), "{9999}".into()];
        let equals = vec!["wslhost.exe".into(), "--distro-id={FFEE}".into()];
        let vm_only = vec!["--vm-id".into(), "{9999}".into(), "--handle".into(), "2404".into()];
        assert_eq!(distro_id_flag(&session), Some("{0A1B}"));
        assert_eq!(distro_id_flag(&equals), Some("{FFEE}"));
        assert_eq!(distro_id_flag(&vm_only), None);

        let d = Distros {
            all: vec![("{0A1B}".into(), "Ubuntu-24.04".into()), ("{FFEE}".into(), "Debian".into())],
            default: Some("{ffee}".into()),
        };
        let ids = vec!["{0a1b}".into(), "{0A1B}".into(), "{DEAD}".into(), "ffee".into()];
        assert_eq!(held(&d, &ids), ["Ubuntu-24.04", "Debian"]);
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
    fn wsl_paths_name_their_distro() {
        assert_eq!(path_distro(Path::new(r"\\wsl$\Ubuntu-24.04\home\ada\proj")).as_deref(), Some("Ubuntu-24.04"));
        assert_eq!(path_distro(Path::new(r"\\wsl.localhost\Ubuntu-24.04\home\ada")).as_deref(), Some("Ubuntu-24.04"));
        assert_eq!(path_distro(Path::new(r"\\?\UNC\wsl$\Ubuntu-24.04\home\ada")).as_deref(), Some("Ubuntu-24.04"));
        assert_eq!(path_distro(Path::new(r"\\?\UNC\WSL.LOCALHOST\Debian\app")).as_deref(), Some("Debian"));
        assert_eq!(path_distro(Path::new(r"C:\Users\ada\proj")), None);
        assert_eq!(path_distro(Path::new(r"\\server\share\repo")), None);
        assert_eq!(path_distro(Path::new("/home/ada/proj")), None);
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

    #[test]
    fn readers_poll_only_while_held_drain_two_passes_and_keep_offsets() {
        let saved = json!({ "codex@wsl:Ubuntu:/home/ada": { "offset": 40 } });
        let polls = Arc::new(AtomicU32::new(0));
        let mut homes_calls = 0u32;
        let mut readers = Readers::new(PathBuf::from("/k/wsl"));
        let t0 = Instant::now();
        let make = |p: &Arc<AtomicU32>| {
            let p = p.clone();
            move |_d: &str, _h: &str| -> Vec<Box<dyn Source>> {
                vec![Box::new(FakeSource { name: "codex@wsl:Ubuntu:/home/ada", polls: p.clone(), offset: 0, started: None })]
            }
        };

        readers.refresh_with(&saved, t0, 100.0, &[], |_| { homes_calls += 1; vec!["/home/ada".into()] }, make(&polls));
        assert_eq!(homes_calls, 0, "stopped distro is never touched");
        assert_eq!(readers.running().count(), 0);

        let ubuntu = vec!["Ubuntu".to_string()];
        readers.refresh_with(&saved, t0 + Duration::from_secs(3), 103.0, &ubuntu, |_| { homes_calls += 1; vec!["/home/ada".into()] }, make(&polls));
        assert_eq!(homes_calls, 1);
        for s in readers.running() {
            s.poll();
        }
        assert_eq!(polls.load(Ordering::Relaxed), 1);
        assert_eq!(readers.all().next().unwrap().state()["offset"], 50, "picked up from saved offset 40");

        readers.refresh_with(&saved, t0 + Duration::from_secs(6), 106.0, &ubuntu, |_| { homes_calls += 1; vec!["/home/ada".into()] }, make(&polls));
        assert_eq!(homes_calls, 1, "does not re-scan /home every 3s");
        for s in readers.running() {
            s.poll();
        }
        assert_eq!(polls.load(Ordering::Relaxed), 2);

        // Last wslhost.exe exits: keep polling for two draining passes, then stop touching the distro.
        readers.refresh_with(&saved, t0 + Duration::from_secs(9), 109.0, &[], |_| { homes_calls += 1; vec!["/home/ada".into()] }, make(&polls));
        assert_eq!(homes_calls, 1);
        for s in readers.running() {
            s.poll();
        }
        assert_eq!(polls.load(Ordering::Relaxed), 3, "tail pass 1");

        readers.refresh_with(&saved, t0 + Duration::from_secs(12), 112.0, &[], |_| { homes_calls += 1; vec!["/home/ada".into()] }, make(&polls));
        for s in readers.running() {
            s.poll();
        }
        assert_eq!(polls.load(Ordering::Relaxed), 4, "tail pass 2");

        readers.refresh_with(&saved, t0 + Duration::from_secs(15), 115.0, &[], |_| { homes_calls += 1; vec!["/home/ada".into()] }, make(&polls));
        assert_eq!(readers.running().count(), 0, "stops polling after two draining passes");
        assert_eq!(readers.all().count(), 1, "keeps reader and its offsets");
        assert_eq!(readers.all().next().unwrap().state()["offset"], 80);

        // Distro starts again: picks up from saved in-memory offset without recreating the reader.
        readers.refresh_with(&saved, t0 + Duration::from_secs(40), 140.0, &ubuntu, |_| { homes_calls += 1; vec!["/home/ada".into()] }, make(&polls));
        for s in readers.running() {
            s.poll();
        }
        assert_eq!(polls.load(Ordering::Relaxed), 5);
        assert_eq!(readers.all().next().unwrap().state()["offset"], 90);
    }

    #[test]
    fn cold_boot_retries_homes_and_preserves_start_time() {
        let polls = Arc::new(AtomicU32::new(0));
        let mut readers = Readers::new(PathBuf::from("/k/wsl"));
        let t0 = Instant::now();
        let ubuntu = vec!["Ubuntu".to_string()];
        let make = |p: &Arc<AtomicU32>| {
            let p = p.clone();
            move |_d: &str, _h: &str| -> Vec<Box<dyn Source>> {
                vec![Box::new(FakeSource { name: "codex@wsl:Ubuntu:/home/ada", polls: p.clone(), offset: 0, started: None })]
            }
        };

        readers.refresh_with(&Value::Null, t0, 100.0, &[], |_| Vec::new(), make(&polls));
        readers.refresh_with(&Value::Null, t0 + Duration::from_secs(3), 103.0, &ubuntu, |_| Vec::new(), make(&polls));
        assert_eq!(readers.all().count(), 0);

        readers.refresh_with(&Value::Null, t0 + Duration::from_secs(6), 106.0, &ubuntu, |_| vec!["/home/ada".into()], make(&polls));
        assert_eq!(readers.all().count(), 1);
        assert_eq!(readers.all().next().unwrap().state()["started"], json!(100.0));
    }

    #[test]
    fn drain_keeps_wsl_watches_for_two_passes_then_drops_them() {
        let mut d = Drain::default();
        let watched = vec!["Ubuntu-24.04".to_string()];
        d.touch("Ubuntu-24.04");
        assert!(d.expired(&watched, &watched).is_empty());
        assert!(d.expired(&watched, &[]).is_empty(), "grace pass 1");
        assert!(d.expired(&watched, &[]).is_empty(), "grace pass 2");
        assert_eq!(d.expired(&watched, &[]), watched, "unwatched after two passes");
    }
}
