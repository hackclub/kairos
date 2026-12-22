//! A terminal window here whose ssh or mosh-client is connected to a machine in remotes.json shows a session there
//! (see `kairos_core::remote`). Its local process tree ends at ssh or mosh-client, so while it is in front the machine is
//! asked, over a login of Kairos's own and away from the focus thread, which programs the session runs: the login's own,
//! or the tmux pane its tmux client shows. The answer is classed like a local terminal's processes, with folders in the
//! copy of the home kept here (see `copy`). When it's on in settings kairosd adds machines to remotes.json (see `search`).

mod copy;
mod link;
mod search;

use std::collections::{BTreeSet, HashMap};
use std::{fs, io};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use kairos_core::event::{Event, Kind};
use kairos_core::remote::{self, Endpoint, Remote, Remotes};

use crate::classify::{normalize, Procs, Tree};
use crate::diag::diag;
use crate::{now, status, update, Msg};
use link::Link;

pub use copy::{found, readers};

/// The window the session's processes hang under.
pub const ROOT: u32 = 0;
// The focus tracker looks again every few seconds while a terminal is in front: each look asks the machine at most once.
const FRESH: Duration = Duration::from_secs(2);
// ssh to any other machine, `git push` included, is looked up again this rarely.
const ELSEWHERE: Duration = Duration::from_secs(60);
// A window not looked at for this long is forgotten. Until then coming back to it shows what it did, while it's asked again.
const FORGET: Duration = Duration::from_secs(3600);
// A connection that drops for a moment freezes the person's window too, and it goes on where it was.
const HOLD: Duration = Duration::from_secs(60);
const QUIET: Duration = Duration::from_secs(8);
// ssh's config can change while kairosd runs.
const CONFIG_FOR: Duration = Duration::from_secs(600);
const MAX_FOLDERS: usize = 64;
// How often a window has to show a session before Kairos says the person uses ssh: a minute in all.
const LOOKS: u32 = 20;

/// What the ssh or mosh in a window here is connected to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    /// The ssh arguments that say where it goes, the host last.
    dest: Vec<String>,
    select: Select,
    /// The person is in a shell or a program there. Otherwise it's `git push`, a tunnel or some other command.
    works_there: bool,
    /// The ssh-agent it was started with.
    agent: Option<String>,
}

/// How the machine finds the login.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Select {
    /// The ssh login whose SSH_CONNECTION has this client port.
    Tcp(u16),
    /// The mosh-server on this UDP port.
    Udp(u16),
    /// The login whose terminal took keys last: ssh through a mux (ControlMaster) has no connection of its own, and a
    /// router or jump host changes the port the machine sees.
    Typed,
}

impl Select {
    fn arg(self) -> String {
        match self {
            Select::Tcp(p) => format!("tcp:{p}"),
            Select::Udp(p) => format!("udp:{p}"),
            Select::Typed => "typed".into(),
        }
    }
}

/// What a window's ssh or mosh shows, as far as is known.
#[derive(Clone)]
pub enum Answer {
    /// Not asked yet, or the machine doesn't answer.
    Waiting,
    /// It goes to a machine that isn't in remotes.json.
    Elsewhere,
    Shows(Shown),
}

/// remotes.json as it was when kairosd started, and what kairosd added since. After any other change to the file kairosd
/// starts again.
struct Setup {
    /// None until it was on once, or the first `kairos remote` command.
    on: Option<bool>,
    machines: Mutex<Vec<&'static Machine>>,
}

struct Machine {
    r: Remote,
    /// `Remote::also`, with what was found since.
    also: Mutex<Vec<Vec<String>>>,
    /// When it was added, or kairosd started.
    from: f64,
    used: Mutex<Used>,
    tries: Mutex<Tries>,
    look: Mutex<Login>,
    /// How many milliseconds its clock is ahead of this one, 0 for less than 2 seconds.
    ahead: Arc<AtomicI64>,
    /// The folders whose repo the last pass of the copy looked for, as folders in the copy.
    looked: Mutex<Vec<PathBuf>>,
}

/// A login of Kairos's own. The window's questions and the copy each have one, so neither waits for the other.
#[derive(Default)]
struct Login {
    link: Option<Link>,
    failed: u32,
    at: Option<Instant>,
}

/// What windows here last showed of a machine.
#[derive(Default)]
struct Used {
    at: Option<Instant>,
    by: SignIn,
    /// The folders its programs ran in, as it names them.
    folders: BTreeSet<String>,
}

/// How the window in front reached the machine, so Kairos gets there too: a name can work in one network only.
#[derive(Clone, Default, PartialEq)]
struct SignIn {
    way: Vec<String>,
    agent: Option<String>,
}

