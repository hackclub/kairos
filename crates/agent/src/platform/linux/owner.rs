//! Which process a window belongs to, on desktops that only tell its app id and title. The programs running are matched
//! to the app id; when several could own the window (a terminal that starts one process per window), it's the one that
//! had just started when the window opened, or the one whose terminal device moves while someone types in it. A window
//! that can't be told apart is left unknown rather than given to the wrong program.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use super::backend::Reporter;
use super::clients;
use super::procs::{tty_atime, ProcFs};
use super::session::SessionEnv;
use super::toplevels::{Window, Windows};
use super::x11;
use crate::classify::{is_one_of, normalize, terminal_window, Terminal};
use crate::diag::diag;
use crate::now;
use crate::platform::ttys::{self, Learner};
use crate::platform::Foreground;

// Between two windows there is a moment with neither in front.
const BLINK: Duration = Duration::from_millis(60);
const POLL: Duration = Duration::from_secs(1);
const RETRY: Duration = Duration::from_secs(15);
const X_ANSWERS_IN: Duration = Duration::from_secs(2);
const QUICK_TRIES: u32 = 5;
// Seconds between looks at which shells the terminals run, while it isn't known whose window is in front.
const RESCAN: Duration = Duration::from_secs(5);
const IDLE: Duration = Duration::from_secs(3600);
// How long a program can take from its start to its first window.
const FRESH: f64 = 30.0;

const INFO_MAX: u64 = 64 * 1024;

const INTERPRETERS: &[&str] = &["python", "python2", "python3", "java", "node", "bash", "sh", "dash", "perl", "ruby", "gjs"];
const SANDBOX: &[&str] = &["bwrap", "flatpak", "xdg-dbus-proxy", "sh", "bash"];
// They connect to the desktop but never open a window.
const WINDOWLESS: &[&str] = &["wl-copy", "wl-paste"];
// Last parts of app ids that name no program.
const VAGUE: &[&str] = &["app", "application", "client", "desktop", "editor", "gui", "index", "main", "ui"];
const BUILD_FOLDERS: &[&str] = &["app", "bin", "build", "dist", "lib", "libexec", "out", "resources", "src"];

/// Programs whose windows carry an app id that isn't their name.
fn known_as(app_id: &str) -> Option<&'static str> {
    match app_id {
        // Its windows and the shells in them are the server's.
        "footclient" => Some("foot"),
        "code-url-handler" => Some("code"),
        id if id.starts_with("org.godotengine.") => Some("godot"),
        _ => None,
    }
}

#[derive(Debug, Clone, Default)]
struct Proc {
    pid: u32,
    parent: u32,
    /// Seconds after boot.
    started: f64,
    names: Vec<String>,
    exe: Option<PathBuf>,
    /// The Flatpak app it runs in.
    flatpak: Option<String>,
    /// The systemd unit a desktop started it in.
    unit: String,
}

/// What an app's launcher file says about it.
#[derive(Debug, Default, PartialEq)]
struct Launcher {
    name: Option<String>,
    /// The folder the app is installed in, when it has one of its own.
    folder: Option<PathBuf>,
    flatpak: Option<String>,
}

fn base(path: &str) -> String {
    let name = normalize(path.rsplit('/').next().unwrap_or(path).trim_end_matches(" (deleted)"));
    // How Nix names the program behind its wrapper.
    match name.strip_prefix('.').and_then(|n| n.strip_suffix("-wrapped")) {
        Some(inner) => inner.to_string(),
        None => name,
    }
}

fn stem(name: &str) -> &str {
    ["py", "sh", "js", "mjs", "cjs", "jar", "asar"].iter().find_map(|e| name.strip_suffix(e)?.strip_suffix('.')).unwrap_or(name)
}

fn is_electron(name: &str) -> bool {
    name.strip_prefix("electron").is_some_and(|v| v.bytes().all(|b| b.is_ascii_digit()))
}

fn is_interpreter(name: &str) -> bool {
    INTERPRETERS.contains(&name) || name.starts_with("python3.") || is_electron(name)
}

/// What a script is called: `/usr/lib/obsidian/app.asar` is obsidian.
fn script_name(path: &str) -> Option<String> {
    let mut parts = path.trim_end_matches('/').rsplit('/').map(base);
    let own = stem(&parts.next()?).to_string();
    if !VAGUE.contains(&own.as_str()) {
        return Some(own);
    }
    parts.find(|p| !BUILD_FOLDERS.contains(&p.as_str()) && !p.is_empty()).or(Some(own))
}

fn named(exe: Option<&str>, comm: &str, args: &[String]) -> Vec<String> {
    let mut names: Vec<String> = exe.map(base).into_iter().collect();
    // The kernel cuts it at 15.
    if comm.len() < 15 {
        names.push(base(comm));
    }
    if let Some(first) = args.first() {
        names.push(base(first));
    }
    if names.first().is_some_and(|n| is_interpreter(n)) {
        // Electron's own flags come before the app.
        let flags = if is_electron(&names[0]) { args.iter().skip(1).take_while(|a| a.starts_with('-')).count() } else { 0 };
        names.extend(args.get(1 + flags).filter(|a| !a.starts_with('-')).and_then(|a| script_name(a)));
    }
    names.retain(|n| !n.is_empty());
    names.dedup();
    names
}

fn squash(name: &str) -> String {
    name.chars().filter(|c| !matches!(c, '-' | '_' | ' ')).collect()
}

/// The names to look for, the surest first.
fn wanted(app_id: &str, launcher: &Launcher) -> Vec<String> {
    if let Some(name) = known_as(app_id) {
        return vec![name.to_string()];
    }
    let id = normalize(app_id);
    let last = id.rsplit('.').next().filter(|l| id.matches('.').count() >= 2 && !VAGUE.contains(l)).map(str::to_string);
    // JetBrains' `jetbrains-pycharm-ce` runs as `pycharm`.
    let jetbrains = id.strip_prefix("jetbrains-").map(|n| n.trim_end_matches("-ce").to_string());
    let mut out: Vec<String> = [Some(id), launcher.name.clone(), jetbrains, last].into_iter().flatten().filter(|n| !n.is_empty()).collect();
    out.dedup();
    out
}

