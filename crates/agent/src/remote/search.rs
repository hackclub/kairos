//! When it's on in settings: while a window here works on a machine that isn't in remotes.json, Kairos signs in to it the
//! way the person did and waits for the window to show an agent. Then the machine is added. One it can't sign in to or
//! can't read is left alone.

use std::io::{self, ErrorKind};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use kairos_core::remote::{self, Remote};

use super::copy::{Before, FOUND};
use super::link::{self, Link};
use super::{find, lock, machines, setup, Answer, Login, Machine, Session, Shown, ASKED, ELSEWHERE, FRESH, QUIET, STATUS};
use crate::classify::runs_copied_agent;
use crate::diag::diag;
use crate::{now, status, wsl};

// The focus tracker looks at a terminal in front every 3 seconds.
const IN_FRONT: Duration = Duration::from_secs(10);
// The login stays open this long after the window was last in front, as a copy's does.
const LATER: Duration = Duration::from_secs(15 * 60);
const DAY: Duration = Duration::from_secs(86400);

struct Search {
    dest: Vec<String>,
    going: bool,
    /// Sign-ins that failed in a row.
    failed: u32,
    /// Not again before this.
    next: Option<Instant>,
}

static SEARCHES: Mutex<Vec<Search>> = Mutex::new(Vec::new());

enum End {
    /// The machine was added, or no window shows it anymore.
    Done,
    /// It's in remotes.json already.
    Known,
    Lost(io::Error),
    CantSignIn(String),
    NotForKairos(String),
}

/// Called each time a window shows `s`, while its machine isn't in remotes.json.
pub fn start(s: &Session) {
    let mut all = lock(&SEARCHES);
    let i = all.iter().position(|x| x.dest == s.dest).unwrap_or_else(|| {
        all.push(Search { dest: s.dest.clone(), going: false, failed: 0, next: None });
        all.len() - 1
    });
    if all[i].going || all[i].next.is_some_and(|t| Instant::now() < t) {
        return;
    }
    all[i].going = true;
    let s = s.clone();
    thread::spawn(move || {
        let end = search(&s);
        let mut all = lock(&SEARCHES);
        let Some(x) = all.iter_mut().find(|x| x.dest == s.dest) else { return };
        x.going = false;
        x.failed = if matches!(end, End::CantSignIn(_)) { x.failed + 1 } else { 0 };
        let wait = after(&end, x.failed);
        x.next = Some(Instant::now() + wait);
        drop(all);
        let host = s.dest.last().cloned().unwrap_or_default();
        match end {
            End::CantSignIn(why) | End::NotForKairos(why) => {
                diag!("kairosd: remote {host}: left alone for {} min: {why}", wait.as_secs() / 60);
                left_alone(host, Some(why));
            }
            End::Lost(e) => diag!("kairosd: remote {host}: {e}"),
            End::Done | End::Known => left_alone(host, None),
        }
    });
}

fn left_alone(host: String, why: Option<String>) {
    let Some(status) = STATUS.get() else { return };
    status::set(status, |s| match why {
        Some(why) => _ = s.left_alone.insert(host, why),
        None => _ = s.left_alone.remove(&host),
    });
}

fn after(end: &End, failed: u32) -> Duration {
    match end {
        End::Done => Duration::ZERO,
        End::Known | End::Lost(_) => ELSEWHERE,
        // The person can still be typing the passphrase that lets their ssh-agent sign Kairos in too. Servers lock an
        // address out after a few refusals, and a key that wants a touch would ask for one each time.
        End::CantSignIn(why) if link::refused(why) || *why == io::Error::from(ErrorKind::TimedOut).to_string() => {
            if failed < 2 { ELSEWHERE } else { DAY }
        }
        End::CantSignIn(_) => link::pause(failed, true),
        End::NotForKairos(_) => DAY,
    }
}

fn search(s: &Session) -> End {
    if find(&s.dest).is_some() {
        return End::Known;
    }
    let mut link = match Link::open(remote::login(&s.dest, s.agent.as_deref())) {
        Ok(l) => l,
        Err(why) => return End::CantSignIn(why),
    };
    left_alone(s.dest.last().cloned().unwrap_or_default(), None);
    match wait_for_agent(s, &mut link) {
        Ok(Ok(Some(found))) => match add(found, link) {
            Ok(()) => End::Done,
            Err(e) => End::Lost(io::Error::other(e.to_string())),
        },
        Ok(Ok(None)) => End::Done,
        Ok(Err(why)) => End::NotForKairos(why),
        Err(e) => End::Lost(e),
    }
}

struct Found {
    r: Remote,
    before: Before,
    from: f64,
    /// The window that shows an agent, and what was asked about it.
    shown: Session,
    lines: Vec<String>,
}

/// None when no window has shown the machine for a while. The inner error is why Kairos can't work with it.
fn wait_for_agent(s: &Session, link: &mut Link) -> io::Result<Result<Option<Found>, String>> {
    let look = match remote::look(&link.run(remote::look_script().as_bytes(), QUIET, link::lines)?) {
        Ok(l) => l,
        Err(why) => return Ok(Err(why)),
    };
    if let Some(m) = same(&look.id) {
        another_way(m, &s.dest, &lock(&FILE))?;
        if !m.r.skip {
            shows(s, m.ask(s, s.dest.clone()));
        }
        return Ok(Ok(None));
    }
    if look.kairosd {
        return Ok(Err("Kairos runs there itself".into()));
    }
    if dirs::home_dir().into_iter().chain(wsl::homes_at(&look.home)).any(|h| look.same_logs(&h)) {
        return Ok(Err("its agents' logs are this device's own".into()));
    }
    let from = now();
    let before = Before::read(link)?;
    let r = Remote { ssh: s.dest.clone(), home: look.home, id: look.id, ..Remote::default() };
    let mut last = Instant::now();
    while last.elapsed() < LATER {
        for shown in in_front(&s.dest) {
            last = Instant::now();
            let lines = link.run(shown.probe().as_bytes(), QUIET, link::lines)?;
            if runs_copied_agent(&Shown::parse(&r, &lines)) {
                return Ok(Ok(Some(Found { r, before, from, shown, lines })));
            }
        }
        thread::sleep(FRESH);
    }
    Ok(Ok(None))
}

