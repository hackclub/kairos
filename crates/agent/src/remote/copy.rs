//! The copy of each machine's agent logs, kept in its `mount` for the log readers. A copy and not a network mount: one
//! that stops answering hangs whatever reads it, and macOS puts up a dialog.
//!
//! A pass asks the machine what changed since the last one, by the machine's own clock, then fetches what the copy lacks.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use kairos_core::project::MARKERS;
use kairos_core::remote::{Remote, KILO, OPENCODE};
use kairos_core::sources::wsl::{Gate, Wsl};
use kairos_core::sources::{antigravity, claude, codex, opencode, Source};

use super::link::{lines, Link};
use super::{clock_of, lock, machines, Login, Machine};

// How often the copy is brought up to date while a window here shows the machine, and for how long after.
const EVERY: Duration = Duration::from_secs(3);
const IN_FRONT: Duration = Duration::from_secs(60);
const EVERY_LATER: Duration = Duration::from_secs(30);
const LATER: Duration = Duration::from_secs(15 * 60);
const QUIET: Duration = Duration::from_secs(60);
const FIND_REPOS: Duration = Duration::from_secs(60);
// A log not written for this long is dropped from the copy, which goes on from its end when it's written again.
const KEEP: Duration = Duration::from_secs(3 * 86400);
const PRUNE_EVERY: Duration = Duration::from_secs(3600);
/// No settings file is this large.
const LARGEST_SMALL: u64 = 1 << 20;
// How much of a database one pass fetches, so a large one doesn't hold up the logs.
const FETCH: u64 = 16 << 20;
const DB_BLOCK: u64 = 256 << 10;
const WAL_BLOCK: u64 = 64 << 10;
// A database nobody used lately isn't fetched until it's used.
const DB_USED: f64 = 2.0 * 86400.0;

const HISTORIES: [&str; 2] = [".claude/history.jsonl", ".gemini/antigravity-cli/history.jsonl"];