/// `app-org.gnome.Calculator-4242.scope`, `app-cosmic-foot-4242.scope`, `app-foot@6b2f.service`.
fn unit_is(unit: &str, app_id: &str) -> bool {
    let Some(rest) = unit.strip_prefix("app-") else { return false };
    let id = match (rest.strip_suffix(".scope"), rest.strip_suffix(".service")) {
        (Some(s), _) => s.rsplit_once('-').map(|(id, _)| id),
        (_, Some(s)) => Some(s.split_once('@').map_or(s, |(id, _)| id)),
        _ => None,
    };
    let Some(id) = id.map(|i| i.replace("\\x2d", "-")) else { return false };
    id.eq_ignore_ascii_case(app_id) || id.split_once('-').is_some_and(|(_, i)| i.eq_ignore_ascii_case(app_id))
}

/// The ones connected to the desktop: of the processes found, or of those they started when they're only wrappers.
/// All of them when none is, since a sandboxed app connects somewhere else.
fn on_screen<'a>(found: Vec<&'a Proc>, procs: &'a [Proc], clients: &HashSet<u32>) -> Vec<&'a Proc> {
    if found.iter().any(|p| clients.contains(&p.pid)) {
        return found.into_iter().filter(|p| clients.contains(&p.pid)).collect();
    }
    let parents: HashMap<u32, u32> = procs.iter().map(|p| (p.pid, p.parent)).collect();
    let started_by = |p: &&Proc| std::iter::successors(Some(p.pid), |pid| parents.get(pid).copied()).take(64).any(|a| found.iter().any(|f| f.pid == a));
    let below: Vec<&Proc> = procs.iter().filter(|p| clients.contains(&p.pid)).filter(started_by).collect();
    if below.is_empty() {
        found
    } else {
        below
    }
}

/// A Flatpak can run several programs next to each other in its sandbox. They're one app, so one stands for each sandbox:
/// the one with the app's name, or the one that started the most.
fn main_of_each<'a>(procs: &'a [Proc], ours: impl Fn(&Proc) -> bool, want: &[String]) -> Vec<&'a Proc> {
    let inside: HashMap<u32, &Proc> = procs.iter().filter(|p| ours(p)).map(|p| (p.pid, p)).collect();
    let line = |p: &Proc| std::iter::successors(inside.get(&p.pid).copied(), |p| inside.get(&p.parent).copied()).take(64).map(|p| p.pid).collect::<Vec<_>>();
    let lines: Vec<Vec<u32>> = procs.iter().filter(|p| inside.contains_key(&p.pid)).map(line).collect();
    let mut best: HashMap<u32, (bool, usize, std::cmp::Reverse<u32>)> = HashMap::new();
    for l in &lines {
        let (Some(p), Some(root)) = (l.first().and_then(|pid| inside.get(pid)), l.last()) else { continue };
        if p.names.first().is_some_and(|n| SANDBOX.contains(&n.as_str())) {
            continue;
        }
        let named = p.names.iter().any(|n| want.iter().any(|w| squash(w) == squash(n)));
        let started = lines.iter().filter(|other| other.contains(&p.pid)).count();
        let this = (named, started, std::cmp::Reverse(p.pid));
        best.entry(*root).and_modify(|b| *b = (*b).max(this)).or_insert(this);
    }
    let mut out: Vec<&Proc> = best.values().filter_map(|(.., pid)| inside.get(&pid.0).copied()).collect();
    out.sort_unstable_by_key(|p| p.pid);
    out
}

/// The processes the window can belong to, by the strongest thing that ties any to its app id. Helpers a program starts
/// under its own name aren't listed.
fn find<'a>(app_id: &str, launcher: &Launcher, procs: &'a [Proc], clients: Option<&HashSet<u32>>) -> Vec<&'a Proc> {
    if app_id.is_empty() {
        return Vec::new();
    }
    let want = wanted(app_id, launcher);
    let want_refs: Vec<&str> = want.iter().map(String::as_str).collect();
    let id = normalize(app_id);
    let sandboxed = main_of_each(procs, |p| p.flatpak.as_ref().is_some_and(|f| f.eq_ignore_ascii_case(app_id) || launcher.flatpak.as_ref() == Some(f)), &want);
    if !sandboxed.is_empty() {
        return sandboxed;
    }
    let mut ways: Vec<Box<dyn Fn(&Proc) -> bool + '_>> = Vec::new();
    for w in &want {
        let w = squash(w);
        ways.push(Box::new(move |p| p.names.iter().any(|n| squash(n) == w)));
    }
    ways.push(Box::new(|p| launcher.folder.as_ref().is_some_and(|f| p.exe.as_ref().is_some_and(|e| e.starts_with(f)))));
    ways.push(Box::new(|p| p.names.iter().any(|n| is_one_of(&want_refs, n))));
    ways.push(Box::new(|p| p.names.iter().any(|n| n.len() > 2 && !is_interpreter(n) && is_one_of(&[n.as_str()], &id))));
    ways.push(Box::new(|p| unit_is(&p.unit, app_id)));
    for way in ways {
        let mut found: Vec<&Proc> = procs.iter().filter(|p| way(p)).collect();
        if let Some(c) = clients {
            found = on_screen(found, procs, c);
        }
        let pids: HashSet<u32> = found.iter().map(|p| p.pid).collect();
        found.retain(|p| !pids.contains(&p.parent));
        if !found.is_empty() {
            return found;
        }
    }
    Vec::new()
}

