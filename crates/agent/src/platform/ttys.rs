//! Some terminals draw every window from one process (Terminal and iTerm2 on macOS, gnome-terminal, Konsole and Ptyxis
//! on Linux) and don't say which of their shells a window shows. Each shell reads its own terminal device, and the
//! system moves the device's access time when it does, so the device that moves while someone types in a window is
//! that window's. A window is learned the first time someone types in it and shows none of the terminal's sessions
//! until then. A tmux, zellij or screen client in a window shows panes that run under the multiplexer's server, away
//! from the terminal, and those panes are learned the same way.

use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::classify::{is_one_of, terminal_window, Procs, Terminal, Tree};
use crate::now;
use crate::platform::Foreground;

const POLL: Duration = Duration::from_secs(1);
// The processes are looked at again this often (polls), the devices' times every poll.
const RESCAN: u32 = 5;
const IDLE: Duration = Duration::from_secs(3600);
// An app off the list becomes a terminal when it starts a shell.
const NO_SHELL_YET: Duration = Duration::from_secs(15);
// Reads right after a window comes to the front can be the terminal telling the programs in both windows about the
// switch.
const SETTLE: f64 = 2.0;
const MAX_LEARNED: usize = 256;
const MULTIPLEXERS: &[&str] = &["tmux", "zellij", "screen"];

/// The terminal devices a terminal's windows run, each with the topmost processes on it. A program inside a shell that
/// opens a terminal of its own (`script`, an agent's pty) stays part of that shell's session. A window running a
/// multiplexer's client shows one of its server's panes, so every pane of that multiplexer stands in for the window's
/// own device, and the flag says so.
pub fn sessions<P: Procs>(p: &P, owner: u32) -> (Vec<(u64, Vec<u32>)>, bool) {
    let (mut out, on) = devices(p, owner);
    let clients: Vec<(u64, &str)> = on.iter().filter_map(|(&pid, &tty)| Some((tty, multiplexer(&p.name(pid))?))).collect();
    if clients.is_empty() {
        return (out, false);
    }
    // A server leaves the terminal it was started from.
    let mut servers: Vec<u32> = p
        .tree()
        .pids()
        .filter(|&pid| multiplexer(&p.name(pid)).is_some_and(|m| clients.iter().any(|(_, c)| *c == m)) && p.tty(pid).is_none())
        .collect();
    if servers.is_empty() {
        return (out, false);
    }
    servers.sort_unstable();
    out.retain(|(tty, _)| !clients.iter().any(|(t, _)| t == tty));
    for server in servers {
        for (tty, tops) in devices(p, server).0 {
            if !out.iter().any(|(t, _)| *t == tty) {
                out.push((tty, tops));
            }
        }
    }
    (out, true)
}

/// The session that took the last keystroke, when only one did: what a panel shows (macOS). The app's own windows are
/// behind another app's then, so the keys went to the panel, even when they last went to this session with one of those
/// windows behind it and that window learned it.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn typed_session<P: Procs>(p: &P, owner: u32) -> Option<Vec<u32>> {
    let mut typed = sessions(p, owner).0.into_iter().filter(|&(tty, _)| p.typed_into(tty));
    let (_, tops) = typed.next()?;
    typed.next().is_none().then_some(tops)
}

/// The sessions under `owner`, and the device of every process in one.
pub fn devices<P: Procs>(p: &P, owner: u32) -> (Vec<(u64, Vec<u32>)>, HashMap<u32, u64>) {
    // A terminal started from a text console (Hyprland or sway run from a login) keeps that console, and so do its own
    // helpers, like kitty's kittens. It's none of the terminal's windows.
    let own = p.tty(owner);
    let mut on: HashMap<u32, Option<u64>> = HashMap::from([(owner, None)]);
    let mut out: Vec<(u64, Vec<u32>)> = Vec::new();
    for (pid, _) in p.tree().descendants(owner) {
        let inherited = p.tree().parent(pid).and_then(|parent| on.get(&parent).copied().flatten());
        let session = inherited.or_else(|| {
            let tty = p.tty(pid).filter(|t| Some(*t) != own)?;
            match out.iter_mut().find(|(t, _)| *t == tty) {
                Some((_, tops)) => tops.push(pid),
                None => out.push((tty, vec![pid])),
            }
            Some(tty)
        });
        on.insert(pid, session);
    }
    (out, on.into_iter().filter_map(|(pid, tty)| Some((pid, tty?))).collect())
}

