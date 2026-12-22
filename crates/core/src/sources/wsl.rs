//! Agents run inside WSL keep their logs in the distro's own home, which Windows reaches at `\\wsl$\<distro>`. What they
//! write names Linux paths, so before a project is looked up each one becomes the Windows path to the same folder.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use serde_json::Value;

use super::{Found, Health, Source};
use crate::event::Kind;
use crate::remote::Remote;

/// `\\wsl$` and not `\\wsl.localhost`: a path under it only works while the distro runs, the other can start the distro.
pub fn distro_root(distro: &str) -> PathBuf {
    PathBuf::from(format!(r"\\wsl$\{distro}"))
}

/// The Windows path for the absolute Linux path `linux` in the distro at `root`. A drive WSL mounts at /mnt/<letter> is
/// that drive itself.
pub fn windows_path(root: &Path, linux: &str) -> Option<PathBuf> {
    let parts: Vec<&str> = linux.strip_prefix('/')?.split('/').filter(|p| !p.is_empty()).collect();
    if let ["mnt", letter, rest @ ..] = parts.as_slice() {
        if letter.len() == 1 && letter.as_bytes()[0].is_ascii_alphabetic() {
            return Some(PathBuf::from(format!(r"{}:\{}", letter.to_ascii_uppercase(), rest.join(r"\"))));
        }
    }
    let root = root.to_string_lossy();
    Some(PathBuf::from(std::iter::once(root.trim_end_matches('\\')).chain(parts).collect::<Vec<_>>().join(r"\")))
}

/// A reader of one home inside one distro, or of the copy of a machine's home kept here (see `remote`). Its findings
/// carry paths here, so they file under the same projects as the agent's own work here would.
pub struct Wsl {
    name: &'static str,
    root: PathBuf,
    copy: Option<Copy>,
    inner: Box<dyn Source>,
}

struct Copy {
    of: Remote,
    /// How many milliseconds the machine's clock is ahead of this one.
    ahead: Arc<AtomicI64>,
    gate: Option<Gate>,
}

/// Keeps a database in the copy from being read while it is written.
#[derive(Clone)]
pub struct Gate {
    reading: Arc<Mutex<()>>,
    // On disk, as kairosd can stop halfway through writing the database.
    shut: PathBuf,
}

impl Gate {
    pub fn new(db: &Path) -> Gate {
        Gate { reading: Arc::default(), shut: with_suffix(db, ".partial") }
    }

    pub fn shut(&self) -> std::io::Result<()> {
        let _read = self.reading.lock().unwrap_or_else(PoisonError::into_inner);
        fs::File::create(&self.shut).map(|_| ())
    }

    pub fn open(&self) -> std::io::Result<()> {
        if self.shut.exists() { fs::remove_file(&self.shut) } else { Ok(()) }
    }

    fn enter(&self) -> Option<MutexGuard<'_, ()>> {
        let reading = self.reading.lock().unwrap_or_else(PoisonError::into_inner);
        (!self.shut.exists()).then_some(reading)
    }
}

impl Wsl {
    /// `home` is the Linux home the reader's folders are in, for the name its progress is saved under.
    pub fn new(distro: &str, home: &str, inner: Box<dyn Source>) -> Wsl {
        let name: &'static str = Box::leak(format!("{}@wsl:{distro}:{home}", inner.name()).into_boxed_str());
        Wsl { name, root: distro_root(distro), copy: None, inner }
    }

    /// `gate` is for a reader of a database.
    pub fn remote(r: &Remote, ahead: Arc<AtomicI64>, gate: Option<Gate>, inner: Box<dyn Source>) -> Wsl {
        let name: &'static str = Box::leak(format!("{}@ssh:{}", inner.name(), r.name).into_boxed_str());
        Wsl { name, root: r.mount.clone(), copy: Some(Copy { of: r.clone(), ahead, gate }), inner }
    }

    fn map(&self, mut f: Found) -> Found {
        let linux = |p: &str| match &self.copy {
            Some(c) => c.of.local(p),
            None => p.starts_with('/').then(|| windows_path(&self.root, p)).flatten(),
        };
        // What was focused when a prompt was sent is noted by this device's clock.
        let ahead = self.copy.as_ref().map_or(0.0, |c| c.ahead.load(Ordering::Relaxed) as f64 / 1000.0);
        f.ts -= ahead;
        if let Kind::Prompt { sent: Some(t), .. } | Kind::Answered { asked: t, .. } = &mut f.kind {
            *t -= ahead;
        }
        if let Some(cwd) = f.cwd.as_ref().and_then(|c| c.to_str()).and_then(linux) {
            f.cwd = Some(cwd);
        }
        if let Kind::AgentEdit { path, .. } = &mut f.kind {
            if let Some(p) = linux(path) {
                *path = p.to_string_lossy().into_owned();
            }
        }
        f
    }
}

impl Source for Wsl {
    fn name(&self) -> &'static str {
        self.name
    }

    fn harness(&self) -> &'static str {
        self.inner.harness()
    }

    fn harness_of(&self, found: &Found) -> &'static str {
        self.inner.harness_of(found)
    }

    fn poll(&mut self) -> Vec<Found> {
        // A distro that stopped since kairosd last checked shows no files, which a reader takes as every file deleted and
        // then reads a resumed session again from its start.
        if !self.root.is_dir() {
            return Vec::new();
        }
        let gate = self.copy.as_ref().and_then(|c| c.gate.clone());
        let reading = gate.as_ref().map(Gate::enter);
        if matches!(reading, Some(None)) {
            return Vec::new();
        }
        let found = self.inner.poll();
        found.into_iter().map(|f| self.map(f)).collect()
    }

    fn health(&mut self) -> Health {
        self.inner.health()
    }

    fn state(&self) -> Value {
        self.inner.state()
    }

    fn restore(&mut self, state: &Value) {
        self.inner.restore(state);
    }

    fn start_at(&mut self, t: f64) {
        self.inner.start_at(t);
    }
}

/// A database in write-ahead mode can't be read across `\\wsl$`: SQLite's log needs memory both sides share, which a
/// network folder doesn't have. So the reader reads a copy, made again whenever the database or its log changes.
pub struct Copied {
    from: PathBuf,
    to: PathBuf,
    copied: Option<Stamp>,
    settling: File,
    inner: Box<dyn Source>,
}

type File = Option<(u64, SystemTime)>;
type Stamp = [File; 2];

fn with_suffix(db: &Path, suffix: &str) -> PathBuf {
    let mut s = db.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// A log's header changes when SQLite starts it over or empties it, never when it only grows.
fn header(wal: &Path) -> Option<[u8; 32]> {
    let mut h = [0; 32];
    fs::File::open(wal).ok()?.read_exact(&mut h).ok()?;
    Some(h)
}

fn stamp(db: &Path) -> Option<Stamp> {
    let of = |p: &Path| fs::metadata(p).ok().and_then(|m| Some((m.len(), m.modified().ok()?)));
    let stamp = [of(db), of(&with_suffix(db, "-wal"))];
    stamp[0].is_some().then_some(stamp)
}

impl Copied {
    /// `inner` reads the database at `to`.
    pub fn new(from: PathBuf, to: PathBuf, inner: Box<dyn Source>) -> Copied {
        Copied { from, to, copied: None, settling: None, inner }
    }

    /// False while there is no copy yet. A copy made while a checkpoint wrote the database or the log started over is
    /// thrown away, and the last good one stays. A log that only grew while it was copied is fine: SQLite reads it up to
    /// its last whole commit.
    fn refresh(&mut self) -> bool {
        let Some(now) = stamp(&self.from) else { return self.copied.is_some() };
        if self.copied == Some(now) {
            return true;
        }
        let whole = self.copied.is_none_or(|c| c[0] != now[0]);
        // A checkpoint writes the database in place. Copying only once it sat still from one poll to the next keeps a copy
        // from catching one halfway, which the file's time alone can't show when a write lands in the same clock tick.
        if whole && std::mem::replace(&mut self.settling, now[0]) != now[0] {
            return self.copied.is_some();
        }
        let (wal_from, wal_to) = (with_suffix(&self.from, "-wal"), with_suffix(&self.to, "-wal"));
        let (db_tmp, wal_tmp) = (with_suffix(&self.to, ".part"), with_suffix(&wal_to, ".part"));
        let copy = || -> std::io::Result<()> {
            if let Some(dir) = self.to.parent() {
                fs::create_dir_all(dir)?;
            }
            if whole {
                fs::copy(&self.from, &db_tmp)?;
            }
            if now[1].is_some() {
                fs::copy(&wal_from, &wal_tmp)?;
            }
            Ok(())
        };
        let spoiled = || stamp(&self.from).map(|s| s[0]) != Some(now[0]) || (now[1].is_some() && header(&wal_from) != header(&wal_tmp));
        if copy().is_err() || spoiled() {
            let _ = fs::remove_file(&db_tmp);
            let _ = fs::remove_file(&wal_tmp);
            return self.copied.is_some();
        }
        let _ = fs::remove_file(with_suffix(&self.to, "-shm"));
        let placed = (!whole || fs::rename(&db_tmp, &self.to).is_ok())
            && if now[1].is_some() { fs::rename(&wal_tmp, &wal_to).is_ok() } else { fs::remove_file(&wal_to).is_ok() || !wal_to.exists() };
        self.copied = placed.then_some(now);
        placed
    }
}

impl Source for Copied {
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn harness(&self) -> &'static str {
        self.inner.harness()
    }

    fn harness_of(&self, found: &Found) -> &'static str {
        self.inner.harness_of(found)
    }

    fn poll(&mut self) -> Vec<Found> {
        if !self.refresh() {
            return Vec::new();
        }
        self.inner.poll()
    }

    fn health(&mut self) -> Health {
        self.inner.health()
    }

    fn state(&self) -> Value {
        self.inner.state()
    }

    fn restore(&mut self, state: &Value) {
        self.inner.restore(state);
    }

    fn start_at(&mut self, t: f64) {
        self.inner.start_at(t);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(p: &str) -> String {
        windows_path(&distro_root("Ubuntu"), p).unwrap().to_string_lossy().into_owned()
    }

    #[test]
    fn linux_paths_become_the_windows_path_to_the_same_folder() {
        assert_eq!(win("/home/ada/app"), r"\\wsl$\Ubuntu\home\ada\app");
        assert_eq!(win("/home/ada/app/"), r"\\wsl$\Ubuntu\home\ada\app");
        assert_eq!(win("/"), r"\\wsl$\Ubuntu");
        assert_eq!(win("/mnt/c/Users/ada/app"), r"C:\Users\ada\app");
        assert_eq!(win("/mnt/d"), r"D:\");
        assert_eq!(win("/mnt/wsl/shared"), r"\\wsl$\Ubuntu\mnt\wsl\shared");
        assert_eq!(windows_path(&distro_root("Ubuntu"), "app"), None);
    }

    struct One(Vec<Found>);

    impl Source for One {
        fn name(&self) -> &'static str {
            "claude_code"
        }
        fn harness(&self) -> &'static str {
            "claude-code"
        }
        fn poll(&mut self) -> Vec<Found> {
            std::mem::take(&mut self.0)
        }
        fn state(&self) -> Value {
            Value::Null
        }
        fn restore(&mut self, _: &Value) {}
    }

    #[test]
    fn findings_carry_windows_paths_and_keep_their_harness() {
        let edit = |path: &str| Kind::AgentEdit { session: "s".into(), path: path.into(), added: 1, removed: 0 };
        let found = vec![
            Found { ts: 1.0, cwd: Some(PathBuf::from("/home/ada/app")), kind: edit("/home/ada/app/src/a.rs") },
            Found { ts: 2.0, cwd: Some(PathBuf::from("/home/ada/app")), kind: edit("src/b.rs") },
        ];
        let w = Wsl::new("Ubuntu", "/home/ada", Box::new(One(found)));
        assert_eq!((w.name(), w.harness()), ("claude_code@wsl:Ubuntu:/home/ada", "claude-code"));

        let mut stopped = Wsl { root: PathBuf::from("/no/such/distro"), ..w };
        assert!(stopped.poll().is_empty(), "a stopped distro isn't read");
        let root = std::env::temp_dir();
        let win = |p: &str| windows_path(&root, p).unwrap();
        let mut w = Wsl { root: root.clone(), ..stopped };
        let got = w.poll();
        assert_eq!(got[0].cwd, Some(win("/home/ada/app")));
        assert_eq!(got[0].kind, edit(&win("/home/ada/app/src/a.rs").to_string_lossy()));
        assert_eq!(got[1].kind, edit("src/b.rs"), "a path from the session's folder is joined to its Windows path later");
    }

    #[test]
    fn a_copied_homes_findings_carry_paths_in_the_copy_and_this_devices_time() {
        let edit = |path: &str| Kind::AgentEdit { session: "s".into(), path: path.into(), added: 1, removed: 0 };
        let asked = |t: f64| Kind::Answered { session: "s".into(), asked: t, why: crate::event::Ask::Question, shown_words: 1, answer_words: 0 };
        let found = || {
            vec![
                Found { ts: 101.0, cwd: Some(PathBuf::from("/home/ada/app")), kind: edit("/home/ada/app/src/a.rs") },
                Found { ts: 102.0, cwd: Some(PathBuf::from("/srv/x")), kind: edit("src/b.rs") },
                Found { ts: 103.0, cwd: None, kind: asked(102.5) },
            ]
        };
        let mount = std::env::temp_dir().join(format!("kairos-remote-mount-{}", std::process::id()));
        let r = Remote { name: "box".into(), home: "/home/ada".into(), mount: mount.clone(), ..Remote::default() };
        fs::create_dir_all(&mount).unwrap();
        let gate = Gate::new(&mount.join("x.db"));
        let mut w = Wsl::remote(&r, Arc::new(AtomicI64::new(100_000)), Some(gate.clone()), Box::new(One(found())));
        assert_eq!(w.name(), "claude_code@ssh:box");
        gate.shut().unwrap();
        assert!(w.poll().is_empty(), "nothing is read while the database is written");
        gate.open().unwrap();
        let got = w.poll();
        assert_eq!((got[0].ts, got[2].ts, &got[2].kind), (1.0, 3.0, &asked(2.5)), "the machine's clock is 100 s ahead");
        assert_eq!(got[0].cwd, Some(mount.join("app")));
        assert_eq!(got[0].kind, edit(&mount.join("app").join("src").join("a.rs").to_string_lossy()));
        assert_eq!(got[1].cwd, Some(PathBuf::from("/srv/x")), "outside the home stays as it is, so it finds no project");
        let _ = fs::remove_dir_all(&mount);
    }

    struct Rows(PathBuf);

    impl Source for Rows {
        fn name(&self) -> &'static str {
            "opencode"
        }
        fn poll(&mut self) -> Vec<Found> {
            let Some(c) = crate::sources::opencode::open(&self.0) else { return Vec::new() };
            let n: i64 = c.query_row("select count(*) from m", [], |r| r.get(0)).unwrap();
            vec![Found { ts: n as f64, cwd: None, kind: Kind::Idle {} }]
        }
        fn state(&self) -> Value {
            Value::Null
        }
        fn restore(&mut self, _: &Value) {}
    }

    #[test]
    fn a_database_in_write_ahead_mode_is_read_from_a_copy_of_it_and_its_log() {
        let dir = std::env::temp_dir().join(format!("kairos-wsl-copy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (from, to) = (dir.join("opencode.db"), dir.join("copy").join("opencode.db"));
        let mut c = Copied::new(from.clone(), to.clone(), Box::new(Rows(to.clone())));
        assert!(c.poll().is_empty(), "no database yet");

        let w = rusqlite::Connection::open(&from).unwrap();
        w.execute_batch("pragma journal_mode=wal; pragma wal_autocheckpoint=0; create table m(x);").unwrap();
        let add = |n: i64| (0..n).for_each(|i| {
            w.execute("insert into m values (?1)", [i]).unwrap();
        });
        add(3);
        let rows = |c: &mut Copied| c.poll().first().map(|f| f.ts as i64);
        assert_eq!(rows(&mut c), None, "the first look only notes the database");
        assert_eq!(rows(&mut c), Some(3), "rows still only in the log");
        add(2);
        assert_eq!(rows(&mut c), Some(5), "a grown log is copied on its own");

        w.execute_batch("pragma wal_checkpoint(truncate);").unwrap();
        assert_eq!(rows(&mut c), Some(5), "the last copy is read while the database settles");
        add(1);
        assert_eq!(rows(&mut c), Some(6));
        drop(w);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_log_written_to_while_it_is_copied_is_still_read() {
        let dir = std::env::temp_dir().join(format!("kairos-wsl-busy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (from, to) = (dir.join("opencode.db"), dir.join("copy").join("opencode.db"));
        let w = rusqlite::Connection::open(&from).unwrap();
        w.execute_batch("pragma journal_mode=wal; pragma wal_autocheckpoint=0; create table m(x); insert into m values (0);").unwrap();
        let mut c = Copied::new(from.clone(), to.clone(), Box::new(Rows(to.clone())));
        let rows = |c: &mut Copied| c.poll().first().map(|f| f.ts as i64);
        rows(&mut c);
        assert_eq!(rows(&mut c), Some(1));

        const ALL: i64 = 3000;
        let writer = std::thread::spawn(move || {
            for i in 1..ALL {
                w.execute("insert into m values (?1)", [i]).unwrap();
            }
            w
        });
        let mut seen = vec![1];
        while !writer.is_finished() {
            seen.extend(rows(&mut c));
        }
        let w = writer.join().unwrap();
        seen.extend(rows(&mut c));
        assert!(seen.windows(2).all(|p| p[0] <= p[1]), "never goes back");
        assert_eq!(seen.last(), Some(&ALL));
        assert!(seen.iter().any(|&n| n > 1 && n < ALL), "copies are read while the agent writes, not only once it stops");
        drop(w);
        let _ = fs::remove_dir_all(&dir);
    }
}