#[derive(Debug, Clone, PartialEq)]
enum Owner {
    Is(u32),
    OneOf(Vec<u32>),
    Unknown,
}

fn just_started(p: &Proc, opened: f64) -> bool {
    // The window is seen a moment after it opens.
    (0.0..=FRESH).contains(&(opened + 1.0 - p.started))
}

/// `opened` is None for a window that was open before kairosd looked, `owned` the processes that own other windows.
fn settle(found: &[&Proc], owned: &HashSet<u32>, opened: Option<f64>) -> Owner {
    if let [only] = found {
        return Owner::Is(only.pid);
    }
    let mut new = found.iter().filter(|p| !owned.contains(&p.pid) && opened.is_some_and(|at| just_started(p, at)));
    match (new.next(), new.next()) {
        (Some(p), None) => Owner::Is(p.pid),
        _ if found.is_empty() => Owner::Unknown,
        _ => Owner::OneOf(found.iter().map(|p| p.pid).collect()),
    }
}

/// For an app id that names no program running, like a game's own: the one program that connected to the desktop and
/// had just started when the window opened.
fn newcomer(procs: &[Proc], clients: &HashSet<u32>, owned: &HashSet<u32>, opened: Option<f64>) -> Owner {
    let Some(at) = opened else { return Owner::Unknown };
    let windowless = |p: &Proc| p.names.iter().any(|n| WINDOWLESS.contains(&n.as_str()));
    let found: Vec<&Proc> = procs.iter().filter(|p| clients.contains(&p.pid) && !owned.contains(&p.pid) && just_started(p, at) && !windowless(p)).collect();
    let pids: HashSet<u32> = found.iter().map(|p| p.pid).collect();
    let mut tops = found.iter().filter(|p| !pids.contains(&p.parent));
    match (tops.next(), tops.next()) {
        (Some(p), None) => Owner::Is(p.pid),
        _ => Owner::Unknown,
    }
}

/// The window of an installed app is never the newcomer's: a chat opened right after a game would be taken for the game.
fn owner_of(app_id: &str, launcher: &Launcher, procs: &[Proc], clients: Option<&HashSet<u32>>, owned: &HashSet<u32>, opened: Option<f64>) -> Owner {
    match (settle(&find(app_id, launcher, procs, clients), owned, opened), clients) {
        (Owner::Unknown, Some(c)) if *launcher == Launcher::default() => newcomer(procs, c, owned, opened),
        (found, _) => found,
    }
}

fn exec_words(exec: &str) -> Vec<String> {
    let (mut out, mut word, mut quoted, mut any) = (Vec::new(), String::new(), false, false);
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => (quoted, any) = (!quoted, true),
            '\\' if quoted => word.extend(chars.next()),
            ' ' if !quoted => {
                if any || !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
                any = false;
            }
            c => word.push(c),
        }
    }
    if any || !word.is_empty() {
        out.push(word);
    }
    out
}

/// The `Exec` and `StartupWMClass` of a launcher file's main entry.
fn entry(text: &str) -> (Option<&str>, Option<&str>) {
    let (mut inside, mut exec, mut class) = (false, None, None);
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            inside = line == "[Desktop Entry]";
        } else if let Some((k, v)) = line.split_once('=').filter(|_| inside) {
            match k.trim_end() {
                "Exec" => exec = Some(v.trim()),
                "StartupWMClass" => class = Some(v.trim()),
                _ => {}
            }
        }
    }
    (exec, class)
}

/// The folder that holds only this app, from where its program really is.
fn own_folder(program: &Path) -> Option<PathBuf> {
    let dir = program.parent()?;
    if dir.ends_with("bin") {
        let root = dir.parent()?;
        let shared = ["/", "/usr", "/usr/local", "/opt", "/snap", "/run/current-system/sw"].iter().any(|s| root == Path::new(s));
        let home = dirs::home_dir().is_some_and(|h| root == h || root == h.join(".local") || root == h.join(".cargo"));
        return (!shared && !home).then(|| root.to_path_buf());
    }
    ["/opt", "/usr/lib", "/usr/lib64", "/usr/share", "/usr/local/lib"].iter().any(|s| dir.starts_with(s) && dir != Path::new(s)).then(|| dir.to_path_buf())
}

fn program(word: &str) -> Option<PathBuf> {
    if word.starts_with('/') {
        return fs::canonicalize(word).ok();
    }
    let home = dirs::home_dir().map(|h| h.join(".local/bin"));
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs = std::env::split_paths(&path).chain(home).chain(["/usr/local/bin", "/usr/bin"].map(PathBuf::from));
    dirs.map(|d| d.join(word)).find(|p| p.is_file()).and_then(|p| fs::canonicalize(p).ok())
}

fn launched(exec: &str, resolve: impl Fn(&str) -> Option<PathBuf>) -> Launcher {
    let mut words = exec_words(exec).into_iter().skip_while(|w| base(w) == "env" || (w.contains('=') && !w.starts_with('/')));
    let Some(first) = words.next() else { return Launcher::default() };
    let name = base(&first);
    if name == "flatpak" {
        let mut name = None;
        let flatpak = words.find(|w| {
            name = name.take().or_else(|| w.strip_prefix("--command=").map(base));
            w != "run" && !w.starts_with('-')
        });
        return Launcher { name, flatpak, folder: None };
    }
    if SANDBOX.contains(&name.as_str()) || is_interpreter(&name) {
        let script = words.find(|w| !w.starts_with('-') && !w.starts_with('%')).map(|w| stem(&base(&w)).to_string());
        return Launcher { name: script, ..Launcher::default() };
    }
    Launcher { name: Some(stem(&name).to_string()), folder: resolve(&first).and_then(|p| own_folder(&p)), flatpak: None }
}

