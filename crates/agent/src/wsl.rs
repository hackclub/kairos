//! The distros WSL has on this device, which of them run, and readers for the agents people run inside them. A distro
//! that isn't running is never touched, since reaching into it could start it.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kairos_core::sources::wsl::{distro_root, windows_path, Copied, Wsl};
use kairos_core::sources::{antigravity, claude, codex, opencode, Source};
use serde_json::Value;

use crate::classify::{normalize, Procs, Tree};
use crate::now;

const CHECK_EVERY: Duration = Duration::from_secs(60);
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
const INSPECT_TIMEOUT: Duration = Duration::from_secs(2);
const FRESH: Duration = Duration::from_secs(2);
const HOLD: Duration = Duration::from_secs(15);
const FORGET: Duration = Duration::from_secs(3600);
const LOOKING_WINDOW: Duration = Duration::from_secs(5);
const INPUT_WITHIN: f64 = 180.0;

static LAST_INPUT: AtomicU64 = AtomicU64::new(0);
static PRESENT: AtomicBool = AtomicBool::new(true);

pub const ROOT: u32 = 0;

pub fn saw_input(t: f64) {
    LAST_INPUT.fetch_max(t.to_bits(), Ordering::Relaxed);
    PRESENT.store(true, Ordering::Relaxed);
}

pub fn set_present(on: bool) {
    PRESENT.store(on, Ordering::Relaxed);
}

fn input_active() -> bool {
    if !PRESENT.load(Ordering::Relaxed) {
        return false;
    }
    let last = f64::from_bits(LAST_INPUT.load(Ordering::Relaxed));
    if last > 0.0 {
        return now() - last <= INPUT_WITHIN;
    }
    #[cfg(windows)]
    if let Some(ms) = crate::platform::idle_ms() {
        return f64::from(ms) / 1000.0 <= INPUT_WITHIN;
    }
    true
}

struct Entry {
    at: Option<Instant>,
    looked: Instant,
    heard: Option<Instant>,
    got: Option<Shown>,
    asking: bool,
}

#[derive(Default)]
struct Cache {
    entries: Vec<(Target, Entry)>,
}

impl Cache {
    fn poll(&mut self, target: &Target, at: Instant, active: bool) -> (Option<Shown>, bool) {
        self.entries.retain(|(_, e)| e.asking || at.saturating_duration_since(e.looked) < FORGET);
        let i = self.entries.iter().position(|(k, _)| k == target).unwrap_or_else(|| {
            self.entries.push((target.clone(), Entry { at: None, looked: at, heard: None, got: None, asking: false }));
            self.entries.len() - 1
        });
        let e = &mut self.entries[i].1;
        e.looked = at;
        if !active {
            return (e.got.clone(), false);
        }
        let spawn = !e.asking && e.at.is_none_or(|t| at.saturating_duration_since(t) >= FRESH);
        if spawn {
            e.asking = true;
        }
        (e.got.clone(), spawn)
    }

    fn finish(&mut self, target: &Target, done: Instant, result: Option<Shown>) {
        if let Some((_, e)) = self.entries.iter_mut().find(|(k, _)| k == target) {
            e.at = Some(done);
            e.asking = false;
            if result.is_some() {
                e.heard = Some(done);
                e.got = result;
            } else if e.heard.is_none_or(|h| done.saturating_duration_since(h) >= HOLD) {
                e.got = None;
            }
        }
    }

    fn looking(&self, at: Instant) -> bool {
        self.entries
            .iter()
            .any(|(_, e)| e.asking && e.got.is_none() && at.saturating_duration_since(e.looked) < LOOKING_WINDOW)
    }
}

static CACHE: Mutex<Cache> = Mutex::new(Cache { entries: Vec::new() });

pub fn looking() -> bool {
    CACHE.lock().unwrap_or_else(PoisonError::into_inner).looking(Instant::now())
}