// Runs on the machine after `N=` (what find needs to skip files the last pass saw) and `FIND=` (whether to look for repos
// all over the home), with the folders its windows show as input. Prints the machine's time, then a line for each file:
// "L size path" for a log, "E path" for one that only has to be there, "S size time path" for a database, and
// "W size version path to" for a small one that goes to another place in the copy: a repo's config goes where a plain
// repo has it, also for a worktree.
const LIST: &str = r#"
cd && H=$(pwd -P) && cd "$H" || exit 1
printf 'T\t%s\n' "$(date +%s.%N)"
repo() {
  g=$1/.git
  if [ -f "$g" ]; then
    read -r x g <"$g"
    case $g in /*) ;; *) g=$1/$g;; esac
    if [ -f "$g/commondir" ]; then
      read -r c <"$g/commondir"
      case $c in /*) g=$c;; *) g=$g/$c;; esac
    fi
  fi
  [ -f "$g/config" ] && printf 'W\t%s\t%s\t%s\n' "$(stat -c '%s	%Y' "$g/config")" "$g/config" "${1#"$H"/}/.git/config"
}
A=.gemini/antigravity
find .claude/projects .codex/sessions -type f -name '*.jsonl' $N -printf 'L\t%s\t%p\n'
find .claude/history.jsonl $A-cli/history.jsonl -type f $N -printf 'L\t%s\t%p\n'
find $A/brain $A-cli/brain $A-ide/brain -mindepth 4 -maxdepth 4 -type f -path '*/.system_generated/logs/transcript.jsonl' $N -printf 'L\t%s\t%p\n'
find $A/brain $A-cli/brain $A-ide/brain -mindepth 4 -maxdepth 4 -type f -path '*/.system_generated/subagents/*' $N -printf 'E\t%p\n'
for f in $DBS; do find "$f" "$f-wal" -type f -printf 'S\t%s\t%T@\t%p\n'; done
f=$A-cli/cache/last_conversations.json
[ -f $f ] && printf 'W\t%s\t%s\t%s\n' "$(stat -c '%s	%Y' $f)" $f $f
f=$A-cli/cli.log
if [ -f $f ]; then
  s=$(stat -L -c %s $f)
  [ "$s" -gt 4096 ] && s=4096
  printf 'W\t%s\t%s\t%s\t%s\n' "$s" "$(readlink $f)" $f $f
fi
if [ -n "$FIND" ]; then
  timeout 20 find . -maxdepth 5 \( -name node_modules -o -name '.?*' ! -name .git \) -prune -o -name .git -prune ! -path ./.git -print |
  while IFS= read -r g; do
    g=${g%/.git}
    repo "$H/${g#./}"
  done
fi
while IFS= read -r d; do
  case $d in "$H"/*) ;; *) continue;; esac
  while [ "$d" != "$H" ]; do
    if [ -e "$d/.git" ]; then
      repo "$d"
      break
    fi
    for m in $MARKERS; do
      [ -e "$d/$m" ] && printf 'E\t%s\n' "${d#"$H"/}/$m"
    done
    d=${d%/*}
  done
done <<'KAIROS_FOLDERS'
"#;

/// Bytes of a file on the machine.
#[derive(Clone, Debug, PartialEq)]
struct Range {
    path: String,
    from: u64,
    count: u64,
}

/// A file's size and time, as the machine prints them.
type Stat = (u64, String);

fn bad() -> io::Error {
    ErrorKind::InvalidData.into()
}

/// The file here for `rel`, a path in the home. Nothing may lead out of the copy, read the way this device reads paths.
fn inside(root: &Path, rel: &str) -> Option<PathBuf> {
    let named = !cfg!(windows) || !rel.contains(['\\', ':', '*', '?', '"', '<', '>', '|']);
    let plain = !rel.is_empty() && Path::new(rel).components().all(|c| matches!(c, Component::Normal(_)));
    (named && plain).then(|| Path::new(rel).components().fold(root.to_path_buf(), |p, c| p.join(c)))
}

fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(suffix);
    p.into()
}

/// Writes `path` whole through a file beside it, so a reader never sees half of it.
fn replace(path: &Path, from: &mut dyn Read) -> io::Result<()> {
    let part = beside(path, ".part");
    io::copy(from, &mut File::create(&part)?)?;
    fs::rename(part, path)
}

fn writable(path: &Path) -> io::Result<File> {
    File::options().create(true).write(true).truncate(false).open(path)
}

fn size(path: &Path) -> u64 {
    fs::metadata(path).map_or(0, |m| m.len())
}

fn quoted(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Fetches `ranges`, handing the bytes of each to `each`, and gives what `after` then prints. A file can get shorter
/// after it was listed: zeros stand in for what it lost.
fn fetch(link: &mut Link, ranges: &[Range], after: &str, mut each: impl FnMut(usize, &mut dyn Read) -> io::Result<()>) -> io::Result<Vec<String>> {
    let mut script = String::from("cd || exit 1\nf() { { tail -c +$(($1 + 1)) \"$3\"; head -c $2 /dev/zero; } | head -c $2; }\n");
    for r in ranges {
        script += &format!("f {} {} {}\n", r.from, r.count, quoted(&r.path));
    }
    script += after;
    link.run(script.as_bytes(), QUIET, |out| {
        for (i, r) in ranges.iter().enumerate() {
            let mut bytes = Read::take(&mut *out, r.count);
            each(i, &mut bytes)?;
            if bytes.limit() > 0 {
                return Err(ErrorKind::UnexpectedEof.into());
            }
        }
        lines(out)
    })
}

/// POSIX cksum: what `cksum` prints first.
fn cksum(data: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        std::array::from_fn(|i| (0..8).fold((i as u32) << 24, |c, _| if c & 0x8000_0000 != 0 { (c << 1) ^ 0x04C1_1DB7 } else { c << 1 }))
    });
    let step = |c: u32, b: u8| (c << 8) ^ table[((c >> 24) as u8 ^ b) as usize];
    let mut crc = data.iter().fold(0, |c, &b| step(c, b));
    let mut len = data.len();
    while len > 0 {
        crc = step(crc, len as u8);
        len >>= 8;
    }
    !crc
}

/// A file that is written in place, so it's compared and fetched in blocks.
struct Blocks {
    rel: String,
    path: PathBuf,
    block: u64,
    /// The checksum and size of each block here, once read.
    here: Option<Vec<(u32, u64)>>,
}

impl Blocks {
    fn new(root: &Path, rel: String, block: u64) -> Blocks {
        Blocks { path: root.join(&rel), rel, block, here: None }
    }

    fn here(&mut self) -> io::Result<&mut Vec<(u32, u64)>> {
        if self.here.is_none() {
            let mut sums = Vec::new();
            if let Ok(mut f) = File::open(&self.path) {
                loop {
                    let mut b = Vec::new();
                    if (&mut f).take(self.block).read_to_end(&mut b)? == 0 {
                        break;
                    }
                    sums.push((cksum(&b), b.len() as u64));
                }
            }
            self.here = Some(sums);
        }
        self.here.as_mut().ok_or_else(bad)
    }

    /// What prints the machine's checksums, for `differ`.
    fn sums(&self) -> String {
        format!("SHELL=/bin/sh split -b {} --filter=cksum {}\n", self.block, quoted(&self.rel))
    }

    /// The parts that aren't the same here, and the file's size there.
    fn differ(&mut self, sums: &[String]) -> io::Result<(VecDeque<Range>, u64)> {
        let there = sums.iter().map(|l| {
            let (sum, len) = l.trim().split_once(' ')?;
            Some((sum.parse().ok()?, len.parse().ok()?))
        });
        let there = there.collect::<Option<Vec<(u32, u64)>>>().ok_or_else(bad)?;
        let (rel, block) = (self.rel.clone(), self.block);
        let here = self.here()?;
        let mut out: VecDeque<Range> = VecDeque::new();
        for (i, t) in there.iter().enumerate().filter(|(i, t)| here.get(*i) != Some(t)) {
            let from = i as u64 * block;
            match out.back_mut() {
                Some(r) if r.from + r.count == from && r.count + t.1 <= FETCH => r.count += t.1,
                _ => out.push_back(Range { path: rel.clone(), from, count: t.1 }),
            }
        }
        Ok((out, there.iter().map(|t| t.1).sum()))
    }

    fn write(&mut self, r: &Range, bytes: &mut dyn Read) -> io::Result<()> {
        let mut f = writable(&self.path)?;
        f.seek(SeekFrom::Start(r.from))?;
        let mut at = r.from;
        while at < r.from + r.count {
            let mut b = Vec::new();
            if Read::take(&mut *bytes, self.block).read_to_end(&mut b)? == 0 {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            let i = (at / self.block) as usize;
            let here = self.here.get_or_insert_with(Vec::new);
            here.resize(here.len().max(i + 1), (0, 0));
            // Unknown until it's written, in case that fails.
            here[i] = (0, 0);
            f.write_all(&b)?;
            here[i] = (cksum(&b), b.len() as u64);
            at += b.len() as u64;
        }
        Ok(())
    }

    fn end_at(&mut self, size: u64) -> io::Result<()> {
        writable(&self.path)?.set_len(size)?;
        let blocks = size.div_ceil(self.block) as usize;
        self.here()?.truncate(blocks);
        Ok(())
    }
}

/// An SQLite database (OpenCode's and Kilo's). It changes in place, and SQLite first writes changes to the `-wal` beside
/// it, then moves them into the database now and then and starts the `-wal` over. The two only fit together when neither
/// happened while they were fetched.
struct Db {
    main: Blocks,
    wal: Blocks,
    gate: Gate,
    /// What the database was there when the whole of it was fetched.
    whole: Option<Stat>,
    /// What is still to fetch of it, its size, and what it was when it was compared.
    left: Option<(VecDeque<Range>, u64, Stat)>,
    done: Option<(Stat, Option<Stat>)>,
    /// Comparing reads all of it there, so a large one is compared less often.
    rest: Option<Instant>,
}

impl Db {
    fn new(root: &Path, rel: &str) -> Db {
        Db {
            main: Blocks::new(root, rel.into(), DB_BLOCK),
            wal: Blocks::new(root, format!("{rel}-wal"), WAL_BLOCK),
            gate: Gate::new(&root.join(rel)),
            whole: None,
            left: None,
            done: None,
            rest: None,
        }
    }

    /// Prints what tells whether the two files still fit: the database's size and time, and the start of the `-wal`,
    /// which changes when that is started over.
    fn fit(&self) -> String {
        let (main, wal) = (quoted(&self.main.rel), quoted(&self.wal.rel));
        format!("find {main} -printf '%s %T@\\n'\nhead -c 32 {wal} | cksum\n")
    }

    /// Says whether there's more to fetch right away.
    fn update(&mut self, link: &mut Link, now: f64, stats: &HashMap<String, Stat>) -> io::Result<bool> {
        let Some(main) = stats.get(&self.main.rel) else { return Ok(false) };
        let wal = stats.get(&self.wal.rel);
        if self.done.as_ref().is_some_and(|(m, w)| m == main && w.as_ref() == wal) {
            return Ok(false);
        }
        let time = |s: &Stat| s.1.parse::<f64>().unwrap_or(0.0);
        let used = wal.map_or(0.0, time).max(time(main));
        if !self.main.path.exists() && used < now - DB_USED {
            return Ok(false);
        }
        if self.whole.as_ref() != Some(main) {
            // It may be in the middle of taking in the `-wal`.
            if time(main) > now - 1.0 {
                return Ok(false);
            }
            if self.left.as_ref().is_none_or(|(.., of)| of != main) {
                if self.rest.is_some_and(|t| Instant::now() < t) {
                    return Ok(false);
                }
                let asked = Instant::now();
                let sums = link.run(format!("cd || exit 1\n{}", self.main.sums()).as_bytes(), QUIET, lines)?;
                let (ranges, size) = self.main.differ(&sums)?;
                self.left = Some((ranges, size, main.clone()));
                self.rest = Some(Instant::now() + asked.elapsed() * 10);
            }
            let Some((left, size, _)) = &mut self.left else { return Ok(false) };
            let (size, mut part) = (*size, Vec::<Range>::new());
            while part.iter().map(|r| r.count).sum::<u64>() < FETCH {
                let Some(r) = left.pop_front() else { break };
                part.push(r);
            }
            let more = !left.is_empty();
            self.start()?;
            let got = fetch(link, &part, "", |i, bytes| self.main.write(&part[i], bytes));
            if got.is_err() {
                self.left = None;
            }
            got?;
            if more {
                return Ok(true);
            }
            self.main.end_at(size)?;
            self.left = None;
            self.whole = Some(main.clone());
        }
        let ask = format!("cd || exit 1\n{}{}", self.fit(), if wal.is_some() { self.wal.sums() } else { String::new() });
        let mut before = link.run(ask.as_bytes(), QUIET, lines)?;
        if before.len() < 2 {
            return Err(bad());
        }
        let sums = before.split_off(2);
        let (ranges, size) = self.wal.differ(&sums)?;
        self.start()?;
        let ranges = Vec::from(ranges);
        let after = fetch(link, &ranges, &self.fit(), |i, bytes| self.wal.write(&ranges[i], bytes))?;
        if before != after || before[0] != format!("{} {}", main.0, main.1) {
            return Ok(false);
        }
        if wal.is_some() {
            self.wal.end_at(size)?;
        } else {
            self.wal.here = None;
            gone(&self.wal.path)?;
        }
        gone(&beside(&self.main.path, "-shm"))?;
        self.gate.open()?;
        self.done = Some((main.clone(), wal.cloned()));
        Ok(false)
    }

    #[cfg(all(test, target_os = "linux"))]
    fn gate_is_shut(&self) -> bool {
        beside(&self.main.path, ".partial").exists()
    }

    fn start(&self) -> io::Result<()> {
        fs::create_dir_all(self.main.path.parent().ok_or_else(bad)?)?;
        self.gate.shut()
    }
}

fn gone(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

struct Copy {
    root: PathBuf,
    /// The machine's time when the last whole pass began. What changed before it is here.
    since: Option<u64>,
    /// How much of a log's start isn't here: what it held when the machine was added, which this device never counts, or
    /// what was dropped since.
    skipped: HashMap<String, u64>,
    small: HashMap<String, (u64, String)>,
    dbs: Vec<Db>,
    found_repos: Option<Instant>,
    pruned: Option<Instant>,
}

impl Copy {
    fn new(r: &Remote) -> Copy {
        let read = |name: &str| fs::read_to_string(r.mount.join(name)).ok();
        Copy {
            root: r.mount.clone(),
            since: read(SINCE).and_then(|t| t.trim().parse().ok()),
            skipped: read(SKIPPED).and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default(),
            small: HashMap::new(),
            dbs: [OPENCODE, KILO].iter().map(|rel| Db::new(&r.mount, rel)).collect(),
            found_repos: None,
            pruned: None,
        }
    }

    /// Brings the copy up to date, and says whether there's more to fetch right away. `clock` gets the machine's time and
    /// when it was asked.
    fn pass(&mut self, link: &mut Link, folders: &[String], clock: impl Fn(f64, Instant)) -> io::Result<bool> {
        fs::create_dir_all(&self.root)?;
        if self.pruned.is_none_or(|t| t.elapsed() >= PRUNE_EVERY) {
            self.prune()?;
            self.pruned = Some(Instant::now());
        }
        let find = self.found_repos.is_none_or(|t| t.elapsed() >= FIND_REPOS);
        let mut script = match self.since {
            Some(t) => format!("N='-newermt @{}'\n", t.saturating_sub(1)),
            None => "N=\n".into(),
        };
        script += &format!("FIND={}\nDBS='{OPENCODE} {KILO}'\nMARKERS='{}'{LIST}", if find { "1" } else { "" }, MARKERS.join(" "));
        folders.iter().filter(|f| !f.contains('\n')).for_each(|f| script += &format!("{f}\n"));
        script += "KAIROS_FOLDERS\n";
        let asked = Instant::now();
        let mut list = link.run(script.as_bytes(), QUIET, lines)?;
        let now = clock_of(&mut list)?;
        clock(now, asked);
        if find {
            self.found_repos = Some(asked);
        }

        let (mut small, mut logs, mut stats) = (Vec::new(), Vec::new(), HashMap::new());
        for l in &list {
            match l.split('\t').collect::<Vec<_>>()[..] {
                ["L", size, rel] => logs.push((rel, size.parse::<u64>().map_err(|_| bad())?)),
                ["E", rel] => {
                    if let Some(p) = inside(&self.root, rel).filter(|p| !p.exists()) {
                        fs::create_dir_all(p.parent().ok_or_else(bad)?)?;
                        File::create(p)?;
                    }
                }
                ["S", size, time, rel] => _ = stats.insert(rel.to_string(), (size.parse().map_err(|_| bad())?, time.to_string())),
                ["W", size, version, from, to] => small.push((from, to, (size.parse().map_err(|_| bad())?, version.to_string()))),
                _ => {}
            }
        }
        // Before the logs, which are filed under the projects these name.
        self.fetch_small(link, small)?;
        self.fetch_logs(link, logs)?;
        self.copied_at(now)?;

        let mut more = false;
        for db in &mut self.dbs {
            more |= db.update(link, now, &stats)?;
        }
        Ok(more)
    }

    fn fetch_small(&mut self, link: &mut Link, mut files: Vec<(&str, &str, (u64, String))>) -> io::Result<()> {
        files.sort();
        files.dedup_by(|a, b| a.1 == b.1);
        files.retain(|(_, to, is)| is.0 <= LARGEST_SMALL && self.small.get(*to) != Some(is) && inside(&self.root, to).is_some());
        let ranges: Vec<_> = files.iter().map(|(from, _, is)| Range { path: from.to_string(), from: 0, count: is.0 }).collect();
        if ranges.is_empty() {
            return Ok(());
        }
        fetch(link, &ranges, "", |i, bytes| {
            let (_, to, is) = &files[i];
            let path = inside(&self.root, to).ok_or_else(bad)?;
            fs::create_dir_all(path.parent().ok_or_else(bad)?)?;
            replace(&path, bytes)?;
            self.small.insert(to.to_string(), is.clone());
            Ok(())
        })?;
        Ok(())
    }

    fn fetch_logs(&mut self, link: &mut Link, logs: Vec<(&str, u64)>) -> io::Result<()> {
        if self.since.is_none() {
            return self.skip(logs);
        }
        let (mut ranges, mut paths) = (Vec::new(), Vec::new());
        for (rel, size_there) in logs {
            let Some(path) = inside(&self.root, rel) else { continue };
            let mut from = self.skipped.get(rel).copied().unwrap_or(0) + size(&path);
            if from > size_there {
                // Written anew there.
                from = 0;
                if self.skipped.remove(rel).is_some() {
                    self.save_skipped()?;
                }
            }
            if from < size_there {
                ranges.push(Range { path: rel.to_string(), from, count: size_there - from });
                paths.push(path);
            }
        }
        if ranges.is_empty() {
            return Ok(());
        }
        fetch(link, &ranges, "", |i, bytes| {
            fs::create_dir_all(paths[i].parent().ok_or_else(bad)?)?;
            if ranges[i].from == 0 && size(&paths[i]) > 0 {
                return replace(&paths[i], bytes);
            }
            io::copy(bytes, &mut File::options().create(true).append(true).open(&paths[i])?).map(|_| ())
        })?;
        Ok(())
    }

    /// What the logs hold when the machine is added was written before this device counted it.
    fn skip(&mut self, logs: Vec<(&str, u64)>) -> io::Result<()> {
        for (rel, size) in logs {
            self.skipped.insert(rel.to_string(), size);
            // Antigravity's prompts are looked up in its history once there is one.
            if let Some(p) = inside(&self.root, rel).filter(|_| HISTORIES.contains(&rel)) {
                fs::create_dir_all(p.parent().ok_or_else(bad)?)?;
                File::create(p)?;
            }
        }
        self.save_skipped()
    }

    fn copied_at(&mut self, now: f64) -> io::Result<()> {
        fs::write(self.root.join(SINCE), (now as u64).to_string())?;
        self.since = Some(now as u64);
        Ok(())
    }

    fn save_skipped(&self) -> io::Result<()> {
        replace(&self.root.join(SKIPPED), &mut &*serde_json::to_vec(&self.skipped)?)
    }

    /// Drops logs that weren't written for `KEEP`.
    fn prune(&mut self) -> io::Result<()> {
        let mut old = Vec::new();
        for e in walkdir::WalkDir::new(&self.root).into_iter().flatten() {
            let Ok(meta) = e.metadata() else { continue };
            let quiet = meta.modified().is_ok_and(|t| t.elapsed().is_ok_and(|t| t > KEEP));
            let rel = e.path().strip_prefix(&self.root).unwrap_or(e.path());
            let rel = rel.iter().map(|c| c.to_string_lossy()).collect::<Vec<_>>().join("/");
            if quiet && meta.is_file() && rel.ends_with(".jsonl") && !HISTORIES.contains(&rel.as_str()) {
                *self.skipped.entry(rel).or_default() += meta.len();
                old.push(e.into_path());
            }
        }
        if old.is_empty() {
            return Ok(());
        }
        // Dropped first, a log would come back whole should this stop here.
        self.save_skipped()?;
        old.iter().try_for_each(|p| gone(p))
    }
}

const SINCE: &str = ".kairos-copied";
const SKIPPED: &str = ".kairos-skipped";

/// The logs on a machine that may be added later, as they were when it was first signed in to.
pub struct Before {
    now: f64,
    logs: Vec<(String, u64)>,
}

impl Before {
    pub fn read(link: &mut Link) -> io::Result<Before> {
        let script = format!("N= FIND= DBS= MARKERS={LIST}KAIROS_FOLDERS\n");
        let mut list = link.run(script.as_bytes(), QUIET, lines)?;
        let now = clock_of(&mut list)?;
        let logs = list.iter().filter_map(|l| {
            let (size, rel) = l.strip_prefix("L\t")?.split_once('\t')?;
            Some((rel.to_string(), size.parse().ok()?))
        });
        Ok(Before { now, logs: logs.collect() })
    }

    /// Starts the machine's copy, which then gets what was written since.
    pub fn begin(&self, r: &Remote) -> io::Result<()> {
        if r.mount.exists() {
            fs::remove_dir_all(&r.mount)?;
        }
        fs::create_dir_all(&r.mount)?;
        let mut copy = Copy::new(r);
        copy.skip(self.logs.iter().map(|(rel, size)| (rel.as_str(), *size)).collect())?;
        copy.copied_at(self.now)
    }
}

fn keep(m: &Machine, mut copy: Copy) {
    let mut login = Login::default();
    let mut last: Option<Instant> = None;
    loop {
        thread::sleep(Duration::from_secs(1));
        let (idle, folders) = {
            let u = lock(&m.used);
            (u.at.map(|t| t.elapsed()), u.folders.iter().cloned().collect::<Vec<_>>())
        };
        // The first pass only notes what the logs hold already, so it can't wait for the window.
        let every = match idle {
            _ if copy.since.is_none() => EVERY,
            Some(t) if t < IN_FRONT => EVERY,
            Some(t) if t < LATER => EVERY_LATER,
            _ => {
                login = Login::default();
                *lock(&m.look) = Login::default();
                continue;
            }
        };
        if last.is_some_and(|t| t.elapsed() < every) {
            continue;
        }
        let more = m.with(&mut login, |l| copy.pass(l, &folders, |now, asked| m.clock(now, asked)));
        if more.is_some() {
            *lock(&m.looked) = folders.iter().filter_map(|f| m.r.local(f)).collect();
        }
        last = (more != Some(true)).then(Instant::now);
    }
}

fn read(m: &Machine, copy: &Copy) -> Vec<Box<dyn Source>> {
    let mut out: Vec<Box<dyn Source>> = Vec::new();
    let _ = fs::create_dir_all(&m.r.mount);
    let at = |rel: &str| m.r.mount.join(rel);
    let mut add = |gate: Option<&Gate>, inner: Box<dyn Source>| {
        let mut s = Wsl::remote(&m.r, m.ahead.clone(), gate.cloned(), inner);
        // A database that comes later has what was written since then in it.
        if gate.is_some() {
            s.start_at(m.from);
        }
        out.push(Box::new(s));
    };
    add(None, Box::new(claude::Claude::on_remote(vec![at(".claude/projects")], m.r.clone())));
    add(None, Box::new(codex::Codex::without_t3(vec![at(".codex/sessions")])));
    let agy = ["antigravity", "antigravity-cli", "antigravity-ide"].iter().map(|d| at(".gemini").join(d)).collect();
    add(None, Box::new(antigravity::Antigravity::on_remote(agy, m.ahead.clone())));
    add(Some(&copy.dbs[0].gate), Box::new(opencode::OpenCode::new(at(OPENCODE))));
    add(Some(&copy.dbs[1].gate), Box::new(opencode::OpenCode::named("kilo_cli", "kilo", at(KILO))));
    out
}

fn start(m: &'static Machine, copy: Copy) {
    if let Err(e) = thread::Builder::new().name(format!("copy-{}", m.r.name)).spawn(move || keep(m, copy)) {
        crate::diag::diag!("kairosd: remote {}: {e}", m.r.name);
    }
}

/// Reads each machine's agent logs from its copy, which a thread keeps up to date.
pub fn readers() -> Vec<Box<dyn Source>> {
    machines().into_iter().filter(|m| !m.r.skip).flat_map(|m| {
        let copy = Copy::new(&m.r);
        let sources = read(m, &copy);
        start(m, copy);
        sources
    }).collect()
}

/// Machines added since kairosd started that nothing reads yet.
pub(super) static FOUND: Mutex<Vec<&'static Machine>> = Mutex::new(Vec::new());

/// `readers` for the ones in `FOUND`.
pub fn found() -> Vec<Box<dyn Source>> {
    std::mem::take(&mut *lock(&FOUND)).into_iter().flat_map(|m| {
        let copy = Copy::new(&m.r);
        let mut sources = read(m, &copy);
        // A reader takes what its first poll finds for old, so that comes before the copy gets anything.
        sources.iter_mut().for_each(|s| drop(s.poll()));
        start(m, copy);
        sources
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cksum_is_posix_cksum() {
        assert_eq!(cksum(b"hello"), 3287646509);
        assert_eq!(cksum(b""), 4294967295);
    }

    #[test]
    fn nothing_is_written_outside_the_copy() {
        let root = Path::new("/m/box");
        assert_eq!(inside(root, "a/b.jsonl"), Some(root.join("a").join("b.jsonl")));
        for rel in ["", "/x", "../x", "a/../../x", "a/.."] {
            assert_eq!(inside(root, rel), None, "{rel}");
        }
        #[cfg(windows)]
        for rel in [r"..\x", r"C:\x", "C:x", r"a\..\x"] {
            assert_eq!(inside(root, rel), None, "{rel}");
        }
    }

    // The scripts need GNU find and coreutils, as on the machines they run on.
    #[cfg(target_os = "linux")]
    mod linux {
        use std::process::Command;
        use std::sync::atomic::{AtomicI64, Ordering};
        use std::sync::Arc;
        use std::time::SystemTime;

        use super::*;

        const LOG: &str = ".claude/projects/p/s.jsonl";

        /// A home and the copy of it. Programs in `bin` stand in for the machine's own.
        struct Pair {
            base: PathBuf,
            home: PathBuf,
            copy: Copy,
        }

        impl Pair {
            fn new(name: &str) -> Pair {
                let base = std::env::temp_dir().join(format!("kairos-copy-{name}-{}", std::process::id()));
                let _ = fs::remove_dir_all(&base);
                let home = base.join("home");
                fs::create_dir_all(&home).unwrap();
                fs::create_dir_all(base.join("bin")).unwrap();
                let home = home.canonicalize().unwrap();
                let r = Remote { home: home.display().to_string(), mount: base.join("copy"), ..Remote::default() };
                Pair { copy: Copy::new(&r), home, base }
            }

            fn link(&self) -> Link {
                let mut cmd = Command::new("sh");
                cmd.args(["-c", "echo $$ >\"$HOME/../pid\"; exec sh"]).env("HOME", &self.home);
                cmd.env("PATH", format!("{}:{}", self.base.join("bin").display(), std::env::var("PATH").unwrap()));
                std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
                Link::open(cmd).unwrap()
            }

            fn pass_in(&mut self, folders: &[&str]) -> io::Result<bool> {
                let folders: Vec<_> = folders.iter().map(|f| self.home.join(f).display().to_string()).collect();
                let mut link = self.link();
                self.copy.found_repos = None;
                self.copy.pass(&mut link, &folders, |_, _| {})
            }

            fn pass(&mut self) {
                while self.pass_in(&[]).unwrap() {}
            }

            fn put(&self, rel: &str, text: impl AsRef<[u8]>) {
                let p = self.home.join(rel);
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(p, text).unwrap();
            }

            fn got(&self, rel: &str) -> Option<String> {
                fs::read(self.copy.root.join(rel)).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
            }

            fn program(&self, name: &str, script: &str) {
                use std::os::unix::fs::PermissionsExt;
                let p = self.base.join("bin").join(name);
                fs::write(&p, format!("#!/bin/sh\n{script}\n")).unwrap();
                fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
            }

            fn no_program(&self, name: &str) {
                fs::remove_file(self.base.join("bin").join(name)).unwrap();
            }
        }

        impl Drop for Pair {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.base);
            }
        }

        fn age(path: &Path, secs: u64) {
            File::options().write(true).open(path).unwrap().set_modified(SystemTime::now() - Duration::from_secs(secs)).unwrap();
        }

        #[test]
        fn what_a_log_held_before_is_left_there_and_the_rest_comes() {
            let mut p = Pair::new("logs");
            let agy = ".gemini/antigravity-cli/brain/c1/.system_generated/logs/transcript.jsonl";
            p.put(LOG, "old\n");
            p.put(HISTORIES[1], "old\n");
            p.pass();
            assert_eq!(p.got(LOG), None);
            assert_eq!(p.got(HISTORIES[1]).as_deref(), Some(""), "there, as it is on the machine");

            p.put(LOG, "old\nnew\n");
            p.put(".claude/projects/p/it's $(new).jsonl", "a\n");
            p.put(agy, "{}\n");
            p.put(&agy.replace("logs/transcript.jsonl", "subagents/c2.json"), "{\"secret\":1}");
            p.put(".claude/history.jsonl", "typed\n");
            p.pass();
            assert_eq!(p.got(LOG).as_deref(), Some("new\n"));
            assert_eq!(p.got(".claude/projects/p/it's $(new).jsonl").as_deref(), Some("a\n"));
            assert_eq!(p.got(agy).as_deref(), Some("{}\n"));
            assert_eq!(p.got(&agy.replace("logs/transcript.jsonl", "subagents/c2.json")).as_deref(), Some(""), "it only has to be there");
            assert_eq!(p.got(".claude/history.jsonl").as_deref(), Some("typed\n"));

            // kairosd started again.
            p.copy = Copy::new(&Remote { mount: p.copy.root.clone(), ..Remote::default() });
            p.put(LOG, "old\nnew\nnewer\n");
            p.pass();
            assert_eq!(p.got(LOG).as_deref(), Some("new\nnewer\n"));
            p.put(LOG, "anew\n");
            p.pass();
            assert_eq!(p.got(LOG).as_deref(), Some("anew\n"), "written over, it comes whole");
        }

        #[test]
        fn a_machine_added_later_gives_what_was_written_since_it_was_signed_in_to() {
            let mut p = Pair::new("later");
            p.put(LOG, "old\n");
            p.put(HISTORIES[1], "old\n");
            let before = Before::read(&mut p.link()).unwrap();
            assert!(!p.copy.root.exists(), "nothing is kept here yet");
            p.put(LOG, "old\nfirst prompt\n");
            p.put(".codex/sessions/2026/new.jsonl", "typed\n");
            let r = Remote { mount: p.copy.root.clone(), ..Remote::default() };
            p.put("../copy/.claude/projects/p/s.jsonl", "of a server removed before");
            before.begin(&r).unwrap();
            assert_eq!(p.got(HISTORIES[1]).as_deref(), Some(""));
            p.copy = Copy::new(&r);
            p.pass();
            assert_eq!(p.got(LOG).as_deref(), Some("first prompt\n"));
            assert_eq!(p.got(".codex/sessions/2026/new.jsonl").as_deref(), Some("typed\n"));
        }

        #[test]
        fn a_machine_whose_clock_is_behind_loses_no_prompt() {
            let mut p = Pair::new("clock");
            p.program("date", "echo $(($(/bin/date +%s) - 100)).5");
            p.pass();
            p.put(LOG, "first prompt\n");
            age(&p.home.join(LOG), 99);
            p.pass();
            assert_eq!(p.got(LOG).as_deref(), Some("first prompt\n"));
        }

        #[test]
        fn a_log_nobody_writes_is_dropped_and_goes_on_from_its_end() {
            let mut p = Pair::new("prune");
            p.pass();
            p.put(LOG, "one\n");
            p.put(HISTORIES[0], "typed\n");
            p.pass();
            age(&p.copy.root.join(LOG), 4 * 86400);
            age(&p.copy.root.join(HISTORIES[0]), 4 * 86400);
            p.copy.pruned = None;
            p.pass();
            assert_eq!((p.got(LOG), p.got(HISTORIES[0]).as_deref()), (None, Some("typed\n")));
            p.put(LOG, "one\ntwo\n");
            p.pass();
            assert_eq!(p.got(LOG).as_deref(), Some("two\n"));
        }

        #[test]
        fn repos_come_with_their_origin_wherever_they_are() {
            let mut p = Pair::new("repos");
            let config = "[remote \"origin\"]\n\turl = https://github.com/o/app\n";
            p.put(".git/config", "dotfiles");
            p.put("code/app/.git/config", config);
            p.put("code/app/.git/worktrees/fix/commondir", "../..\n");
            p.put("trees/fix/.git", format!("gitdir: {}\n", p.home.join("code/app/.git/worktrees/fix").display()));
            p.put("a/b/c/d/e/f/deep/.git/config", "deep");
            p.put("x/node_modules/y/.git/config", "no");
            p.put("game/Cargo.toml", "secret");
            p.pass();
            assert_eq!(p.got("code/app/.git/config").as_deref(), Some(config));
            assert_eq!(p.got("trees/fix/.git/config").as_deref(), Some(config), "a worktree's is its repo's");
            assert_eq!(p.got(".git/config"), None, "a home kept in git isn't a project");
            assert_eq!(p.got("x/node_modules/y/.git/config"), None);
            assert_eq!(p.got("a/b/c/d/e/f/deep/.git/config"), None);
            p.pass_in(&["a/b/c/d/e/f/deep/src", "game/src", "../elsewhere"]).unwrap();
            assert_eq!(p.got("a/b/c/d/e/f/deep/.git/config").as_deref(), Some("deep"), "the folder of a window is looked at however deep");
            assert_eq!(p.got("game/Cargo.toml").as_deref(), Some(""), "a project file only has to be there");
            p.put("code/app/.git/config", "renamed");
            p.pass();
            assert_eq!(p.got("code/app/.git/config").as_deref(), Some("renamed"));
        }

        #[test]
        fn a_copy_that_was_cut_off_goes_on_where_it_was() {
            let mut p = Pair::new("cut");
            p.pass();
            let long: String = (0..40_000).map(|i| format!("line {i}\n")).collect();
            p.put(LOG, "start\n");
            p.pass();
            p.put(LOG, format!("start\n{long}"));
            p.program("tail", "/usr/bin/tail \"$@\" | /usr/bin/head -c 200000; /bin/kill -s KILL -- -$(cat \"$HOME/../pid\")");
            assert!(p.pass_in(&[]).is_err());
            let some = p.got(LOG).unwrap();
            assert!(some.len() > 6 && some.len() < long.len() && format!("start\n{long}").starts_with(&some), "{}", some.len());
            p.no_program("tail");
            p.pass();
            assert_eq!(p.got(LOG).unwrap(), format!("start\n{long}"));
        }

        #[test]
        fn only_the_changed_blocks_of_a_large_database_come() {
            let mut p = Pair::new("blocks");
            p.program("head", "echo \"$@\" >>\"$HOME/../heads\"; exec /usr/bin/head \"$@\"");
            let mut bytes: Vec<u8> = (0..FETCH as usize * 5 / 2).map(|i| (i % 251) as u8 ^ (i >> 16) as u8).collect();
            p.put(OPENCODE, &bytes);
            age(&p.home.join(OPENCODE), 10);
            assert!(p.pass_in(&[]).unwrap(), "there's more to fetch");
            assert!(p.copy.dbs[0].gate_is_shut());
            p.pass();
            assert!(!p.copy.dbs[0].gate_is_shut());
            assert!(fs::read(p.copy.root.join(OPENCODE)).unwrap() == bytes);

            fs::write(p.base.join("heads"), "").unwrap();
            bytes[DB_BLOCK as usize + 7] ^= 1;
            bytes.truncate(DB_BLOCK as usize * 9 + 10);
            p.put(OPENCODE, &bytes);
            age(&p.home.join(OPENCODE), 5);
            p.copy.dbs[0].rest = None;
            p.pass();
            assert!(fs::read(p.copy.root.join(OPENCODE)).unwrap() == bytes);
            let heads = fs::read_to_string(p.base.join("heads")).unwrap();
            let fetched: Vec<_> = heads.lines().filter(|l| !l.contains("/dev/zero") && *l != format!("-c 32 {OPENCODE}-wal")).collect();
            assert_eq!(fetched, ["-c 262144", "-c 10"], "one block and the new last one");
        }

        struct Rows(PathBuf);

        impl Source for Rows {
            fn name(&self) -> &'static str {
                "opencode"
            }
            fn poll(&mut self) -> Vec<kairos_core::sources::Found> {
                use rusqlite::{Connection, OpenFlags};
                let Ok(c) = Connection::open_with_flags(&self.0, OpenFlags::SQLITE_OPEN_READ_ONLY) else { return Vec::new() };
                assert_eq!(c.query_row("pragma integrity_check", [], |r| r.get::<_, String>(0)).unwrap(), "ok");
                let n: i64 = c.query_row("select count(*) from m", [], |r| r.get(0)).unwrap();
                vec![kairos_core::sources::Found { ts: n as f64, cwd: None, kind: kairos_core::event::Kind::Idle {} }]
            }
            fn state(&self) -> serde_json::Value {
                serde_json::Value::Null
            }
            fn restore(&mut self, _: &serde_json::Value) {}
        }

        #[test]
        fn a_database_and_its_log_always_fit_together() {
            let mut p = Pair::new("sqlite");
            let r = Remote { home: p.home.display().to_string(), mount: p.copy.root.clone(), ..Remote::default() };
            fs::create_dir_all(&r.mount).unwrap();
            let mut reader = Wsl::remote(&r, Arc::new(AtomicI64::new(0)), Some(p.copy.dbs[0].gate.clone()), Box::new(Rows(p.copy.root.join(OPENCODE))));
            let mut rows = || reader.poll().first().map(|f| f.ts as i64);
            let db = p.home.join(OPENCODE);
            fs::create_dir_all(db.parent().unwrap()).unwrap();
            let open = || {
                let c = rusqlite::Connection::open(&db).unwrap();
                c.execute_batch("pragma journal_mode=wal; pragma wal_autocheckpoint=0; create table if not exists m(x);").unwrap();
                c
            };
            let add = |c: &rusqlite::Connection, n: i64| (0..n).for_each(|i| _ = c.execute("insert into m values (?1 || hex(randomblob(400)))", [i]).unwrap());
            let settle = |p: &mut Pair| {
                thread::sleep(Duration::from_millis(1100));
                p.copy.dbs[0].rest = None;
                p.pass();
            };
            let w = open();
            add(&w, 300);
            settle(&mut p);
            assert_eq!(rows(), Some(300), "rows still only in the log");
            add(&w, 5);
            p.pass();
            assert_eq!(rows(), Some(305));

            // Taken into the database, and the log started over with fewer rows.
            w.execute_batch("pragma wal_checkpoint(restart); delete from m where rowid > 100;").unwrap();
            p.pass();
            assert_eq!(rows(), Some(305), "the last good copy while the database may still be written");
            settle(&mut p);
            assert_eq!(rows(), Some(100));

            // The last to close it takes the log away.
            drop(w);
            assert!(!p.home.join(format!("{OPENCODE}-wal")).exists());
            settle(&mut p);
            assert!(!p.copy.root.join(format!("{OPENCODE}-wal")).exists(), "an old log would be read over the newer database");
            assert_eq!(rows(), Some(100));

            // Cut off halfway.
            let w = open();
            add(&w, 1000);
            w.execute_batch("pragma wal_checkpoint(truncate);").unwrap();
            thread::sleep(Duration::from_millis(1100));
            p.copy.dbs[0].rest = None;
            p.program("tail", "/usr/bin/tail \"$@\" | /usr/bin/head -c 100000; /bin/kill -s KILL -- -$(cat \"$HOME/../pid\")");
            assert!(p.pass_in(&[]).is_err());
            assert_eq!(rows(), None, "not read until it's whole again");
            p.no_program("tail");
            settle(&mut p);
            assert_eq!(rows(), Some(1100));

            // While it's written to all along, every copy that can be read is a whole one.
            let stop = Arc::new(AtomicI64::new(0));
            let writer = {
                let stop = stop.clone();
                thread::spawn(move || {
                    let mut n = 0;
                    while stop.load(Ordering::Relaxed) == 0 {
                        w.execute("insert into m values (hex(randomblob(2000)))", []).unwrap();
                        n += 1;
                        if n % 300 == 0 {
                            w.execute_batch("pragma wal_checkpoint(restart);").unwrap();
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    n
                })
            };
            let mut seen = vec![1100];
            for _ in 0..40 {
                p.copy.dbs[0].rest = None;
                p.pass_in(&[]).unwrap();
                seen.extend(rows());
            }
            stop.store(1, Ordering::Relaxed);
            let all = 1100 + writer.join().unwrap();
            settle(&mut p);
            assert_eq!(rows(), Some(all));
            assert!(seen.windows(2).all(|n| n[0] <= n[1]), "{seen:?}");
            assert!(seen.iter().any(|&n| n > 1100), "read while it's written: {seen:?}");
        }
    }
}