fn launcher_folders() -> Vec<PathBuf> {
    let home = dirs::home_dir().unwrap_or_default();
    let mut out = vec![
        dirs::data_dir().unwrap_or_else(|| home.join(".local/share")),
        home.join(".local/share/flatpak/exports/share"),
        home.join(".nix-profile/share"),
        PathBuf::from("/usr/local/share"),
        PathBuf::from("/usr/share"),
        PathBuf::from("/var/lib/flatpak/exports/share"),
        PathBuf::from("/var/lib/snapd/desktop"),
        PathBuf::from("/run/current-system/sw/share"),
    ];
    out.extend(std::env::var_os("XDG_DATA_DIRS").iter().flat_map(std::env::split_paths));
    let mut seen = HashSet::new();
    out.retain(|d| seen.insert(d.clone()));
    out.into_iter().map(|d| d.join("applications")).collect()
}

fn launcher(app_id: &str, folders: &[PathBuf]) -> Launcher {
    let files = || folders.iter().flat_map(|d| fs::read_dir(d).into_iter().flatten().flatten()).map(|e| e.path());
    let is_desktop = |p: &Path| p.extension().is_some_and(|e| e == "desktop");
    let called = |p: &Path| p.file_stem().and_then(|s| s.to_str()).is_some_and(|s| s.eq_ignore_ascii_case(app_id));
    let exec_of = |p: PathBuf| entry(&fs::read_to_string(p).ok()?).0.map(str::to_string);
    let by_class = |p: PathBuf| {
        let text = fs::read_to_string(p).ok()?;
        let (exec, class) = entry(&text);
        class.filter(|c| !c.is_empty() && c.eq_ignore_ascii_case(app_id)).and(exec).map(str::to_string)
    };
    let exec = files().find(|p| is_desktop(p) && called(p)).and_then(exec_of).or_else(|| files().filter(|p| is_desktop(p)).find_map(by_class));
    exec.map(|e| launched(&e, program)).unwrap_or_default()
}

fn since_boot() -> f64 {
    fs::read_to_string("/proc/uptime").ok().and_then(|s| s.split(' ').next()?.parse().ok()).unwrap_or(0.0)
}

fn started(pid: u32) -> Option<f64> {
    let ticks = super::session::parse_start_time(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)?;
    // SAFETY: sysconf only reads a constant.
    let per_sec = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    Some(ticks as f64 / if per_sec > 0 { per_sec as f64 } else { 100.0 })
}

/// The app id in the file Flatpak puts at the root of every sandbox.
fn flatpak(pid: u32) -> Option<String> {
    flatpak_app(Path::new(&format!("/proc/{pid}/root/.flatpak-info")))
}

/// Any container can have a file of that name, so it may be a pipe nobody writes to, or huge.
fn flatpak_app(path: &Path) -> Option<String> {
    let file = fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut info = Vec::new();
    file.take(INFO_MAX).read_to_end(&mut info).ok()?;
    let info = String::from_utf8_lossy(&info);
    let app = info.split("[Application]").nth(1)?.lines().skip(1).take_while(|l| !l.starts_with('[')).find_map(|l| l.strip_prefix("name="))?;
    Some(app.trim().to_string())
}

/// Every process of this user but kairosd.
fn processes(procs: &ProcFs) -> Vec<Proc> {
    use crate::classify::Procs;
    let Ok(uid) = fs::metadata("/proc/self").map(|m| m.uid()) else { return Vec::new() };
    let me = std::process::id();
    let mut pids: Vec<u32> = procs.tree().pids().collect();
    pids.sort_unstable();
    pids.into_iter()
        .filter(|&pid| pid != me && fs::metadata(format!("/proc/{pid}")).is_ok_and(|m| m.uid() == uid))
        .filter_map(|pid| {
            let exe = procs.exe(pid);
            let comm = fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
            let cgroup = fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap_or_default();
            Some(Proc {
                pid,
                parent: procs.tree().parent(pid)?,
                started: started(pid)?,
                names: named(exe.as_deref().and_then(Path::to_str), comm.trim(), &procs.cmdline(pid)),
                exe,
                flatpak: flatpak(pid),
                unit: cgroup.lines().last().and_then(|l| l.rsplit('/').next()).unwrap_or_default().to_string(),
            })
        })
        .collect()
}

#[derive(Default)]
struct Known {
    app_id: String,
    opened: Option<f64>,
    /// The process and when it started, so a pid handed out again isn't taken for it.
    owner: Option<(u32, f64)>,
    /// The terminals it can be a window of, kept once one is learned in case that was wrong.
    terminals: Vec<u32>,
    /// Read once for each window: with many apps installed it's hundreds of files.
    launcher: Option<Launcher>,
    tries: u32,
    next: Option<Instant>,
}

impl Known {
    fn launcher(&mut self, folders: &[PathBuf]) -> &Launcher {
        self.launcher.get_or_insert_with(|| launcher(&self.app_id, folders))
    }
}

/// The terminals' devices, with the terminal and the top processes of each.
struct Shells {
    at: Instant,
    of: Vec<u32>,
    devices: Vec<(u32, u64, Vec<u32>)>,
}

/// Which terminal each window was typed in. An app's windows are only told apart from its own terminals, so a look at
/// one app says nothing about what was learned for another.
#[derive(Default)]
struct Typed {
    learner: Learner,
    apps: Vec<String>,
}

impl Typed {
    fn terminal(&mut self, window: u64, app_id: &str, devices: &[(u32, u64, Vec<u32>)], read_at: impl Fn(u64) -> Option<f64>) -> Option<u32> {
        let app = self.apps.iter().position(|a| a == app_id).unwrap_or_else(|| {
            self.apps.push(app_id.to_string());
            self.apps.len() - 1
        }) as u32;
        let times: Vec<(u64, &[u32], Option<f64>)> = devices.iter().map(|(_, tty, tops)| (*tty, tops.as_slice(), read_at(*tty))).collect();
        self.learner.poll(app, window, true, &times);
        let shown = self.learner.shown(app, window)?;
        devices.iter().find(|(_, tty, _)| *tty == shown).map(|(pid, ..)| *pid)
    }
}