fn multiplexer(name: &str) -> Option<&'static str> {
    MULTIPLEXERS.iter().copied().find(|m| is_one_of(&[m], name))
}

pub fn secs(t: SystemTime) -> Option<f64> {
    t.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs_f64())
}

#[derive(Default)]
pub struct Learner {
    since: f64,
    times: HashMap<u64, f64>,
    /// Window -> the terminal, the device, and the lowest top process of the session learned on it.
    learned: HashMap<u64, (u32, u64, u32)>,
}

impl Learner {
    /// Reads from before the change can't be told apart from the switch itself.
    pub fn front_changed(&mut self, now: f64) {
        self.since = now;
        self.times.clear();
    }

    /// The windows of a terminal that quit are gone, and the next one may show their sessions (iTerm2's tabs, a tmux pane).
    fn forget_quit(&mut self, running: &Tree) {
        self.learned.retain(|_, (owner, ..)| running.parent(*owner).is_some());
    }

    /// One look at the terminal `owner` with `window` in front: its devices, each with the top processes of its session,
    /// and their access times. `typed` is whether a key was pressed since the last look, true where the system can't
    /// tell keys from other input.
    pub fn poll(&mut self, owner: u32, window: u64, typed: bool, ttys: &[(u64, &[u32], Option<f64>)]) {
        let moved: Vec<u64> = ttys
            .iter()
            .filter_map(|&(t, _, at)| {
                let at = at?;
                (at > *self.times.get(&t)? && at >= self.since + SETTLE).then_some(t)
            })
            .collect();
        self.times = ttys.iter().filter_map(|&(t, _, at)| Some((t, at?))).collect();
        // Devices are handed out again once their session ends, so a device now running another session belongs to
        // a new window, even when the window that learned it was in a terminal that has since quit.
        self.learned.retain(|_, (o, t, lead)| match ttys.iter().find(|(d, ..)| d == t) {
            Some((_, tops, _)) => tops.contains(lead),
            None => *o != owner,
        });
        if moved.len() > 1 {
            // A tab switch inside the window tells the programs in both tabs.
            self.learned.remove(&window);
            return;
        }
        let [tty] = moved[..] else { return };
        let elsewhere = self.learned.iter().any(|(w, (_, t, _))| *w != window && *t == tty);
        if !typed || window == 0 || elsewhere {
            return;
        }
        let Some(&lead) = ttys.iter().find(|(d, ..)| *d == tty).and_then(|(_, tops, _)| tops.iter().min()) else { return };
        if self.learned.len() >= MAX_LEARNED {
            self.learned.clear();
        }
        self.learned.insert(window, (owner, tty, lead));
    }

    pub fn shown(&self, owner: u32, window: u64) -> Option<u64> {
        self.learned.get(&window).filter(|(o, ..)| *o == owner).map(|&(_, t, _)| t)
    }
}

pub struct Hooks<P> {
    pub scan: fn() -> P,
    pub atime: fn(u64) -> Option<f64>,
    /// Whether a key was pressed in the last this many seconds.
    pub typed: fn(f64) -> bool,
    /// Told when the terminal in front was typed in.
    pub read: Option<fn(f64)>,
}

/// When any of the terminal's own devices was last read. The panes of a multiplexer aren't among them: an agent can type
/// in those, and what a person types there comes through the client's.
#[derive(Default)]
struct LastRead {
    since: f64,
    at: Option<f64>,
}

impl LastRead {
    fn moved(&mut self, times: impl Iterator<Item = f64>) -> Option<f64> {
        let newest = times.reduce(f64::max)?;
        self.at.replace(newest).filter(|before| newest > *before && newest >= self.since + SETTLE).map(|_| newest)
    }
}

/// Sits between the focus backend and the tracker: reports pass through, and while a terminal is in front the
/// sessions of the window are filled in and sent again when they change.
pub fn spawn<P: Procs + 'static>(out: Sender<Option<Foreground>>, hooks: Hooks<P>) -> Sender<Option<Foreground>> {
    let (tx, rx) = channel();
    thread::spawn(move || run(&rx, &out, &hooks));
    tx
}