/// Sign-ins that failed in a row.
#[derive(Default)]
struct Tries {
    failed: u32,
    refused: bool,
    by: SignIn,
    at: Option<Instant>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn setup() -> &'static Setup {
    static SETUP: OnceLock<Setup> = OnceLock::new();
    SETUP.get_or_init(|| {
        let all = remote::load();
        let on = all.as_ref().map(|a| a.on);
        let machines = all.into_iter().flat_map(|a| a.machines).map(|r| Machine::new(r, now(), Login::default()));
        Setup { on, machines: Mutex::new(machines.collect()) }
    })
}

fn machines() -> Vec<&'static Machine> {
    lock(&setup().machines).clone()
}

struct Tell {
    tx: Sender<Msg>,
    status: status::Shared,
}

static TELL: OnceLock<Tell> = OnceLock::new();

/// Takes up what the person chose in settings.
pub fn follow(dir: &Path, on: bool) {
    if setup().on.unwrap_or_default() == on {
        return;
    }
    if let Err(e) = remote::save(&remote::load().unwrap_or_default().turned(on)) {
        return diag!("kairosd: could not turn servers {}: {e}", if on { "on" } else { "off" });
    }
    update::start_again(dir, if on { "servers were turned on" } else { "servers were turned off" });
}

/// Deletes the copies of machines that aren't in `all` any more, or are left alone.
fn drop_copies(all: &Remotes, copies: &Path) {
    let kept = |p: &Path| all.machines.iter().any(|r| !r.skip && r.mount.file_name() == p.file_name());
    for copy in fs::read_dir(copies).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| !kept(p)) {
        if let Err(e) = fs::remove_dir_all(&copy) {
            diag!("kairosd: could not delete {}: {e}", copy.display());
        }
    }
}

/// /me tells people who use ssh about it, until they set it up.
pub fn init(tx: Sender<Msg>, status: status::Shared) {
    if let Some(all) = remote::load() {
        drop_copies(&all, &remote::copies());
    }
    if setup().on.is_some() {
        let _ = tx.send(Msg::Event(Event::new(now(), None, Kind::Ssh { set_up: true })));
    }
    let _ = TELL.set(Tell { tx, status });
}

fn uses_ssh() {
    static SEEN: AtomicU32 = AtomicU32::new(0);
    if SEEN.fetch_add(1, Ordering::Relaxed) + 1 == LOOKS {
        if let Some(t) = TELL.get() {
            let _ = t.tx.send(Msg::Event(Event::new(now(), None, Kind::Ssh { set_up: false })));
        }
    }
}