struct Owners {
    env: SessionEnv,
    socket: PathBuf,
    folders: Vec<PathBuf>,
    windows: Windows,
    last_front: u64,
    known: HashMap<u64, Known>,
    typed: Typed,
    shells: Option<Shells>,
    polled: Instant,
    told: HashSet<String>,
    /// A question to Xwayland it hasn't answered in time.
    asked: Option<Receiver<Option<u32>>>,
}

impl Owners {
    fn update(&mut self, windows: Windows, first: bool) {
        // Some desktops leave no window in front for a moment and come back to the same one.
        if let Some(id) = windows.front().map(|w| w.id).filter(|id| *id != self.last_front) {
            self.last_front = id;
            self.typed.learner.front_changed(now());
        }
        self.known.retain(|id, _| windows.open.iter().any(|w| w.id == *id));
        let at = since_boot();
        for w in &windows.open {
            let k = self.known.entry(w.id).or_insert_with(|| Known { opened: (!first).then_some(at), ..Known::default() });
            if k.app_id != w.app_id {
                *k = Known { app_id: w.app_id.clone(), opened: k.opened, ..Known::default() };
            }
        }
        self.windows = windows;
        self.look();
    }

    fn front(&self) -> Option<u64> {
        self.windows.front().map(|w| w.id)
    }

    fn owned(&self, but: u64) -> HashSet<u32> {
        self.known.iter().filter(|(id, _)| **id != but).filter_map(|(_, k)| Some(k.owner?.0)).collect()
    }

    /// Looks for the owners not known yet: of windows just opened, while what started them is still new, and of the one
    /// in front.
    fn look(&mut self) {
        // A program that only told a running one to open the window is gone soon after.
        if let Some(k) = self.front().and_then(|id| self.known.get_mut(&id)) {
            if k.owner.is_some_and(|(pid, at)| started(pid) != Some(at)) {
                *k = Known { app_id: std::mem::take(&mut k.app_id), opened: k.opened, ..Known::default() };
            }
        }
        let (front, scanning) = (self.front(), Instant::now());
        let due: Vec<Window> = self
            .windows
            .open
            .iter()
            .filter(|w| self.known.get(&w.id).is_some_and(|k| {
                k.owner.is_none() && k.next.is_none_or(|at| Some(w.id) == front && at <= scanning)
            }))
            .cloned()
            .collect();
        if due.is_empty() {
            return;
        }
        let procs = ProcFs::scan();
        let all = processes(&procs);
        let clients = clients::connected_to(&self.socket);
        crate::slow::note("proc_scan", "window owner", scanning);
        let x_runs = all.iter().any(|p| p.names.iter().any(|n| n == "xwayland"));
        for w in due {
            let owned = self.owned(w.id);
            let opened = self.known.get(&w.id).and_then(|k| k.opened);
            let through_x = if x_runs && Some(w.id) == front { self.ask_x(&w) } else { None };
            let Some(k) = self.known.get_mut(&w.id) else { continue };
            let owner = through_x.filter(|pid| all.iter().any(|p| p.pid == *pid)).map(Owner::Is).unwrap_or_else(|| {
                owner_of(&w.app_id, k.launcher(&self.folders), &all, clients.as_ref(), &owned, opened)
            });
            k.tries += 1;
            k.terminals.clear();
            let quick = k.tries < QUICK_TRIES;
            k.next = Some(Instant::now() + if quick { POLL } else { RETRY });
            match owner {
                Owner::Is(pid) => k.owner = started(pid).map(|at| (pid, at)),
                Owner::OneOf(pids) => {
                    if pids.iter().all(|&p| terminal_window(&procs, p, &w.app_id) == Terminal::Yes) {
                        k.terminals = pids;
                    }
                }
                Owner::Unknown => {
                    if k.tries == QUICK_TRIES && self.told.len() < 100 && self.told.insert(w.app_id.clone()) {
                        diag!("kairosd: can't tell which program a window belongs to");
                    }
                }
            }
        }
    }

    /// While the window in front can be any of several terminals: the one whose device moves as someone types.
    fn learn(&mut self) {
        let Some(id) = self.front() else { return };
        let Some(k) = self.known.get_mut(&id).filter(|k| !k.terminals.is_empty()) else { return };
        if self.polled.elapsed() < POLL {
            return;
        }
        self.polled = Instant::now();
        if self.shells.as_ref().is_none_or(|s| s.at.elapsed() >= RESCAN || s.of != k.terminals) {
            let procs = ProcFs::scan();
            let devices = k.terminals.iter().flat_map(|&p| ttys::devices(&procs, p).0.into_iter().map(move |(tty, tops)| (p, tty, tops))).collect();
            self.shells = Some(Shells { at: Instant::now(), of: k.terminals.clone(), devices });
        }
        let devices = self.shells.as_ref().map(|s| s.devices.as_slice()).unwrap_or_default();
        k.owner = self.typed.terminal(id, &k.app_id, devices, tty_atime).and_then(|pid| Some((pid, started(pid)?)));
    }

    /// X calls have no timeout, and a stuck Xwayland mustn't hold up the windows that don't use it.
    fn ask_x(&mut self, w: &Window) -> Option<u32> {
        if self.asked.as_ref().is_some_and(|rx| rx.try_recv() == Err(TryRecvError::Empty)) {
            return None;
        }
        let (tx, rx) = channel();
        let (env, w) = (self.env.clone(), w.clone());
        thread::spawn(move || tx.send(x_owner(&env, &w)));
        let answer = rx.recv_timeout(X_ANSWERS_IN);
        self.asked = (answer == Err(RecvTimeoutError::Timeout)).then_some(rx);
        answer.ok().flatten()
    }