struct Look<P> {
    procs: P,
    terminal: Terminal,
    sessions: Vec<(u64, Vec<u32>)>,
    away: bool,
    own: Vec<u64>,
}

fn run<P: Procs>(rx: &Receiver<Option<Foreground>>, out: &Sender<Option<Foreground>>, hooks: &Hooks<P>) {
    let mut learner = Learner::default();
    let mut current: Option<Foreground> = None;
    let mut sent: Option<Foreground> = None;
    let mut seen: Option<Look<P>> = None;
    let mut polls = 0;
    let mut last = now();
    let mut last_read = LastRead::default();
    loop {
        let wait = match seen.as_ref().map(|l| l.terminal) {
            Some(Terminal::Yes | Terminal::Untyped) => POLL,
            Some(Terminal::No) => NO_SHELL_YET,
            Some(Terminal::Never) | None => IDLE,
        };
        match rx.recv_timeout(wait) {
            Ok(fg) => {
                current = fg;
                while let Ok(newer) = rx.try_recv() {
                    current = newer;
                }
                learner.front_changed(now());
                last_read = LastRead { since: now(), at: None };
                seen = None;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let fg = current.clone().map(|fg| {
            if !fg.sessions.is_empty() {
                return fg;
            }
            polls += 1;
            let old = seen.take().filter(|l| l.terminal != Terminal::No && polls % RESCAN != 0);
            let look = match old {
                Some(l) if l.terminal != Terminal::Untyped => l,
                old => {
                    let scanning = std::time::Instant::now();
                    let procs = old.map_or_else(hooks.scan, |l| l.procs);
                    learner.forget_quit(procs.tree());
                    let terminal = terminal_window(&procs, fg.pid, &fg.wclass);
                    let (sessions, away) = if terminal == Terminal::Yes { sessions(&procs, fg.pid) } else { (Vec::new(), false) };
                    let own = if terminal == Terminal::Yes && hooks.read.is_some() { devices(&procs, fg.pid).0 } else { Vec::new() };
                    let own = own.into_iter().map(|(tty, _)| tty).collect();
                    crate::slow::note("proc_scan", "terminal", scanning);
                    Look { procs, terminal, sessions, away, own }
                }
            };
            let Look { terminal, sessions, away, own, .. } = &*seen.insert(look);
            if *terminal != Terminal::Yes {
                return fg;
            }
            let ttys: Vec<(u64, &[u32], Option<f64>)> =
                sessions.iter().map(|(t, tops)| (*t, tops.as_slice(), (hooks.atime)(*t))).collect();
            let at = now();
            learner.poll(fg.pid, fg.window, (hooks.typed)(at - last), &ttys);
            last = at;
            if let (Some(read), Some(at)) = (hooks.read, last_read.moved(own.iter().filter_map(|&t| (hooks.atime)(t)))) {
                read(at);
            }
            if sessions.len() < 2 && !away {
                return fg;
            }
            let shown = match &sessions[..] {
                [only] => Some(only),
                _ => learner.shown(fg.pid, fg.window).and_then(|t| sessions.iter().find(|(d, _)| *d == t)),
            };
            Foreground { sessions: shown.map_or_else(|| vec![fg.pid], |(_, tops)| tops.clone()), ..fg }
        });
        if fg != sent {
            if out.send(fg.clone()).is_err() {
                return;
            }
            sent = fg;
        }
    }
}

/// Shared by the macOS and Linux tests, on a real terminal device.
#[cfg(test)]
pub fn check_a_real_terminal(atime: fn(u64) -> Option<f64>, tty: fn(u32) -> Option<u64>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static STEP: AtomicUsize = AtomicUsize::new(0);
    let (done, finished) = channel();
    thread::spawn(move || {
        terminal_steps(atime, tty, &|n| STEP.store(n, Ordering::Relaxed));
        let _ = done.send(());
    });
    match finished.recv_timeout(Duration::from_secs(20)) {
        Ok(()) => {}
        Err(RecvTimeoutError::Timeout) => panic!("stuck after step {}", STEP.load(Ordering::Relaxed)),
        Err(RecvTimeoutError::Disconnected) => panic!("failed after step {}", STEP.load(Ordering::Relaxed)),
    }
}

#[cfg(test)]
fn terminal_steps(atime: fn(u64) -> Option<f64>, tty: fn(u32) -> Option<u64>, step: &dyn Fn(usize)) {
    use std::ffi::CStr;
    use std::fs::{File, FileTimes, OpenOptions};
    use std::io::{Read, Write};
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    // _IO('t', 97), which the libc crate leaves out for macOS.
    #[cfg(target_os = "macos")]
    const TIOCSCTTY: libc::c_ulong = 0x2000_7461;
    #[cfg(not(target_os = "macos"))]
    const TIOCSCTTY: libc::Ioctl = libc::TIOCSCTTY;

    // SAFETY: plain libc calls on a descriptor this test owns; ptsname's buffer is copied before anything else runs.
    let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
    assert!(master >= 0, "no pty");
    step(1);
    assert_eq!(unsafe { libc::grantpt(master) }, 0);
    assert_eq!(unsafe { libc::unlockpt(master) }, 0);
    let path = unsafe { CStr::from_ptr(libc::ptsname(master)) }.to_str().unwrap().to_owned();
    step(2);
    // SAFETY: the descriptor was just opened and nothing else owns it.
    let mut master = unsafe { File::from_raw_fd(master) };
    // On macOS a process that owned the terminal can't finish exiting while the echo of what was typed sits unread.
    let mut echo = master.try_clone().unwrap();
    thread::spawn(move || while let Ok(1..) = echo.read(&mut [0u8; 64]) {});
    let slave = OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOCTTY).open(&path).unwrap();
    step(3);
    let dev = slave.metadata().unwrap().rdev();
    let long_ago = UNIX_EPOCH + Duration::from_secs(1_000_000);
    slave.set_times(FileTimes::new().set_accessed(long_ago)).unwrap();
    step(4);
    let before = atime(dev);
    step(5);
    assert!(before.is_some_and(|a| a < 1_000_001.0), "{path} reads back the time set: {before:?}");

    master.write_all(b"x\n").unwrap();
    step(6);
    let mut got = [0u8; 2];
    (&slave).read_exact(&mut got).unwrap();
    step(7);
    let after = atime(dev).unwrap();
    step(8);
    println!("{path}: access time {after:.3} after a read, now {:.3}", now());
    assert!(after > 1_000_001.0 && (now() - after).abs() < 10.0, "a read moves the access time: {after}");

    // A process whose terminal this is (it never reads, so job control can't stop it).
    let mut on_it = Command::new("sleep");
    on_it.arg("30").stdin(slave.try_clone().unwrap()).stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        on_it.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = on_it.spawn().unwrap();
    step(9);
    let seen = tty(child.id());
    step(10);
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(seen, Some(dev), "the process runs on {path}");
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    const OWNER: u32 = 10;
    const W1: u64 = 101;
    const W2: u64 = 102;
    const T1: u64 = 7001;
    const T2: u64 = 7002;

    struct Fake {
        tree: Tree,
        ttys: HashMap<u32, u64>,
        names: HashMap<u32, &'static str>,
    }

    impl Procs for Fake {
        const TITLE_HINTS: bool = false;
        fn tree(&self) -> &Tree {
            &self.tree
        }
        fn name(&self, pid: u32) -> String {
            if pid == OWNER { "gnome-terminal-server".into() } else { self.names.get(&pid).copied().unwrap_or_default().into() }
        }
        fn exe(&self, _pid: u32) -> Option<PathBuf> {
            None
        }
        fn cwd(&self, _pid: u32) -> Option<PathBuf> {
            None
        }
        fn cmdline(&self, _pid: u32) -> Vec<String> {
            Vec::new()
        }
        fn tty(&self, pid: u32) -> Option<u64> {
            self.ttys.get(&pid).copied()
        }
    }

    #[test]
    fn sessions_group_by_the_topmost_process_on_each_device() {
        let mut tree = Tree::default();
        // Terminal -> login (root's, its device unreadable) -> zsh -> lab -> claude on the lab's own pty.
        for (pid, parent) in [(20, OWNER), (21, 20), (22, 21), (23, 22), (30, OWNER), (31, 30), (40, OWNER)] {
            tree.insert(pid, parent);
        }
        let ttys = HashMap::from([(21, T1), (22, T1), (23, 9999), (31, T2), (30, T2)]);
        let got = sessions(&Fake { tree, ttys, names: HashMap::new() }, OWNER);
        assert_eq!(got, (vec![(T2, vec![30]), (T1, vec![21])], false));
    }

    const T3: u64 = 7003;
    const T4: u64 = 7004;

    // One window runs a tmux client (21) on T1, another a shell on T2. The tmux server (50) left the terminal and runs
    // a pane on T3 with an agent in it and one on T4. A screen server (70) has a pane too, but no window shows screen.
    fn tmux_windows() -> Fake {
        let mut tree = Tree::default();
        for (pid, parent) in [(20, OWNER), (21, 20), (30, OWNER), (50, 1), (51, 50), (52, 51), (60, 50), (70, 1), (71, 70)] {
            tree.insert(pid, parent);
        }
        let ttys = HashMap::from([(20, T1), (21, T1), (30, T2), (51, T3), (52, T3), (60, T4), (71, 7005)]);
        let names = HashMap::from([(21, "tmux"), (50, "tmux"), (52, "claude"), (70, "screen")]);
        Fake { tree, ttys, names }
    }

    #[test]
    fn a_window_running_tmux_shows_the_servers_panes() {
        let got = sessions(&tmux_windows(), OWNER);
        assert_eq!(got, (vec![(T2, vec![30]), (T3, vec![51]), (T4, vec![60])], true));
    }

    fn one_tmux_pane() -> Fake {
        let mut tree = Tree::default();
        for (pid, parent) in [(20, OWNER), (21, 20), (50, 1), (51, 50), (52, 51)] {
            tree.insert(pid, parent);
        }
        let ttys = HashMap::from([(20, T1), (21, T1), (51, T3), (52, T3)]);
        let names = HashMap::from([(21, "tmux"), (50, "tmux"), (52, "claude")]);
        Fake { tree, ttys, names }
    }

    #[test]
    fn a_window_with_the_only_tmux_pane_shows_it_without_typing() {
        let (out, reports) = channel();
        let tx = spawn(out, Hooks { scan: one_tmux_pane, atime: |_| None, typed: |_| false, read: None });
        let fg = Foreground { pid: OWNER, wclass: String::new(), title: String::new(), sessions: Vec::new(), window: W1 };
        tx.send(Some(fg)).unwrap();
        let first = reports.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        assert_eq!(first.sessions, vec![51]);
    }

    // Keys went to the shell on T1.
    static TYPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    // An app nobody listed, running a shell with a tmux client in it, and whether a device took the last key.
    struct Unlisted(Fake, fn(u64) -> bool);

    impl Procs for Unlisted {
        const TITLE_HINTS: bool = false;
        fn tree(&self) -> &Tree {
            self.0.tree()
        }
        fn name(&self, pid: u32) -> String {
            match pid {
                OWNER => "someterm".into(),
                20 => "zsh".into(),
                _ => self.0.name(pid),
            }
        }
        fn exe(&self, _pid: u32) -> Option<PathBuf> {
            None
        }
        fn cwd(&self, _pid: u32) -> Option<PathBuf> {
            None
        }
        fn cmdline(&self, _pid: u32) -> Vec<String> {
            Vec::new()
        }
        fn tty(&self, pid: u32) -> Option<u64> {
            self.0.tty(pid)
        }
        fn typed_into(&self, tty: u64) -> bool {
            self.1(tty)
        }
    }

    #[test]
    fn a_panel_shows_the_session_that_took_the_last_key() {
        assert_eq!(typed_session(&Unlisted(two_windows(), |t| t == T2), OWNER), Some(vec![30]));
        assert_eq!(typed_session(&Unlisted(two_windows(), |_| true), OWNER), None, "another program read its terminal too");
        assert_eq!(typed_session(&Unlisted(two_windows(), |_| false), OWNER), None);
        let in_tmux = |t| t == T1 || t == T3;
        assert_eq!(typed_session(&Unlisted(tmux_windows(), in_tmux), OWNER), Some(vec![51]), "a tmux pane in the panel");
    }

    #[test]
    fn a_window_that_comes_with_its_session_keeps_it() {
        let (out, reports) = channel();
        let tx = spawn(out, Hooks { scan: two_windows, atime: |_| None, typed: |_| true, read: None });
        let fg = Foreground { pid: OWNER, wclass: String::new(), title: String::new(), sessions: vec![30], window: W2 };
        tx.send(Some(fg.clone())).unwrap();
        assert_eq!(reports.recv_timeout(Duration::from_secs(5)).unwrap(), Some(fg));
    }

    #[test]
    fn an_unlisted_terminal_shows_its_pane_once_someone_types_in_it() {
        let (out, reports) = channel();
        let tx = spawn(out, Hooks { scan: || Unlisted(one_tmux_pane(), |_| TYPED.load(std::sync::atomic::Ordering::Relaxed)), atime: |_| None, typed: |_| false, read: None });
        let fg = Foreground { pid: OWNER, wclass: String::new(), title: String::new(), sessions: Vec::new(), window: W1 };
        tx.send(Some(fg.clone())).unwrap();
        assert_eq!(reports.recv_timeout(Duration::from_secs(5)).unwrap(), Some(fg), "the last key went to another app");
        TYPED.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(reports.recv_timeout(Duration::from_secs(5)).unwrap().unwrap().sessions, vec![51]);
    }

    // The top processes of the sessions on T1 and T2.
    const ON_T1: &[u32] = &[20];
    const ON_T2: &[u32] = &[30];

    #[test]
    fn typing_in_the_terminal_in_front_is_seen_and_a_pane_an_agent_types_in_isnt() {
        static READ: std::sync::Mutex<Vec<f64>> = std::sync::Mutex::new(Vec::new());
        static AT: std::sync::Mutex<[f64; 2]> = std::sync::Mutex::new([50.0, 60.0]);
        let atime = |tty| Some(AT.lock().unwrap()[usize::from(tty != T1)]);
        let (out, _reports) = channel();
        let tx = spawn(out, Hooks { scan: one_tmux_pane, atime, typed: |_| true, read: Some(|at| READ.lock().unwrap().push(at)) });
        tx.send(Some(Foreground { pid: OWNER, wclass: String::new(), title: String::new(), sessions: Vec::new(), window: W1 })).unwrap();
        thread::sleep(POLL + POLL / 2);
        AT.lock().unwrap()[1] = now() + 5.0;
        thread::sleep(POLL + POLL / 2);
        assert!(READ.lock().unwrap().is_empty());
        let typed = now() + 5.0;
        AT.lock().unwrap()[0] = typed;
        thread::sleep(POLL + POLL / 2);
        assert_eq!(*READ.lock().unwrap(), [typed]);
    }

    #[test]
    fn reads_from_the_switch_to_a_terminal_are_no_typing() {
        let mut l = LastRead { since: 100.0, at: None };
        assert_eq!(l.moved([50.0, 60.0].into_iter()), None);
        assert_eq!(l.moved([101.0, 60.0].into_iter()), None);
        assert_eq!(l.moved([101.0, 103.0].into_iter()), Some(103.0));
        assert_eq!(l.moved([101.0, 103.0].into_iter()), None);
        assert_eq!(l.moved(std::iter::empty()), None);
    }

    fn poll(l: &mut Learner, window: u64, typed: bool, t1: f64, t2: f64) {
        l.poll(OWNER, window, typed, &[(T1, ON_T1, Some(t1)), (T2, ON_T2, Some(t2))]);
    }

    #[test]
    fn typing_in_a_window_teaches_which_session_it_shows() {
        let mut l = Learner::default();
        l.front_changed(100.0);
        poll(&mut l, W1, false, 50.0, 60.0);
        assert_eq!(l.shown(OWNER, W1), None, "nothing known before anyone types");
        poll(&mut l, W1, true, 105.0, 60.0);
        assert_eq!(l.shown(OWNER, W1), Some(T1));

        l.front_changed(110.0);
        poll(&mut l, W2, true, 105.0, 60.0);
        poll(&mut l, W2, true, 111.0, 111.0);
        assert_eq!(l.shown(OWNER, W2), None, "the switch itself moved both");
        poll(&mut l, W2, true, 111.0, 118.0);
        assert_eq!(l.shown(OWNER, W2), Some(T2));

        l.front_changed(120.0);
        poll(&mut l, W1, false, 111.0, 118.0);
        assert_eq!(l.shown(OWNER, W1), Some(T1), "coming back needs no typing");
    }

    #[test]
    fn reads_that_can_be_the_switch_teach_nothing() {
        let mut l = Learner::default();
        l.front_changed(100.0);
        poll(&mut l, W2, true, 50.0, 60.0);
        poll(&mut l, W2, true, 101.0, 60.0);
        assert_eq!(l.shown(OWNER, W2), None, "the window left behind read right after the switch");
        poll(&mut l, W2, false, 130.0, 60.0);
        assert_eq!(l.shown(OWNER, W2), None, "a read with no key pressed, like a scroll over a window behind");
    }

    #[test]
    fn a_session_known_for_one_window_is_never_taken_for_another() {
        let mut l = Learner::default();
        l.front_changed(100.0);
        poll(&mut l, W1, true, 50.0, 60.0);
        poll(&mut l, W1, true, 105.0, 60.0);
        l.front_changed(110.0);
        poll(&mut l, W2, true, 105.0, 60.0);
        poll(&mut l, W2, true, 120.0, 60.0);
        assert_eq!(l.shown(OWNER, W2), None);
        assert_eq!(l.shown(OWNER, W1), Some(T1));
    }

    #[test]
    fn a_tab_switch_inside_one_window_moves_to_the_tab_typed_in() {
        let mut l = Learner::default();
        l.front_changed(100.0);
        poll(&mut l, W1, true, 50.0, 60.0);
        poll(&mut l, W1, true, 105.0, 60.0);
        poll(&mut l, W1, true, 105.0, 109.0);
        assert_eq!(l.shown(OWNER, W1), Some(T2));
    }

    #[test]
    fn a_tab_switch_that_both_tabs_hear_forgets_the_window_until_typing() {
        let mut l = Learner::default();
        l.front_changed(100.0);
        poll(&mut l, W1, true, 50.0, 60.0);
        poll(&mut l, W1, true, 105.0, 60.0);
        poll(&mut l, W1, false, 120.0, 120.0);
        assert_eq!(l.shown(OWNER, W1), None);
        poll(&mut l, W1, true, 120.0, 125.0);
        assert_eq!(l.shown(OWNER, W1), Some(T2));
    }

    #[test]
    fn a_closed_session_or_an_unknown_window_shows_nothing() {
        let mut l = Learner::default();
        l.front_changed(100.0);
        poll(&mut l, W1, true, 50.0, 60.0);
        poll(&mut l, W1, true, 105.0, 60.0);
        l.poll(OWNER, W1, true, &[(T2, ON_T2, Some(60.0))]);
        assert_eq!(l.shown(OWNER, W1), None);

        let mut l = Learner::default();
        l.front_changed(100.0);
        poll(&mut l, 0, true, 50.0, 60.0);
        poll(&mut l, 0, true, 105.0, 60.0);
        assert_eq!(l.shown(OWNER, 0), None, "a backend that can't name the window");
    }

    #[test]
    fn another_terminal_keeps_its_own_windows() {
        let mut l = Learner::default();
        l.front_changed(100.0);
        poll(&mut l, W1, true, 50.0, 60.0);
        poll(&mut l, W1, true, 105.0, 60.0);
        l.front_changed(110.0);
        l.poll(99, W2, true, &[(8001, &[80], Some(1.0)), (8002, &[81], Some(1.0))]);
        assert_eq!(l.shown(OWNER, W1), Some(T1));
        assert_eq!(l.shown(99, W1), None);
        l.poll(99, W2, true, &[(T1, ON_T1, Some(105.0))]);
        assert_eq!(l.shown(OWNER, W1), Some(T1), "the same tmux pane shown in a window of each terminal");
    }

    #[test]
    fn a_device_handed_out_again_is_learned_by_its_new_window() {
        let mut l = Learner::default();
        l.front_changed(100.0);
        poll(&mut l, W1, true, 50.0, 60.0);
        poll(&mut l, W1, true, 105.0, 60.0);
        assert_eq!(l.shown(OWNER, W1), Some(T1));

        // That terminal quit and a new one (99) got T1 for its window, with a new shell (40) on it.
        let new_terminal = |t1| [(T1, &[40][..], Some(t1)), (8002, &[81][..], Some(1.0))];
        l.front_changed(110.0);
        l.poll(99, W2, true, &new_terminal(105.0));
        l.poll(99, W2, true, &new_terminal(120.0));
        assert_eq!(l.shown(99, W2), Some(T1));

        // Within one terminal: W2's session ended while the terminal was behind, and a new window got its device.
        let mut l = Learner::default();
        l.front_changed(100.0);
        poll(&mut l, W2, true, 50.0, 60.0);
        poll(&mut l, W2, true, 105.0, 60.0);
        let new_window = |t1| [(T1, &[25][..], Some(t1)), (T2, ON_T2, Some(60.0))];
        l.front_changed(110.0);
        l.poll(OWNER, W1, true, &new_window(105.0));
        l.poll(OWNER, W1, true, &new_window(120.0));
        assert_eq!(l.shown(OWNER, W1), Some(T1));
        assert_eq!(l.shown(OWNER, W2), None);
    }

    #[test]
    fn the_device_a_terminal_was_started_from_is_none_of_its_windows() {
        // kitty run from a text console keeps it, and so do its kittens (21, 22). The window's shell (30) has a pty.
        let mut tree = Tree::default();
        for (pid, parent) in [(21, OWNER), (22, OWNER), (30, OWNER), (31, 30)] {
            tree.insert(pid, parent);
        }
        let ttys = HashMap::from([(OWNER, 7009), (21, 7009), (22, 7009), (30, T1), (31, T1)]);
        let got = sessions(&Fake { tree, ttys, names: HashMap::new() }, OWNER);
        assert_eq!(got, (vec![(T1, vec![30])], false));
    }

    static QUIT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    static READ: std::sync::Mutex<f64> = std::sync::Mutex::new(50.0);

    // iTerm2 (10) quit and the next one (99) shows the same two shells.
    fn restarted() -> Fake {
        let owner = if QUIT.load(std::sync::atomic::Ordering::Relaxed) { 99 } else { OWNER };
        let mut tree = Tree::default();
        for (pid, parent) in [(owner, 1), (20, owner), (30, owner)] {
            tree.insert(pid, parent);
        }
        Fake { tree, ttys: HashMap::from([(20, T1), (30, T2)]), names: HashMap::from([(99, "iterm2")]) }
    }

    #[test]
    fn a_session_the_next_terminal_shows_again_is_learned_by_its_new_window() {
        let (out, reports) = channel();
        let atime = |tty| Some(if tty == T1 { *READ.lock().unwrap() } else { 60.0 });
        let tx = spawn(out, Hooks { scan: restarted, atime, typed: |_| true, read: None });
        let next = || reports.recv_timeout(Duration::from_secs(5)).expect("a report").unwrap().sessions;
        for (owner, window) in [(OWNER, W1), (99, W2)] {
            QUIT.store(owner == 99, std::sync::atomic::Ordering::Relaxed);
            tx.send(Some(Foreground { pid: owner, wclass: String::new(), title: String::new(), sessions: Vec::new(), window })).unwrap();
            assert_eq!(next(), vec![owner]);
            *READ.lock().unwrap() = now() + 3.0;
            assert_eq!(next(), vec![20]);
        }
    }

    static TIMES: std::sync::Mutex<[f64; 2]> = std::sync::Mutex::new([50.0, 60.0]);

    fn two_windows() -> Fake {
        let mut tree = Tree::default();
        tree.insert(20, OWNER);
        tree.insert(30, OWNER);
        Fake { tree, ttys: HashMap::from([(20, T1), (30, T2)]), names: HashMap::new() }
    }

    fn time_of(tty: u64) -> Option<f64> {
        let t = TIMES.lock().unwrap();
        Some(if tty == T1 { t[0] } else { t[1] })
    }

    #[test]
    fn the_filter_fills_in_the_window_once_someone_types_in_it() {
        let (out, reports) = channel();
        let tx = spawn(out, Hooks { scan: two_windows, atime: time_of, typed: |_| true, read: None });
        let fg = Foreground { pid: OWNER, wclass: String::new(), title: String::new(), sessions: Vec::new(), window: W1 };
        tx.send(Some(fg.clone())).unwrap();
        let first = reports.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        assert_eq!(first.sessions, vec![OWNER], "two sessions, none known: the window shows none");
        TIMES.lock().unwrap()[0] = now() + 3.0;
        let learned = reports.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        assert_eq!(learned.sessions, vec![20]);

        let other = Foreground { pid: 77, ..fg };
        tx.send(Some(other.clone())).unwrap();
        assert_eq!(reports.recv_timeout(Duration::from_secs(5)).unwrap(), Some(other), "other apps pass through");
    }
}