fn in_front(dest: &[String]) -> Vec<Session> {
    lock(&ASKED).iter().filter(|(s, a)| s.dest == dest && s.works_there && a.looked.elapsed() < IN_FRONT).map(|(s, _)| s.clone()).collect()
}

/// Held while remotes.json is changed. Two windows can get to a machine by different names at once.
static FILE: Mutex<()> = Mutex::new(());

/// The machine that has the home `id` is from. Read as two machines, everything in its logs would count twice.
fn same(id: &str) -> Option<&'static Machine> {
    machines().into_iter().find(|m| !id.is_empty() && m.r.id == id)
}

/// The window's answer, so it needn't wait for the next look. The others that go there are asked again.
fn shows(session: &Session, mut shown: Option<Shown>) {
    for (s, a) in lock(&ASKED).iter_mut().filter(|(_, a)| matches!(a.got, Answer::Elsewhere)) {
        a.at = None;
        if let Some(there) = shown.take_if(|_| s == session) {
            (a.got, a.heard) = (Answer::Shows(there), Some(Instant::now()));
        }
    }
}

fn another_way(m: &Machine, dest: &[String], _one: &MutexGuard<()>) -> io::Result<()> {
    if let Some(mut all) = remote::load() {
        if let Some(r) = all.machines.iter_mut().find(|r| r.name == m.r.name) {
            r.also.push(dest.to_vec());
        }
        remote::save(&all).map_err(|e| io::Error::other(e.to_string()))?;
    }
    diag!("kairosd: remote {}: also reached as {}", m.r.name, dest.join(" "));
    lock(&m.also).push(dest.to_vec());
    Ok(())
}

fn add(found: Found, link: Link) -> anyhow::Result<()> {
    let one = lock(&FILE);
    // `kairos remote` can have changed the file a moment ago, and starts kairosd again after that.
    let Some(mut all) = remote::load().filter(|a| a.on) else { return Ok(()) };
    let Found { mut r, before, from, shown, lines } = found;
    if find(&r.ssh).is_some() {
        return Ok(());
    }
    if let Some(m) = same(&r.id) {
        return Ok(another_way(m, &r.ssh, &one)?);
    }
    r.name = name_for(r.ssh.last().map_or("", String::as_str), &all.machines);
    r.mount = remote::mount(&r.name);
    before.begin(&r)?;
    all.machines.push(r.clone());
    remote::save(&all)?;
    diag!("kairosd: remote {}: runs an agent, added", r.name);
    let m = Machine::new(r, from, Login { link: Some(link), ..Login::default() });
    let there = m.shows(&lines);
    // Its copy starts right away, and keeps the login.
    lock(&m.used).at = Some(Instant::now());
    lock(&setup().machines).push(m);
    lock(&FOUND).push(m);
    shows(&shown, Some(there));
    Ok(())
}

/// A name for its folder here and for `kairos remote remove`: the host as the person wrote it.
fn name_for(host: &str, taken: &[Remote]) -> String {
    let host = host.strip_prefix("ssh://").unwrap_or(host);
    let plain: String = host.chars().map(|c| if c.is_ascii_alphanumeric() || "._-@".contains(c) { c } else { '-' }).collect();
    let plain = match plain.trim_matches(|c: char| !c.is_ascii_alphanumeric()) {
        "" => "server",
        p => p,
    };
    let mut name = plain.to_string();
    let mut n = 1;
    while taken.iter().any(|r| r.name.eq_ignore_ascii_case(&name)) {
        n += 1;
        name = format!("{plain}-{n}");
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_plain_and_no_two_the_same() {
        let taken = |names: &[&str]| names.iter().map(|n| Remote { name: n.to_string(), ..Remote::default() }).collect::<Vec<_>>();
        assert_eq!(name_for("ubuntu@1.2.3.4", &[]), "ubuntu@1.2.3.4");
        assert_eq!(name_for("ssh://ada@box:2222", &[]), "ada@box-2222");
        assert_eq!(name_for("../..", &[]), "server");
        assert_eq!(name_for("Box", &taken(&["box", "box-2"])), "Box-3");
    }

    #[test]
    fn a_server_that_refuses_is_asked_twice_a_day_apart_from_the_first_minute() {
        let refused = |failed| after(&End::CantSignIn("ada@box: Permission denied (publickey).".into()), failed);
        assert_eq!((refused(1), refused(2), refused(9)), (ELSEWHERE, DAY, DAY));
        assert_eq!(after(&End::CantSignIn("timed out".into()), 2), DAY, "a key that waits for a touch");
        assert!(after(&End::CantSignIn("ssh: connect to host box port 22: Connection refused".into()), 2) < DAY);
        assert_eq!(after(&End::NotForKairos(String::new()), 0), DAY);
    }
}