    fn report(&self) -> Option<Foreground> {
        let w = self.windows.front()?;
        let k = self.known.get(&w.id)?;
        // The terminal's own pid alone says none of its sessions is known to be this window's.
        let (pid, sessions) = match k.owner {
            Some((pid, _)) => (pid, Vec::new()),
            None => k.terminals.first().map(|&pid| (pid, vec![pid]))?,
        };
        Some(Foreground { pid, wclass: w.app_id.clone(), title: w.title.clone(), sessions, window: w.id })
    }

    fn wait(&self) -> Duration {
        match self.front().and_then(|id| self.known.get(&id)) {
            Some(k) if !k.terminals.is_empty() => POLL.saturating_sub(self.polled.elapsed()).max(BLINK),
            Some(k) if k.owner.is_none() => k.next.map_or(POLL, |at| at.saturating_duration_since(Instant::now()).max(BLINK)),
            // It may only be handing the window to the one already running, like `code .`.
            Some(k) if k.owner.is_some_and(|(_, at)| since_boot() - at < FRESH) => POLL,
            Some(_) => RETRY,
            None => IDLE,
        }
    }
}

/// A window of a program that runs through Xwayland, which knows its process.
fn x_owner(env: &SessionEnv, w: &Window) -> Option<u32> {
    let x = x11::connect(env).ok()?;
    let active = x.active_window()?;
    let front = x.window_info(active)?;
    (front.wclass.eq_ignore_ascii_case(&w.app_id) && front.title == w.title).then(|| x.client_pid(active)).flatten()
}

pub fn spawn(env: SessionEnv, socket: PathBuf, first: Windows, out: Sender<Option<Foreground>>) -> Sender<Windows> {
    let (tx, rx) = channel();
    thread::spawn(move || {
        let mut owners = Owners {
            env,
            socket,
            folders: launcher_folders(),
            windows: Windows::default(),
            last_front: 0,
            known: HashMap::new(),
            typed: Typed::default(),
            shells: None,
            polled: Instant::now(),
            told: HashSet::new(),
            asked: None,
        };
        owners.update(first, true);
        run(&rx, &mut owners, Reporter::new(out));
    });
    tx
}