impl Machine {
    fn new(r: Remote, from: f64, look: Login) -> &'static Machine {
        let used = Used { by: SignIn { way: r.ssh.clone(), agent: None }, ..Used::default() };
        Box::leak(Box::new(Machine {
            also: Mutex::new(r.also.clone()),
            r,
            from,
            used: Mutex::new(used),
            tries: Mutex::default(),
            look: Mutex::new(look),
            ahead: Arc::default(),
            looked: Mutex::default(),
        }))
    }

    fn ways(&self) -> Vec<Vec<String>> {
        std::iter::once(self.r.ssh.clone()).chain(lock(&self.also).iter().cloned()).collect()
    }

    /// The way that goes to `to`.
    fn way(&self, to: &Endpoint) -> Option<Vec<String>> {
        self.ways().into_iter().find(|w| endpoint(w).as_ref() == Some(to))
    }

    /// A new login, unless the last one failed too recently. Both threads that use the machine wait for one try.
    fn open(&self) -> Option<Link> {
        let by = lock(&self.used).by.clone();
        let mut t = lock(&self.tries);
        if t.by == by && t.at.is_some_and(|at| at.elapsed() < link::pause(t.failed, t.refused)) {
            return None;
        }
        match Link::open(remote::login(&by.way, by.agent.as_deref())) {
            Ok(l) => {
                if t.failed > 0 {
                    diag!("kairosd: remote {}: signed in", self.r.name);
                }
                *t = Tries::default();
                Some(l)
            }
            Err(why) => {
                let refused = link::refused(&why);
                let same = t.failed > 0 && t.by == by && t.refused == refused;
                if !same {
                    diag!("kairosd: remote {}: can't sign in, trying again later: {why}", self.r.name);
                }
                *t = Tries { failed: if same { t.failed + 1 } else { 1 }, refused, by, at: Some(Instant::now()) };
                None
            }
        }
    }

    /// Does `work` over the login, signing in first when there's none.
    fn with<T>(&self, login: &mut Login, mut work: impl FnMut(&mut Link) -> io::Result<T>) -> Option<T> {
        if login.at.is_some_and(|at| at.elapsed() < link::pause(login.failed, false)) {
            return None;
        }
        // One from before the computer slept is dead without knowing it, so work it fails is done again over a new one.
        let mut old = login.link.is_some();
        loop {
            let mut l = login.link.take().or_else(|| self.open())?;
            match work(&mut l) {
                Ok(got) => {
                    *login = Login { link: Some(l), failed: 0, at: None };
                    return Some(got);
                }
                Err(_) if std::mem::take(&mut old) => {}
                Err(e) => {
                    if login.failed == 0 {
                        diag!("kairosd: remote {}: {e}", self.r.name);
                    }
                    *login = Login { link: None, failed: login.failed + 1, at: Some(Instant::now()) };
                    return None;
                }
            }
        }
    }

    /// Compares clocks by the time the machine gave in its answer to something asked at `asked`.
    fn clock(&self, theirs: f64, asked: Instant) {
        let took = asked.elapsed();
        if took < Duration::from_secs(1) {
            let ahead = theirs - (now() - took.as_secs_f64() / 2.0);
            self.ahead.store(if ahead.abs() < 2.0 { 0 } else { (ahead * 1000.0) as i64 }, Ordering::Relaxed);
        }
    }

    /// None when the machine doesn't answer.
    fn ask(&self, s: &Session, way: Vec<String>) -> Option<Shown> {
        {
            let mut u = lock(&self.used);
            (u.at, u.by) = (Some(Instant::now()), SignIn { way, agent: s.agent.clone() });
        }
        let lines = self.with(&mut lock(&self.look), |l| {
            let asked = Instant::now();
            let mut lines = l.run(s.probe().as_bytes(), QUIET, link::lines)?;
            self.clock(clock_of(&mut lines)?, asked);
            Ok(lines)
        })?;
        Some(self.shows(&lines))
    }

    /// What `PROBE` printed. A folder is left out until the copy has its repo's config, if it has one: named after the
    /// folder until then, the project would be another one.
    fn shows(&self, lines: &[String]) -> Shown {
        let mut u = lock(&self.used);
        if u.folders.len() > MAX_FOLDERS {
            u.folders.clear();
        }
        u.folders.extend(lines.iter().filter_map(|l| l.split('\t').nth(4)).filter(|c| c.starts_with('/')).map(String::from));
        drop(u);
        let mut shown = Shown::parse(&self.r, lines);
        let looked = lock(&self.looked);
        for p in shown.procs.values_mut() {
            p.cwd.take_if(|c| c.starts_with(&self.r.mount) && !repo_known(&self.r.mount, &looked, c));
        }
        shown
    }
}

/// Whether the copy at `mount` has the config of the repo `folder` is in, or has looked for one there and in the folders
/// around it.
fn repo_known(mount: &Path, looked: &[PathBuf], folder: &Path) -> bool {
    folder.ancestors().take_while(|a| *a != mount).any(|a| a.join(".git").exists()) || looked.iter().any(|l| l.starts_with(folder))
}

/// Whether the project at `root` is known by its right name, which on a machine takes a look at its repo.
pub fn named(root: &Path) -> bool {
    let Some(mount) = remote::home_of(root) else { return true };
    machines().iter().find(|m| m.r.mount == mount).is_some_and(|m| repo_known(&mount, &lock(&m.looked), root))
}

/// Every script's first line is "T<tab>" and the machine's time.
fn clock_of(lines: &mut Vec<String>) -> io::Result<f64> {
    let first = if lines.is_empty() { None } else { Some(lines.remove(0)) };
    first.and_then(|l| l.strip_prefix("T\t")?.parse().ok()).ok_or_else(|| io::ErrorKind::InvalidData.into())
}

impl Session {
    fn probe(&self) -> String {
        format!("set -- {}\n{PROBE}", self.select.arg())
    }
}

/// What the process is connected to, when it's ssh or mosh-client. None while nothing is set up.
pub fn session<P: Procs + ?Sized>(p: &P, pid: u32) -> Option<Session> {
    let on = setup().on;
    let watched = on == Some(true) || machines().iter().any(|m| !m.r.skip);
    if on.is_some() && !watched {
        return None;
    }
    let name = p.name(pid);
    if name != "ssh" && name != "mosh-client" {
        return None;
    }
    let mut s = connected_to(&name, &p.cmdline(pid), || p.cwd(pid), || p.local_port(pid))?;
    if !watched {
        if s.works_there {
            uses_ssh();
        }
        return None;
    }
    s.agent = p.agent_socket(pid);
    Some(s)
}

fn connected_to(name: &str, args: &[String], cwd: impl Fn() -> Option<PathBuf>, port: impl FnOnce() -> Option<u16>) -> Option<Session> {
    match name {
        "ssh" => {
            let (dest, works_there) = ssh_dest(args.get(1..)?, cwd)?;
            Some(Session { dest, select: port().map_or(Select::Typed, Select::Tcp), works_there, agent: None })
        }
        // mosh starts mosh-client as `mosh-client "-# <mosh's arguments> |" IP PORT`.
        "mosh-client" => match args {
            [_, hash, _, udp] => Some(Session { dest: mosh_host(hash)?, select: Select::Udp(udp.parse().ok()?), works_there: true, agent: None }),
            _ => None,
        },
        _ => None,
    }
}