pub fn shown(target: &Target) -> Option<Shown> {
    let (got, spawn) = CACHE.lock().unwrap_or_else(PoisonError::into_inner).poll(target, Instant::now(), input_active());
    if spawn {
        let t = target.clone();
        thread::spawn(move || {
            let result = inspect(&t);
            CACHE.lock().unwrap_or_else(PoisonError::into_inner).finish(&t, Instant::now(), result);
        });
    }
    got
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub distro: String,
    pub user: Option<String>,
    pub wt_session: Option<String>,
    pub created_ms: Option<i64>,
}

#[derive(Clone, Default)]
pub struct Shown {
    tree: Tree,
    procs: HashMap<u32, Proc>,
}

#[derive(Clone)]
struct Proc {
    comm: String,
    exe: Option<PathBuf>,
    cwd: Option<PathBuf>,
    args: Vec<String>,
}

impl Shown {
    pub fn is_empty(&self) -> bool {
        self.procs.is_empty()
    }

    pub fn parse(distro: &str, out: &str) -> Option<Shown> {
        let root = distro_root(distro);
        Self::parse_with(out, |p| windows_path(&root, p))
    }

    pub fn parse_with(out: &str, map: impl Fn(&str) -> Option<PathBuf>) -> Option<Shown> {
        let mut s = Shown::default();
        let mut rows = Vec::new();
        for l in out.lines() {
            let f: Vec<&str> = l.split('\t').collect();
            let [pid, ppid, comm, exe, cwd, args] = f[..] else { continue };
            let (Ok(pid), Ok(ppid)) = (pid.parse::<u32>(), ppid.parse::<u32>()) else { continue };
            let mapped = |p: &str| (!p.is_empty()).then(|| map(p)).flatten();
            let args = args.split('\x1f').filter(|a| !a.is_empty()).map(String::from).collect();
            let exe = mapped(exe).or_else(|| (!exe.is_empty()).then(|| PathBuf::from(exe)));
            s.procs.insert(pid, Proc { comm: comm.to_string(), exe, cwd: mapped(cwd), args });
            rows.push((pid, ppid));
        }
        for (pid, ppid) in rows {
            s.tree.insert(pid, if s.procs.contains_key(&ppid) { ppid } else { ROOT });
        }
        (!s.procs.is_empty()).then_some(s)
    }
}

impl Procs for Shown {
    const TITLE_HINTS: bool = false;

    fn tree(&self) -> &Tree {
        &self.tree
    }

    fn name(&self, pid: u32) -> String {
        self.procs
            .get(&pid)
            .and_then(|p| p.exe.as_deref()?.to_str()?.rsplit(['/', '\\']).find(|s| !s.is_empty()).map(normalize))
            .unwrap_or_else(|| self.comm(pid))
    }

    fn comm(&self, pid: u32) -> String {
        self.procs.get(&pid).map(|p| normalize(&p.comm)).unwrap_or_default()
    }

    fn exe(&self, pid: u32) -> Option<PathBuf> {
        self.procs.get(&pid)?.exe.clone()
    }

    fn cwd(&self, pid: u32) -> Option<PathBuf> {
        self.procs.get(&pid)?.cwd.clone()
    }

    fn cmdline(&self, pid: u32) -> Vec<String> {
        self.procs.get(&pid).map(|p| p.args.clone()).unwrap_or_default()
    }

    fn tui_folder(&self, _tui: u32) -> Option<PathBuf> {
        None
    }
}