fn run(rx: &Receiver<Windows>, owners: &mut Owners, mut reporter: Reporter) {
    loop {
        if !reporter.report(owners.report()) {
            return;
        }
        match rx.recv_timeout(owners.wait()) {
            Ok(mut windows) => {
                if windows.front().is_none() {
                    match rx.recv_timeout(BLINK) {
                        Ok(newer) => windows = newer,
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
                while let Ok(newer) = rx.try_recv() {
                    windows = newer;
                }
                owners.update(windows, false);
            }
            Err(RecvTimeoutError::Timeout) => owners.look(),
            Err(RecvTimeoutError::Disconnected) => return,
        }
        // Not only when it's quiet: an agent in the window can change its title many times a second.
        owners.learn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc(pid: u32, parent: u32, started: f64, name: &str) -> Proc {
        Proc { pid, parent, started, names: vec![name.into()], exe: Some(PathBuf::from("/usr/bin").join(name)), flatpak: None, unit: String::new() }
    }

    fn pids(found: &[&Proc]) -> Vec<u32> {
        found.iter().map(|p| p.pid).collect()
    }

    fn by_name(app_id: &str, procs: &[Proc]) -> Vec<u32> {
        pids(&find(app_id, &Launcher::default(), procs, None))
    }

    #[test]
    fn an_app_id_finds_its_program_and_not_its_helpers() {
        let procs = [proc(10, 1, 5.0, "code"), proc(11, 10, 5.0, "code"), proc(12, 11, 5.0, "code"), proc(13, 10, 6.0, "bash"), proc(20, 1, 1.0, "cosmic-term")];
        assert_eq!(by_name("code", &procs), [10]);
        assert_eq!(by_name("code-url-handler", &procs), [10]);
        assert_eq!(by_name("com.system76.CosmicTerm", &procs), [20]);
        assert_eq!(by_name("firefox", &procs), Vec::<u32>::new());
        assert_eq!(by_name("", &procs), Vec::<u32>::new());
    }

    #[test]
    fn a_terminal_started_from_a_terminal_is_its_own() {
        let procs = [proc(10, 1, 5.0, "foot"), proc(11, 10, 5.0, "bash"), proc(12, 11, 50.0, "foot")];
        assert_eq!(by_name("foot", &procs), [10, 12]);
        assert_eq!(by_name("footclient", &procs), [10, 12]);
    }

    #[test]
    fn a_script_is_known_by_its_own_name_and_an_editor_isnt_by_its_file() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(named(Some("/usr/bin/python3.13"), "python3", &args(&["python3", "/home/a/game.py"])).contains(&"game".to_string()));
        assert!(!named(Some("/usr/bin/vim"), "vim", &args(&["vim", "code"])).contains(&"code".to_string()));
        for (arg, name) in [("/usr/lib/obsidian/app.asar", "obsidian"), ("/usr/lib/code/code.mjs", "code"), ("/usr/lib/t3code/resources/app.asar", "t3code")] {
            let run = args(&["/usr/lib/electron39/electron", "--ozone-platform-hint=auto", arg]);
            assert!(named(Some("/usr/lib/electron39/electron"), "electron", &run).contains(&name.to_string()), "{arg}");
        }
        assert_eq!(named(Some("/nix/store/x/bin/.kitty-wrapped"), ".kitty-wrapped", &args(&["kitty"])), ["kitty"]);
    }

    #[test]
    fn a_launcher_names_the_program_and_its_folder() {
        let at = |to: &'static str| move |_: &str| Some(PathBuf::from(to));
        assert_eq!(
            launched("/usr/bin/google-chrome-stable %U", at("/opt/google/chrome/google-chrome")),
            Launcher { name: Some("google-chrome-stable".into()), folder: Some("/opt/google/chrome".into()), flatpak: None }
        );
        assert_eq!(
            launched("\"/opt/idea IU/bin/idea.sh\" %f", at("/opt/idea IU/bin/idea.sh")),
            Launcher { name: Some("idea".into()), folder: Some("/opt/idea IU".into()), flatpak: None }
        );
        assert_eq!(launched("env GDK_BACKEND=wayland foot", at("/usr/bin/foot")), Launcher { name: Some("foot".into()), ..Launcher::default() });
        assert_eq!(launched("python3 /usr/share/thing/thing.py", at("/usr/bin/python3")).name.as_deref(), Some("thing"));
        let sandboxed = launched("/usr/bin/flatpak run --branch=stable --command=code --file-forwarding com.visualstudio.code @@ %F @@", at("/usr/bin/flatpak"));
        assert_eq!(sandboxed, Launcher { name: Some("code".into()), flatpak: Some("com.visualstudio.code".into()), folder: None });

        let chrome = launched("/usr/bin/google-chrome-stable", at("/opt/google/chrome/google-chrome"));
        let mut p = proc(7, 1, 0.0, "chrome");
        p.exe = Some("/opt/google/chrome/chrome".into());
        assert_eq!(pids(&find("google-chrome", &chrome, &[p, proc(8, 1, 0.0, "bash")], None)), [7]);
    }

    #[test]
    fn only_the_main_entry_of_a_launcher_file_counts() {
        let text = "[Desktop Entry]\nName=Code\nExec=/usr/share/code/code %F\nStartupWMClass=Code\n[Desktop Action new]\nExec=/other\n";
        assert_eq!(entry(text), (Some("/usr/share/code/code %F"), Some("Code")));
    }

    #[test]
    fn a_flatpak_is_known_by_the_app_its_sandbox_is_for() {
        let inside = |pid, parent, name: &str| Proc { flatpak: Some("com.visualstudio.code".into()), ..proc(pid, parent, 5.0, name) };
        // What VS Code's runs: two `cat`s next to it, and a second sandbox inside the first for its helpers.
        let procs = [
            proc(20, 1, 5.0, "bwrap"), inside(21, 20, "bwrap"), inside(22, 21, "code"), inside(23, 22, "code"), inside(24, 23, "code"),
            inside(25, 21, "cat"), inside(26, 21, "cat"), inside(27, 21, "bwrap"), inside(28, 27, "code"), proc(40, 1, 5.0, "code"),
        ];
        assert_eq!(by_name("com.visualstudio.code", &procs), [22]);
        let exported = Launcher { flatpak: Some("com.visualstudio.code".into()), ..Launcher::default() };
        assert_eq!(pids(&find("code", &exported, &procs, Some(&HashSet::from([40])))), [22], "its window has another id");
        let twice = [inside(21, 20, "bwrap"), inside(22, 21, "code"), inside(31, 30, "bwrap"), inside(32, 31, "code")];
        assert_eq!(by_name("com.visualstudio.code", &twice), [22, 32], "run twice");
    }

    #[test]
    fn a_jetbrains_window_is_its_programs() {
        assert_eq!(by_name("jetbrains-pycharm-ce", &[proc(10, 1, 5.0, "pycharm"), proc(11, 10, 5.0, "fsnotifier")]), [10]);
    }

    #[test]
    fn a_unit_names_the_app_started_in_it() {
        assert!(unit_is("app-cosmic-foot-99.scope", "foot"));
        assert!(unit_is("app-org.x\\x2dy.Z@6b2f.service", "org.x-y.Z"));
        assert!(!unit_is("app-cosmic-foot-99.scope", "kitty"));
        assert!(!unit_is("session-2.scope", "foot"));
    }

    #[test]
    fn an_app_whose_id_ends_like_another_programs_name_is_its_own() {
        let procs = [proc(10, 1, 5.0, "code"), proc(20, 1, 5.0, "io.elementary.code")];
        assert_eq!(by_name("io.elementary.code", &procs), [20]);
    }

    #[test]
    fn a_terminal_learned_stays_known_after_a_look_at_another_app() {
        let mut typed = Typed::default();
        let start = now();
        typed.learner.front_changed(start);
        let (foot, alacritty) = ([(10, 1, vec![11]), (20, 2, vec![21])], [(30, 3, vec![31]), (40, 4, vec![41])]);
        assert_eq!(typed.terminal(1, "foot", &foot, |_| Some(start)), None);
        assert_eq!(typed.terminal(1, "foot", &foot, |t| Some(if t == 2 { start + 8.0 } else { start })), Some(20));
        assert_eq!(typed.terminal(2, "Alacritty", &alacritty, |_| Some(start)), None);
        assert_eq!(typed.terminal(1, "foot", &foot, |_| Some(start)), Some(20));
    }

    #[test]
    fn a_program_connected_to_the_desktop_goes_before_one_that_isnt() {
        let procs = [proc(10, 1, 5.0, "godot"), proc(20, 1, 6.0, "godot")];
        assert_eq!(pids(&find("org.godotengine.Editor", &Launcher::default(), &procs, Some(&HashSet::from([20])))), [20]);
        assert_eq!(pids(&find("org.godotengine.Editor", &Launcher::default(), &procs, Some(&HashSet::from([99])))), [10, 20]);
    }

    #[test]
    fn a_wrapper_stands_for_what_it_started() {
        let procs = [proc(10, 1, 5.0, "thing"), proc(11, 10, 5.0, "python3"), proc(12, 11, 5.0, "python3"), proc(20, 1, 5.0, "python3")];
        assert_eq!(pids(&find("thing", &Launcher::default(), &procs, Some(&HashSet::from([12, 20])))), [12]);
    }

    #[test]
    fn of_several_the_one_that_just_started_owns_the_new_window() {
        let (old, new) = (proc(10, 1, 100.0, "foot"), proc(20, 1, 500.0, "foot"));
        let both = [&old, &new];
        let owned = HashSet::from([10]);
        assert_eq!(settle(&both, &owned, Some(500.4)), Owner::Is(20));
        assert_eq!(settle(&both, &owned, None), Owner::OneOf(vec![10, 20]), "a window from before kairosd looked");
        assert_eq!(settle(&both, &HashSet::from([10, 20]), Some(501.0)), Owner::OneOf(vec![10, 20]), "either can open a second one");
        assert_eq!(settle(&both, &owned, Some(900.0)), Owner::OneOf(vec![10, 20]), "it had no window for minutes");
        let third = proc(30, 1, 500.1, "foot");
        assert_eq!(settle(&[&old, &new, &third], &owned, Some(500.4)), Owner::OneOf(vec![10, 20, 30]), "two at once");
        assert_eq!(settle(&[&old], &HashSet::new(), None), Owner::Is(10));
        assert_eq!(settle(&[], &owned, Some(1.0)), Owner::Unknown);
    }

    #[test]
    fn a_window_no_program_is_named_after_is_the_newcomers() {
        let procs = [proc(10, 1, 1.0, "cosmic-panel"), proc(40, 1, 500.0, "mygame-bin"), proc(41, 40, 500.0, "helper"), proc(50, 1, 499.0, "sleep")];
        let clients = HashSet::from([10, 40, 41]);
        assert_eq!(newcomer(&procs, &clients, &HashSet::new(), Some(501.0)), Owner::Is(40));
        assert_eq!(newcomer(&procs, &clients, &HashSet::from([40, 41]), Some(501.0)), Owner::Unknown);
        assert_eq!(newcomer(&procs, &clients, &HashSet::new(), None), Owner::Unknown);
        assert_eq!(newcomer(&procs, &clients, &HashSet::new(), Some(900.0)), Owner::Unknown);
    }

    #[test]
    fn a_clipboard_tool_is_never_the_newcomer() {
        let procs = [proc(40, 1, 480.0, "wl-copy"), proc(41, 1, 481.0, "wl-paste"), proc(50, 1, 500.0, "mygame-bin")];
        assert_eq!(newcomer(&procs, &HashSet::from([40, 41, 50]), &HashSet::from([50]), Some(501.0)), Owner::Unknown, "the game's second window");
        assert_eq!(newcomer(&procs, &HashSet::from([40, 41, 50]), &HashSet::new(), Some(501.0)), Owner::Is(50));
    }

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Folder {
            let dir = std::env::temp_dir().join(format!("kairos-owner-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Folder(dir)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_flatpak_info_file_is_only_read_when_it_is_one() {
        let dir = Folder::new("flatpak");
        let (real, huge, pipe) = (dir.0.join("real"), dir.0.join("huge"), dir.0.join("pipe"));
        fs::write(&real, "[Application]\nname=org.gnome.Builder\nruntime=x\n[Context]\nname=no\n").unwrap();
        assert_eq!(flatpak_app(&real).as_deref(), Some("org.gnome.Builder"));
        fs::write(&huge, format!("{}[Application]\nname=late\n", "x\n".repeat(INFO_MAX as usize))).unwrap();
        assert_eq!(flatpak_app(&huge), None);
        assert!(std::process::Command::new("mkfifo").arg(&pipe).status().unwrap().success());
        let (tx, rx) = channel();
        thread::spawn(move || tx.send(flatpak_app(&pipe)));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(None), "a pipe nobody writes to");
    }

    #[test]
    fn a_windows_launcher_file_is_read_once() {
        let dir = Folder::new("launcher");
        let file = dir.0.join("org.example.Thing.desktop");
        fs::write(&file, "[Desktop Entry]\nExec=/opt/thing/thing-bin\n").unwrap();
        let mut k = Known { app_id: "org.example.Thing".into(), ..Known::default() };
        let folders = [dir.0.clone()];
        assert_eq!(k.launcher(&folders).name.as_deref(), Some("thing-bin"));
        fs::remove_file(&file).unwrap();
        assert_eq!(k.launcher(&folders).name.as_deref(), Some("thing-bin"));
    }

    #[test]
    fn a_program_that_just_started_is_looked_at_again_soon() {
        let mut owners = Owners {
            env: SessionEnv::default(),
            socket: PathBuf::new(),
            folders: Vec::new(),
            windows: Windows::of(Window { id: 1, app_id: "code".into(), title: String::new() }),
            last_front: 1,
            known: HashMap::new(),
            typed: Typed::default(),
            shells: None,
            polled: Instant::now(),
            told: HashSet::new(),
            asked: None,
        };
        let mut owned_since = |at: f64| {
            owners.known.insert(1, Known { app_id: "code".into(), owner: Some((40, at)), ..Known::default() });
            owners.wait()
        };
        assert_eq!(owned_since(since_boot()), POLL);
        assert_eq!(owned_since(since_boot() - FRESH - 1.0), RETRY);
    }

    #[test]
    fn an_installed_apps_window_is_never_the_newcomers() {
        let procs = [proc(10, 1, 1.0, "chat-bin"), proc(40, 1, 500.0, "mygame-bin")];
        let clients = HashSet::from([10, 40]);
        let owner = |app_id: &str, launcher: &Launcher| owner_of(app_id, launcher, &procs, Some(&clients), &HashSet::new(), Some(501.0));
        let installed = Launcher { name: Some("talk".into()), ..Launcher::default() };
        assert_eq!(owner("org.example.Talk", &installed), Owner::Unknown);
        assert_eq!(owner("space.Invaders", &Launcher::default()), Owner::Is(40));
        assert_eq!(owner("", &Launcher::default()), Owner::Is(40), "many game libraries set no app id");
    }
}