/// Which of ssh's arguments say where it goes and how to sign in there, the host last, and whether the person works in
/// it. None for one that only passes a connection on (-W, for a ProxyJump).
fn ssh_dest(args: &[String], cwd: impl Fn() -> Option<PathBuf>) -> Option<(Vec<String>, bool)> {
    const TAKE_VALUE: &str = "BDEFIJLOPQRSWbceilmopw";
    const KEEP: &str = "BFIJPbcilmop46Kk";
    let (mut dest, mut host, mut command, mut tty, mut none) = (Vec::new(), None, false, false, false);
    let mut args = args.iter();
    'args: while let Some(a) = args.next() {
        let Some(flags) = a.strip_prefix('-').filter(|f| !f.is_empty()) else {
            if host.is_some() {
                command = true;
                break;
            }
            host = Some(a.clone());
            continue;
        };
        for (i, c) in flags.char_indices() {
            if TAKE_VALUE.contains(c) {
                let rest = &flags[i + c.len_utf8()..];
                let value = if rest.is_empty() { args.next()?.as_str() } else { rest };
                if c == 'W' {
                    return None;
                }
                if KEEP.contains(c) {
                    // Kairos's own login runs in another folder.
                    let file = matches!(c, 'F' | 'i') && !value.starts_with('~') && Path::new(value).is_relative() && value != "none";
                    let value = if file { cwd().map(|d| d.join(value).to_string_lossy().into_owned()) } else { None }.unwrap_or(value.into());
                    dest.extend([format!("-{c}"), value]);
                }
                continue 'args;
            }
            match c {
                't' => tty = true,
                'T' | 'N' | 'f' | 's' | 'G' | 'V' => none = true,
                _ if KEEP.contains(c) => dest.push(format!("-{c}")),
                _ => {}
            }
        }
    }
    dest.push(host?);
    Some((dest, !none && (tty || !command)))
}

/// The host mosh was given, from the arguments it passes mosh-client.
fn mosh_host(hash: &str) -> Option<Vec<String>> {
    const TAKES_VALUE: &[&str] = &["-p", "--port", "--ssh", "--server", "--client", "--predict", "--family", "--bind-server", "--experimental-remote-ip"];
    let words: Vec<&str> = hash.strip_prefix("-# ")?.strip_suffix(" |")?.split_whitespace().collect();
    let mut i = 0;
    while let Some(w) = words.get(i) {
        if *w == "--" {
            return words.get(i + 1).map(|h| vec![h.to_string()]);
        }
        if w.starts_with('-') {
            i += if TAKES_VALUE.contains(w) { 2 } else { 1 };
            continue;
        }
        return Some(vec![w.to_string()]);
    }
    None
}

static KNOWN: Mutex<Vec<(Vec<String>, Endpoint, Instant)>> = Mutex::new(Vec::new());

fn known(args: &[String]) -> Option<Endpoint> {
    let mut known = lock(&KNOWN);
    known.retain(|(.., at)| at.elapsed() < CONFIG_FOR);
    known.iter().find(|(a, ..)| a == args).map(|(_, e, _)| e.clone())
}

fn endpoint(args: &[String]) -> Option<Endpoint> {
    if let Some(e) = known(args) {
        return Some(e);
    }
    let e = remote::endpoint(args)?;
    lock(&KNOWN).push((args.to_vec(), e.clone(), Instant::now()));
    Some(e)
}

/// The machine ssh goes to with `dest`, and its way there. ssh's config says where a host name goes, so both are asked
/// for theirs.
fn find(dest: &[String]) -> Option<(&'static Machine, Vec<String>)> {
    let to = endpoint(dest)?;
    machines().into_iter().find_map(|m| Some((m, m.way(&to)?)))
}

/// Whether it's known without asking ssh that `dest` is no machine here, like every `git push` after the first.
fn elsewhere(dest: &[String]) -> bool {
    let all = machines();
    all.is_empty() || known(dest).is_some_and(|to| all.iter().all(|m| m.r.skip || m.ways().iter().all(|w| known(w).is_some_and(|e| e != to))))
}