// Finds the one Linux session matching the foreground Windows tab: first by exact WT_SESSION
// (which Windows Terminal passes into WSL automatically via WSLENV), else by the sole active
// WSL session or an unambiguous /run/WSL/<relay>_interop mtime match against wslhost's start time.
// Never guesses when two sessions cannot be told apart.
const PROBE: &str = r#"
WT=$1 MS=$2
T=$(awk '
  {
    n = split(FILENAME, a, "/")
    p = a[3]
    if (p !~ /^[0-9]+$/) next
    match($0, /\(.*\)/)
    if (!RSTART) next
    c = substr($0, RSTART + 1, RLENGTH - 2)
    split(substr($0, RSTART + RLENGTH + 1), f, " ")
    print p "\t" f[2] "\t" f[5] "\t" c
  }
' /proc/[0-9]*/stat 2>/dev/null)
under() {
  printf '%s\n' "$T" | awk -F'\t' -v r="$1" '
    { k[$2] = k[$2] " " $1 }
    END {
      n = split(r, q, " ")
      for (i = 1; i <= n; i++) if (q[i] != "" && !seen[q[i]]++) { o = o (o ? " " : "") q[i]; list[++m] = q[i] }
      for (h = 1; h <= m; h++) {
        c = split(k[list[h]], a, " ")
        for (j = 1; j <= c; j++) if (a[j] != "" && !seen[a[j]]++) { o = o " " a[j]; list[++m] = a[j] }
      }
      print o
    }
  '
}
SELF=$(printf '%s\n' "$T" | awk -F'\t' -v me="$$" '
  { p[$1] = $2; c[$1] = $4 }
  END {
    x = me
    while (x > 2 && p[x] > 2 && c[p[x]] != "systemd" && c[p[x]] !~ /^init-systemd/) {
      if (c[x] == "SessionLeader") break
      x = p[x]
    }
    print x
  }
')
EX=" $(under "$SELF") "
R=
if [ -n "$WT" ]; then
  W=
  for e in $(grep -lFa -- "WT_SESSION=$WT" /proc/[0-9]*/environ 2>/dev/null); do
    p=${e#/proc/}; p=${p%/environ}
    case $EX in *" $p "*) continue;; esac
    tr '\0' '\n' < "$e" 2>/dev/null | grep -qxF -- "WT_SESSION=$WT" && W="$W $p"
  done
  if [ -n "$W" ]; then
    R=$(printf '%s\n' "$T" | awk -F'\t' -v w=" $W " '
      { p[$1] = $2; tty[$1] = $3 }
      END {
        n = split(w, a, " ")
        for (i = 1; i <= n; i++) if (tty[a[i]] + 0 > 0) keep = keep " " a[i] " "
        if (keep == "") exit
        n = split(keep, a, " ")
        for (i = 1; i <= n; i++) if (index(keep, " " p[a[i]] " ") == 0 && !seen[a[i]]++) o = o (o ? " " : "") a[i]
        print o
      }
    ')
  fi
fi
if [ -z "$R" ]; then
  C=$(printf '%s\n' "$T" | awk -F'\t' -v ex="$EX" '
    { p[$1] = $2; tty[$1] = $3; c[$1] = $4; if ($4 ~ /^Relay\(/) has_relay = 1 }
    END {
      for (i in p) {
        if (index(ex, " " i " ")) continue
        if (tty[i] + 0 <= 0) continue
        if (has_relay) {
          if (c[p[i]] ~ /^Relay\(/) print i ":" p[i]
        } else if (c[p[i]] == "init" && c[i] != "login" && c[i] != "agetty") {
          print i ":" p[i]
        }
      }
    }
  ')
  K= N=0
  for pair in $C; do
    p=${pair%:*}
    wt_val=$(tr '\0' '\n' < "/proc/$p/environ" 2>/dev/null | awk -F= '$1 == "WT_SESSION" { print $2; exit }')
    if [ -n "$wt_val" ] && [ "$wt_val" != "$WT" ]; then continue; fi
    K="$K $pair"; N=$((N + 1))
  done
  if [ "$N" -eq 1 ]; then
    only=${K# }
    R=${only%:*}
  elif [ "$N" -gt 1 ] && [ -n "$MS" ]; then
    ROWS=
    BAD=0
    for pair in $K; do
      p=${pair%:*}; rel=${pair#*:}
      st=$(stat -c '%Y %y' "/run/WSL/${rel}_interop" 2>/dev/null) || { BAD=1; break; }
      ROWS="${ROWS}${p} ${st}
"
    done
    if [ "$BAD" -eq 0 ]; then
      R=$(printf '%s' "$ROWS" | awk -v target="$MS" '
        NF >= 4 {
          ms = $2 * 1000
          if (match($4, /\.[0-9][0-9][0-9]/)) ms += substr($4, RSTART + 1, 3) + 0
          d = ms - target
          if (d < 0) d = -d
          if (best == "" || d < best_d) { second_d = best_d; best_d = d; best = $1 }
          else if (second_d == "" || d < second_d) { second_d = d }
        }
        END {
          if (best != "" && best_d <= 2000 && (second_d == "" || second_d >= best_d + 3000)) print best
        }
      ')
    fi
  fi
fi
[ -n "$R" ] || exit 0
S=$(under "$R")
if printf '%s\n' "$T" | awk -F'\t' -v s=" $S " 'index(s, " " $1 " ") && $4 ~ /^tmux/ { ok=1 } END { exit !ok }'; then
  P=
  for c in $(tmux list-clients -F '#{client_pid}:#{pane_pid}' 2>/dev/null); do
    case " $S " in *" ${c%:*} "*) P=${c#*:}; break;; esac
  done
  [ -z "$P" ] || S=$(under "$P")
fi
for p in $S; do
  st=$(cat "/proc/$p/stat" 2>/dev/null) || continue
  comm=${st#*(}; comm=${comm%)*}
  rest=${st##*) }
  set -- $rest
  ppid=$2
  [ -n "$ppid" ] || continue
  exe=$(readlink "/proc/$p/exe" 2>/dev/null)
  cwd=$(readlink "/proc/$p/cwd" 2>/dev/null)
  args=$(tr '\0\n\t' '\037  ' < "/proc/$p/cmdline" 2>/dev/null)
  printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$p" "$ppid" "$comm" "$exe" "$cwd" "$args"
done
"#;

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

fn run_wsl(args: &[&str], timeout: Duration) -> Option<Vec<u8>> {
    let mut cmd = Command::new("wsl.exe");
    cmd.args(args)
        .env("WSL_UTF8", "1")
        .env_remove("WT_SESSION")
        .env_remove("WSLENV")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
    let Ok(mut child) = cmd.spawn() else { return None };
    let Some(mut out) = child.stdout.take() else {
        let _ = child.kill();
        return None;
    };
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let Ok(out) = rx.recv_timeout(Duration::from_secs(2)) else { return None };
    status.success().then_some(out)
}

/// The installed distros running now. wsl.exe only runs when the registry lists a distro, so a device without WSL never
/// starts it.
fn running(d: &Distros) -> Vec<String> {
    if d.all.is_empty() {
        return Vec::new();
    }
    let Some(out) = run_wsl(&["--list", "--running", "--quiet"], LIST_TIMEOUT) else {
        return Vec::new();
    };
    parse_list(&out).iter().filter_map(|n| d.by_name(n).map(String::from)).collect()
}

/// Only called when a live wslhost.exe for `target.distro` is in the foreground window, so the
/// distro is already running and this never wakes a stopped distro or keeps an idle VM awake.
#[cfg(windows)]
fn inspect(target: &Target) -> Option<Shown> {
    let wt = target.wt_session.as_deref().unwrap_or("");
    let ms = target.created_ms.map(|m| m.to_string()).unwrap_or_default();
    let mut args = vec!["-d", target.distro.as_str()];
    if let Some(u) = target.user.as_deref() {
        args.extend(["-u", u]);
    }
    args.extend(["-e", "/bin/sh", "-c", PROBE, "_", wt, &ms]);
    let out = run_wsl(&args, INSPECT_TIMEOUT)?;
    Shown::parse(&target.distro, &String::from_utf8_lossy(&out))
}

#[cfg(not(windows))]
fn inspect(target: &Target) -> Option<Shown> {
    let _ = (&target.distro, &target.user, &target.wt_session, target.created_ms, PROBE, INSPECT_TIMEOUT);
    None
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

    #[test]
    fn parsed_wsl_probe_builds_a_process_tree_with_windows_paths() {
        let out = "402\t401\tbash\t/usr/bin/bash\t/home/ada/proj\t-bash\n\
                   510\t402\tcodex\t/home/ada/.local/bin/codex\t/home/ada/proj\tcodex\x1f--model\x1ffake\n\
                   511\t510\tbash\t/usr/bin/bash\t/mnt/c/Users/ada/work\tbash\n";
        let s = Shown::parse("Ubuntu-24.04", out).unwrap();
        assert_eq!(s.tree().parent(402), Some(ROOT));
        assert_eq!(s.tree().parent(510), Some(402));
        assert_eq!(s.tree().parent(511), Some(510));
        assert_eq!(s.name(510), "codex");
        assert_eq!(s.comm(510), "codex");
        assert_eq!(s.cmdline(510), ["codex", "--model", "fake"]);
        assert_eq!(s.cwd(510), Some(PathBuf::from(r"\\wsl$\Ubuntu-24.04\home\ada\proj")));
        assert_eq!(s.cwd(511), Some(PathBuf::from(r"C:\Users\ada\work")));
        assert!(Shown::parse("Ubuntu-24.04", "").is_none());
    }

    #[test]
    fn cache_is_non_blocking_holds_across_failures_and_stops_when_idle() {
        let target = Target {
            distro: "Ubuntu-24.04".into(),
            user: None,
            wt_session: Some("tab-1".into()),
            created_ms: Some(1_700_000_000_000),
        };
        let shown = Shown::parse("Ubuntu-24.04", "402\t401\tcodex\t/usr/bin/codex\t/home/ada/app\tcodex\n").unwrap();
        let mut cache = Cache::default();
        let t0 = Instant::now();

        let (got, spawn) = cache.poll(&target, t0, true);
        assert!(got.is_none() && spawn, "first look triggers background probe without waiting");
        assert!(cache.looking(t0));

        let (got, spawn) = cache.poll(&target, t0 + Duration::from_millis(200), true);
        assert!(got.is_none() && !spawn, "while in-flight, does not spawn a second probe");

        cache.finish(&target, t0 + Duration::from_millis(300), Some(shown));
        assert!(!cache.looking(t0 + Duration::from_millis(300)));

        let (got, spawn) = cache.poll(&target, t0 + Duration::from_secs(1), true);
        assert!(got.is_some() && !spawn, "fresh cached answer is reused without probing");

        let (got, spawn) = cache.poll(&target, t0 + Duration::from_secs(3), true);
        assert!(got.is_some() && spawn, "stale answer is returned while refreshing in background");

        cache.finish(&target, t0 + Duration::from_secs(5), None);
        let (got, spawn) = cache.poll(&target, t0 + Duration::from_secs(6), true);
        assert!(got.is_some() && !spawn, "a failed probe within HOLD keeps the last good answer");

        let (got, spawn) = cache.poll(&target, t0 + Duration::from_secs(9), false);
        assert!(got.is_some() && !spawn, "idle stops spawning probes");

        let (got, spawn) = cache.poll(&target, t0 + Duration::from_secs(609), true);
        assert!(got.is_some() && spawn, "after 10 minutes idle, input returns stale answer and starts a fresh probe");

        cache.finish(&target, t0 + Duration::from_secs(610), None);
        let (got, spawn) = cache.poll(&target, t0 + Duration::from_secs(611), true);
        assert!(got.is_none() && !spawn, "failed probe past HOLD expires the stale answer");
    }
}