// Runs on the machine with $1: tcp:PORT, udp:PORT or typed. Finds the login: a process that an sshd or mosh-server (which
// some packages run as mosh-server.real) started, for tcp an ssh login whose SSH_CONNECTION has that client port, for udp
// the one under the mosh-server on that port, and otherwise (or when none matches) any. Logins that share one connection
// all have its port, so of several it's the one whose terminal was read last. When the login shows a multiplexer, tmux
// says which pane its client shows. The others (and a tmux with a socket of its own) don't, so it's the pane whose
// terminal was read last. Prints the machine's time and the processes shown, top first.
const PROBE: &str = r#"
printf 'T\t%s\n' "$(date +%s.%N)"
A=$1 M= R=
T=$(ps -e -o pid=,ppid=,comm=)
started_by() { printf '%s\n' "$T" | awk -v by="$1" '{c[$1]=$3; p[$1]=$2} END{for (i in p) if (c[p[i]] ~ "^(" by ")") print i, p[i]}'; }
under() { printf '%s\n' "$T" | awk -v r="$1" '{k[$2]=k[$2]" "$1} END{q=r; o=r; while(q!=""){n=split(q,a," "); q=""; for(i=1;i<=n;i++){m=split(k[a[i]],c," "); for(j=1;j<=m;j++){o=o" "c[j]; q=q" "c[j]}}} print o}'; }
newest() {
  B=0 R=
  for l; do
    t=$(readlink /proc/$l/fd/0)
    case $t in /dev/pts/*) ;; *) continue;; esac
    a=$(stat -c %X "$t") || continue
    [ "$a" -gt "$B" ] && { B=$a; R=$l; }
  done
}
case $A in
tcp:*)
  for l in $(started_by sshd | cut -d' ' -f1); do
    tr '\0' '\n' </proc/$l/environ | grep -q "^SSH_CONNECTION=[^ ]* ${A#tcp:} " && M="$M $l"
  done;;
udp:*)
  P=$(printf ':%04X' "${A#udp:}")
  I=$(cat /proc/net/udp /proc/net/udp6 | awk -v p="$P" 'substr($2, length($2) - 4) == p {print $10}')
  for x in $(started_by mosh-server | tr ' ' :); do
    for i in $I; do
      ls -l /proc/${x#*:}/fd | grep -q "socket:\[$i\]" && M="$M ${x%:*}"
    done
  done;;
esac
case $M in
' '*' '*) newest $M;;
'') newest $(started_by 'sshd|mosh-server' | cut -d' ' -f1);;
*) R=${M# };;
esac
[ -n "$R" ] || exit 0
S=$(under "$R") R=
X=$(printf '%s\n' "$T" | awk -v s=" $S " 'index(s, " " $1 " ") && $3 ~ /^(tmux|screen|zellij)/ {print $1}')
if [ -n "$X" ]; then
  for c in $(tmux list-clients -F '#{client_pid}:#{pane_pid}'); do
    case " $S " in *" ${c%:*} "*) R=${c#*:}; break;; esac
  done
  [ -n "$R" ] || newest $(started_by 'tmux|screen|zellij' | cut -d' ' -f1)
  [ -z "$R" ] || S=$(under "$R")
fi
for p in $S; do
  set -- $(sed 's/.*) //' /proc/$p/stat) || continue
  [ -n "$2" ] || continue
  printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$p" "$2" "$(cat /proc/$p/comm)" "$(readlink /proc/$p/exe)" "$(readlink /proc/$p/cwd)" "$(tr '\0\n\t' '\037  ' </proc/$p/cmdline)"
done
"#;

/// The processes a remote session shows, with folders inside the home turned into folders in the copy here.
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
    /// What `PROBE` printed: nothing when it found no login.
    fn parse(r: &Remote, lines: &[String]) -> Shown {
        let mut s = Shown::default();
        for l in lines {
            let f: Vec<&str> = l.split('\t').collect();
            let [pid, ppid, comm, exe, cwd, args] = f[..] else { continue };
            let (Ok(pid), Ok(ppid)) = (pid.parse::<u32>(), ppid.parse::<u32>()) else { continue };
            let there = |p: &str| (!p.is_empty()).then(|| r.local(p)).flatten();
            s.tree.insert(pid, if s.procs.is_empty() { ROOT } else { ppid });
            let args = args.split('\x1f').filter(|a| !a.is_empty()).map(String::from).collect();
            let exe = there(exe).or_else(|| (!exe.is_empty()).then(|| PathBuf::from(exe)));
            s.procs.insert(pid, Proc { comm: comm.to_string(), exe, cwd: there(cwd), args });
        }
        s
    }
}

impl Procs for Shown {
    const TITLE_HINTS: bool = false;

    fn tree(&self) -> &Tree {
        &self.tree
    }

    fn name(&self, pid: u32) -> String {
        let p = self.procs.get(&pid);
        p.and_then(|p| p.exe.as_deref()?.file_name().map(|n| normalize(&n.to_string_lossy()))).unwrap_or_default()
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

    // ssh from the machine to a third one is that machine's business.
    fn session(&self, _pid: u32) -> Option<Session> {
        None
    }

    // The machine's OpenCode has a database of its own.
    fn tui_folder(&self, _tui: u32) -> Option<PathBuf> {
        None
    }
}

struct Asked {
    at: Option<Instant>,
    looked: Instant,
    heard: Option<Instant>,
    got: Answer,
    asking: bool,
}

static ASKED: Mutex<Vec<(Session, Asked)>> = Mutex::new(Vec::new());

/// What the session shows, as last heard. The machine is asked on a thread of its own, so neither a slow machine nor
/// ssh's reading of its config holds up the focus tracker.
pub fn shown(s: &Session) -> Answer {
    let mut asked = lock(&ASKED);
    asked.retain(|(_, a)| a.asking || a.looked.elapsed() < FORGET);
    let i = asked.iter().position(|(k, _)| k == s).unwrap_or_else(|| {
        let got = if elsewhere(&s.dest) { Answer::Elsewhere } else { Answer::Waiting };
        asked.push((s.clone(), Asked { at: None, looked: Instant::now(), heard: None, got, asking: false }));
        asked.len() - 1
    });
    let a = &mut asked[i].1;
    a.looked = Instant::now();
    let searched = s.works_there && setup().on == Some(true);
    if searched && matches!(a.got, Answer::Elsewhere) {
        search::start(s);
    }
    let wait = if matches!(a.got, Answer::Elsewhere) { ELSEWHERE } else { FRESH };
    if !a.asking && a.at.is_none_or(|t| t.elapsed() >= wait) {
        a.asking = true;
        let s = s.clone();
        thread::spawn(move || {
            let machine = find(&s.dest).filter(|(m, _)| !m.r.skip);
            let got = machine.map_or(Answer::Elsewhere, |(m, way)| m.ask(&s, way).map_or(Answer::Waiting, Answer::Shows));
            let search = searched && matches!(got, Answer::Elsewhere);
            if let Some((_, a)) = lock(&ASKED).iter_mut().find(|(k, _)| *k == s) {
                (a.at, a.asking) = (Some(Instant::now()), false);
                if !matches!(got, Answer::Waiting) {
                    a.heard = a.at;
                }
                if a.heard.is_none_or(|t| t.elapsed() >= HOLD) || !matches!(got, Answer::Waiting) {
                    a.got = got;
                }
            }
            if search {
                search::start(&s);
            }
        });
    }
    a.got.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::classify::classify_terminal_for_test;
    use kairos_core::event::Class;

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(String::from).collect()
    }

    fn oracle() -> Remote {
        Remote { home: "/home/opc".into(), mount: PathBuf::from("/m/box"), ..Remote::default() }
    }

    // What PROBE prints for a tmux pane running Claude Code in a repo under home.
    const PANE: &str = "2887779\t65879\tbash\t/usr/bin/bash\t/home/opc/app\tbash\n\
                        2887800\t2887779\tclaude\t/home/opc/.local/share/claude/versions/2.1.353\t/home/opc/app\tclaude\x1f--resume\n";

    #[test]
    fn the_answer_hangs_under_the_window_with_folders_in_the_mount() {
        let s = Shown::parse(&oracle(), &lines(PANE));
        assert_eq!(s.tree.descendants(ROOT), vec![(2887779, 1), (2887800, 2)]);
        assert_eq!(s.comm(2887800), "claude");
        assert_eq!(s.name(2887800), "2.1.353", "the name comes from the executable, as on Linux");
        assert_eq!(s.cwd(2887800), Some(PathBuf::from("/m/box/app")));
        assert_eq!(s.cmdline(2887800), vec!["claude", "--resume"]);
        assert_eq!(s.exe(2887779), Some(PathBuf::from("/usr/bin/bash")), "outside home stays as it is");
        assert!(Shown::parse(&oracle(), &[]).tree.descendants(ROOT).is_empty(), "no session with that link");
    }

    #[test]
    fn a_pane_running_claude_is_an_agent_terminal_and_a_bare_shell_is_not() {
        let s = Shown::parse(&oracle(), &lines(PANE));
        assert_eq!(classify_terminal_for_test(&s, ROOT).0, Class::AgentTerminal);
        let shell = Shown::parse(&oracle(), &lines("5\t4\tbash\t/usr/bin/bash\t/srv\tbash\n"));
        assert_eq!(classify_terminal_for_test(&shell, ROOT).0, Class::Other);
    }

    #[test]
    fn copies_of_machines_no_longer_tracked_are_deleted() {
        let copies = std::env::temp_dir().join(format!("kairos-copies-{}", std::process::id()));
        let m = |name: &str, skip| Remote { name: name.into(), mount: copies.join(name), skip, ..Remote::default() };
        for name in ["box", "work", "old"] {
            fs::create_dir_all(copies.join(name).join(".claude")).unwrap();
        }
        let left = || ["box", "work", "old"].map(|n| copies.join(n).exists());
        let all = Remotes { on: true, machines: vec![m("box", false), m("work", true)] };
        drop_copies(&all, &copies);
        assert_eq!(left(), [true, false, false]);
        drop_copies(&all.turned(false), &copies);
        assert_eq!(left(), [false; 3]);
        drop_copies(&Remotes::default(), &copies.join("none"));
        fs::remove_dir_all(copies).unwrap();
    }

    #[test]
    fn a_window_shows_no_folder_until_its_repo_was_looked_for() {
        let mount = std::env::temp_dir().join(format!("kairos-shows-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&mount);
        let m = Machine::new(Remote { mount: mount.clone(), ..oracle() }, 0.0, Login::default());
        let folder = || m.shows(&lines(PANE)).cwd(2887800);
        assert_eq!(folder(), None);
        assert_eq!(classify_terminal_for_test(&m.shows(&lines(PANE)), ROOT), (Class::AgentTerminal, None));
        assert!(lock(&m.used).folders.contains("/home/opc/app"), "the copy looks there next");
        *lock(&m.looked) = vec![mount.join("app")];
        assert_eq!(folder(), Some(mount.join("app")), "it's no repo");
        lock(&m.looked).clear();
        std::fs::create_dir_all(mount.join("app/.git")).unwrap();
        assert_eq!(folder(), Some(mount.join("app")), "its config came before kairosd started");
        assert!(repo_known(&mount, &[mount.join("a/b")], &mount.join("a")), "the folders around one are looked at too");
        assert!(!repo_known(&mount, &[mount.join("a")], &mount.join("a/b")));
        std::fs::remove_dir_all(mount).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_machine_is_found_by_every_way_the_person_reached_it() {
        let args = |line: &str| line.split_whitespace().map(String::from).collect::<Vec<_>>();
        let m = Machine::new(Remote { ssh: args("ada@box.invalid"), also: vec![args("-p 2222 ada@192.0.2.5")], ..oracle() }, 0.0, Login::default());
        let way = |line: &str| m.way(&endpoint(&args(line)).unwrap()).map(|w| w.join(" "));
        assert_eq!(way("-l ada box.invalid").as_deref(), Some("ada@box.invalid"));
        assert_eq!(way("-l ada 192.0.2.5 -p 2222").as_deref(), Some("-p 2222 ada@192.0.2.5"));
        assert_eq!(way("ada@box.lan"), None);
        lock(&m.also).push(args("ada@box.lan"));
        assert_eq!(way("ada@box.lan").as_deref(), Some("ada@box.lan"));
    }

    #[test]
    fn a_server_is_added_for_an_agent_whose_logs_are_copied() {
        let runs = |text: &str| crate::classify::runs_copied_agent(&Shown::parse(&oracle(), &lines(text)));
        assert!(runs(PANE));
        assert!(runs("5\t4\tbash\t/usr/bin/bash\t/srv\tbash\n6\t5\tMainThread\t/usr/bin/node\t/srv\tnode\x1f/usr/lib/node_modules/@openai/codex/bin/codex.js\n"));
        assert!(!runs("5\t4\tbash\t/usr/bin/bash\t/home/opc/claude\tbash\n"), "a folder's name says nothing");
        assert!(!runs("5\t4\tpi\t/usr/bin/pi\t/srv\tpi\n"));
        assert!(!runs(""));
    }

    /// A terminal window (1) running an ssh for each answer.
    struct Window(Tree, Vec<Answer>);

    impl Window {
        fn new(answers: Vec<Answer>) -> Window {
            let mut tree = Tree::default();
            (0..answers.len() as u32).for_each(|i| tree.insert(i + 2, 1));
            Window(tree, answers)
        }
    }

    impl Procs for Window {
        const TITLE_HINTS: bool = false;
        fn tree(&self) -> &Tree {
            &self.0
        }
        fn name(&self, pid: u32) -> String {
            if pid == 1 { "xterm" } else { "ssh" }.into()
        }
        fn comm(&self, pid: u32) -> String {
            self.name(pid)
        }
        fn exe(&self, _: u32) -> Option<PathBuf> {
            None
        }
        fn cwd(&self, _: u32) -> Option<PathBuf> {
            Some(remote::mount("no-such-box").join("projects/here"))
        }
        fn cmdline(&self, _: u32) -> Vec<String> {
            Vec::new()
        }
        fn session(&self, pid: u32) -> Option<Session> {
            Some(Session { dest: vec![pid.to_string()], select: Select::Typed, works_there: true, agent: None })
        }
        fn remote(&self, s: &Session) -> Answer {
            self.1[s.dest[0].parse::<usize>().unwrap() - 2].clone()
        }
    }

    #[test]
    fn a_window_is_classed_by_what_its_ssh_shows() {
        let shows = |text: &str| Answer::Shows(Shown::parse(&oracle(), &lines(text)));
        let class = |answers: Vec<Answer>| classify_terminal_for_test(&Window::new(answers), 1).0;
        assert_eq!(class(vec![shows(PANE)]), Class::AgentTerminal);
        assert_eq!(class(vec![shows("")]), Class::Other, "the login ended");
        assert_eq!(class(vec![Answer::Waiting]), Class::Other);
        assert_eq!(class(vec![Answer::Elsewhere]), Class::Testing, "a machine that wasn't added is a program like any other");
        assert_eq!(class(vec![Answer::Elsewhere, Answer::Waiting, shows(PANE)]), Class::AgentTerminal, "in another tab");
    }

    #[test]
    fn mosh_client_names_the_host_mosh_was_given() {
        assert_eq!(mosh_host("-# oracle |"), Some(vec!["oracle".into()]));
        assert_eq!(mosh_host("-# --ssh=ssh -p 2222 -p 60001 ada@box --no-init |"), Some(vec!["ada@box".into()]));
        assert_eq!(mosh_host("-# --predict always -- box tmux a |"), Some(vec!["box".into()]));
        assert_eq!(mosh_host("oracle"), None);
    }

    #[test]
    fn only_ssh_and_mosh_client_show_a_session() {
        let to = |name: &str, args: &[&str], port| {
            let s = connected_to(name, &args.iter().map(|a| a.to_string()).collect::<Vec<_>>(), || None, || port)?;
            Some((s.dest.join(" "), s.select))
        };
        assert_eq!(to("bash", &["bash"], Some(22)), None);
        assert_eq!(to("mosh-client", &["mosh-client", "x"], None), None);
        assert_eq!(to("ssh", &["ssh", "-t", "box"], Some(50122)), Some(("box".into(), Select::Tcp(50122))));
        assert_eq!(to("ssh", &["ssh", "box"], None), Some(("box".into(), Select::Typed)), "through a shared connection");
        assert_eq!(to("ssh", &["ssh", "-W", "[box]:22", "jump"], Some(50122)), None);
        assert_eq!(to("mosh-client", &["mosh-client", "-# box |", "10.0.0.2", "60001"], None), Some(("box".into(), Select::Udp(60001))));
    }

    #[test]
    fn a_login_of_kairos_goes_the_way_the_persons_own_does() {
        let at = |line: &str| {
            let args: Vec<String> = line.split_whitespace().map(String::from).collect();
            ssh_dest(&args, || Some(PathBuf::from(if cfg!(windows) { r"C:\keys" } else { "/keys" }))).map(|(d, works)| (d.join(" "), works))
        };
        let works = |line: &str, dest: &str| assert_eq!(at(line), Some((dest.into(), true)), "{line}");
        let runs = |line: &str, dest: &str| assert_eq!(at(line), Some((dest.into(), false)), "{line}");
        let key = Path::new(if cfg!(windows) { r"C:\keys" } else { "/keys" }).join("aws.pem").display().to_string();
        works("box", "box");
        works("-i aws.pem ubuntu@1.2.3.4", &format!("-i {key} ubuntu@1.2.3.4"));
        works("-iaws.pem ubuntu@1.2.3.4", &format!("-i {key} ubuntu@1.2.3.4"));
        works("-i ~/k box", "-i ~/k box");
        works("box -p 2222 -l ada", "-p 2222 -l ada box");
        works("-AXC4tp2222 -L 8080:localhost:80 -o ServerAliveInterval=5 -J jump box tmux a", "-4 -p 2222 -o ServerAliveInterval=5 -J jump box");
        works("-S /tmp/ctl -- ssh://ada@box:22", "ssh://ada@box:22");
        runs("-o SendEnv=GIT_PROTOCOL git@github.com git-receive-pack 'o/app.git'", "-o SendEnv=GIT_PROTOCOL git@github.com");
        runs("box uptime -t", "box");
        runs("-NL 8080:localhost:80 box", "box");
        runs("-T git@github.com", "git@github.com");
        assert_eq!(at("-V"), None);
        assert_eq!(at("-p"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_probe_gives_the_machines_time_and_nothing_for_a_port_no_login_has() {
        let mut l = Link::open(std::process::Command::new("sh")).unwrap();
        let mut got = l.run(format!("set -- udp:1\n{PROBE}").as_bytes(), QUIET, link::lines).unwrap();
        assert!((clock_of(&mut got).unwrap() - crate::now()).abs() < 5.0);
        let by_port = PROBE.replace("'') newest", "'') : ");
        let mut got = l.run(format!("set -- udp:1\n{by_port}").as_bytes(), QUIET, link::lines).unwrap();
        clock_of(&mut got).unwrap();
        assert!(got.is_empty(), "{got:?}");
    }
}
