//! The session may not exist yet when the daemon starts (autostart before login) and a compositor can restart, so missing
//! backends are probed again every 30 s and a backend that dies is replaced.

use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;

use super::backend::{Absent, Running};
use super::presence::IDLE_AFTER;
use super::session::{self, SessionEnv};
use super::{dbus_idle, gnome, hyprland, kwin, niri, sway, toplevels, wayland_idle, x11};
use crate::diag::diag;
use crate::platform::{Backends, Foreground, Sinks};
use crate::Msg;

const REPROBE: Duration = Duration::from_secs(30);
const WATCH: Duration = Duration::from_secs(2);
// A backend that dies sooner than this after starting is not retried before the next regular probe,
// so one that cannot stay up does not turn into a restart loop.
const STABLE: Duration = Duration::from_secs(10);
const ERROR_MAX: usize = 200;
const NO_SESSION: &str = "no desktop session found";

type FocusStart = (&'static str, Box<dyn Fn(&SessionEnv, Sender<Option<Foreground>>) -> Result<Running> + Send>);
type IdleStart = (&'static str, Box<dyn Fn(&SessionEnv, Sender<Msg>) -> Result<Running> + Send>);

struct Active {
    run: Running,
    since: Instant,
}

pub struct Supervisor {
    sinks: Sinks,
    discover: Box<dyn Fn() -> Option<SessionEnv> + Send>,
    focus_candidates: Vec<FocusStart>,
    idle_candidates: Vec<IdleStart>,
    focus: Option<Active>,
    idle: Option<Active>,
    focus_error: Option<String>,
    idle_error: Option<String>,
    reported: Backends,
    next_probe: Instant,
}

impl Supervisor {
    fn new(
        sinks: Sinks,
        discover: Box<dyn Fn() -> Option<SessionEnv> + Send>,
        focus_candidates: Vec<FocusStart>,
        idle_candidates: Vec<IdleStart>,
        now: Instant,
    ) -> Supervisor {
        Supervisor {
            sinks,
            discover,
            focus_candidates,
            idle_candidates,
            focus: None,
            idle: None,
            focus_error: None,
            idle_error: None,
            reported: Backends::NONE,
            next_probe: now,
        }
    }

    fn names(&self) -> Backends {
        Backends {
            focus: self.focus.as_ref().map_or("none", |a| a.run.name),
            idle: self.idle.as_ref().map_or("none", |a| a.run.name),
            focus_error: self.focus.is_none().then(|| self.focus_error.clone()).flatten(),
            idle_error: self.idle.is_none().then(|| self.idle_error.clone()).flatten(),
        }
    }

    fn probe(&mut self, now: Instant) {
        self.next_probe = now + REPROBE;
        let Some(env) = (self.discover)() else {
            self.focus_error = Some(NO_SESSION.into());
            self.idle_error = Some(NO_SESSION.into());
            return;
        };
        if self.focus.is_none() {
            let sink = &self.sinks.foreground;
            match first(&self.focus_candidates, &env, |start| start(&env, sink.clone())) {
                Ok(run) => self.focus = Some(Active { run, since: now }),
                Err(why) => self.focus_error = Some(why),
            }
        }
        if self.idle.is_none() {
            let sink = &self.sinks.events;
            match first(&self.idle_candidates, &env, |start| start(&env, sink.clone())) {
                Ok(run) => self.idle = Some(Active { run, since: now }),
                Err(why) => self.idle_error = Some(why),
            }
        }
    }

    fn reap(&mut self, now: Instant) -> bool {
        let mut lost_stable = false;
        if let Some(a) = self.focus.take_if(|a| !a.run.is_alive()) {
            lost_stable |= now.saturating_duration_since(a.since) >= STABLE;
            self.focus_error = Some(format!("{} stopped", a.run.name));
            let _ = self.sinks.foreground.send(None);
        }
        if let Some(a) = self.idle.take_if(|a| !a.run.is_alive()) {
            lost_stable |= now.saturating_duration_since(a.since) >= STABLE;
            self.idle_error = Some(format!("{} stopped", a.run.name));
            let _ = self.sinks.events.send(Msg::PresenceLost);
        }
        lost_stable
    }

    fn tick(&mut self, now: Instant) -> Option<Backends> {
        let lost = self.reap(now);
        let missing = self.focus.is_none() || self.idle.is_none();
        if lost || (missing && now >= self.next_probe) {
            self.probe(now);
        }
        let names = self.names();
        (names != self.reported).then(|| {
            self.reported = names.clone();
            names
        })
    }
}

/// Starts the first candidate that runs. Otherwise says why: the errors of the candidates whose desktop is running, or
/// which desktop this is when none of them is.
fn first<S>(candidates: &[(&'static str, S)], env: &SessionEnv, start: impl Fn(&S) -> Result<Running>) -> Result<Running, String> {
    let mut why = Vec::new();
    for (name, s) in candidates {
        match start(s) {
            Ok(run) => return Ok(run),
            Err(e) if e.chain().any(|c| c.is::<Absent>()) => {}
            Err(e) => why.push(format!("{name}: {}", error_line(&e))),
        }
    }
    Err(if why.is_empty() { format!("no supported desktop found ({})", env.desktop()) } else { why.join("; ") })
}

fn error_line(e: &anyhow::Error) -> String {
    let text = format!("{e:#}");
    let line = text.lines().next().unwrap_or_default();
    let line = match std::env::var("HOME") {
        Ok(home) if home.len() > 1 => line.replace(&home, "~"),
        _ => line.to_string(),
    };
    line.chars().take(ERROR_MAX).collect()
}

fn headless(b: &Backends) -> bool {
    b.focus == "none"
        && b.idle == "none"
        && b.focus_error.as_deref() == Some(NO_SESSION)
        && b.idle_error.as_deref() == Some(NO_SESSION)
}

fn log(b: &Backends) {
    diag!("kairosd: focus backend: {}, idle backend: {}", b.focus, b.idle);
    if headless(b) {
        diag!("kairosd: no desktop session found, reading agent logs and git only");
        return;
    }
    if b.focus == "none" {
        diag!("kairosd: warning: focus is not tracked ({})", b.focus_error.as_deref().unwrap_or("no supported desktop found"));
    }
    if b.idle == "none" {
        diag!("kairosd: warning: presence unknown, emitting no present events ({})", b.idle_error.as_deref().unwrap_or("no idle source"));
    }
}

pub fn spawn(sinks: Sinks) -> Backends {
    let events = sinks.events.clone();
    let focus: Vec<FocusStart> = vec![
        (hyprland::NAME, Box::new(hyprland::start)),
        (sway::SWAY, Box::new(sway::start_sway)),
        (sway::I3, Box::new(sway::start_i3)),
        (niri::NAME, Box::new(niri::start)),
        (kwin::NAME, Box::new(kwin::start)),
        (gnome::NAME, Box::new(gnome::start)),
        (toplevels::COSMIC, Box::new(toplevels::start_cosmic)),
        (toplevels::WLR, Box::new(toplevels::start_wlr)),
        (x11::NAME, Box::new(x11::start)),
    ];
    let idle: Vec<IdleStart> = vec![
        (wayland_idle::NAME, Box::new(|env, tx| wayland_idle::start(env, tx, IDLE_AFTER))),
        (dbus_idle::MUTTER, Box::new(|env, tx| dbus_idle::start_mutter(env, tx, IDLE_AFTER))),
        (dbus_idle::SCREENSAVER, Box::new(|env, tx| dbus_idle::start_screensaver(env, tx, IDLE_AFTER))),
        (x11::IDLE_NAME, Box::new(|env, tx| x11::start_idle(env, tx, IDLE_AFTER))),
    ];
    let mut sup = Supervisor::new(sinks, Box::new(session::discover_named), focus, idle, Instant::now());
    let initial = sup.tick(Instant::now()).unwrap_or(Backends::NONE);
    log(&initial);
    thread::spawn(move || loop {
        thread::sleep(WATCH);
        if let Some(b) = sup.tick(Instant::now()) {
            log(&b);
            if events.send(Msg::Backends(b)).is_err() {
                return;
            }
        }
    });
    initial
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::{self, Receiver};
    use std::sync::{Arc, Mutex};

    use anyhow::anyhow;

    use super::super::backend::{absent, running, Lifeline};
    use super::*;

    const NOTHING_HERE: &str = "no supported desktop found (unknown desktop, no display)";

    struct Fixture {
        sup: Supervisor,
        foreground: Receiver<Option<Foreground>>,
        session: Arc<Mutex<bool>>,
        lives: Arc<Mutex<Vec<Lifeline>>>,
        focus_starts: Arc<AtomicUsize>,
    }

    fn fixture(wm_up: Arc<Mutex<bool>>, now: Instant) -> Fixture {
        let (ftx, foreground) = mpsc::channel();
        let (etx, _events) = mpsc::channel();
        let session = Arc::new(Mutex::new(true));
        let lives = Arc::new(Mutex::new(Vec::new()));
        let focus_starts = Arc::new(AtomicUsize::new(0));
        let focus: Vec<FocusStart> = vec![
            ("other", Box::new(|_, _| Err(absent("not this one")))),
            ("wm", Box::new({
                let lives = lives.clone();
                let starts = focus_starts.clone();
                move |_, _| {
                    if !*wm_up.lock().unwrap() {
                        return Err(anyhow!("down"));
                    }
                    starts.fetch_add(1, Ordering::Relaxed);
                    let (run, life) = running("wm");
                    lives.lock().unwrap().push(life);
                    Ok(run)
                }
            })),
        ];
        let idle: Vec<IdleStart> = vec![("idle", Box::new(|_, _| Err(absent("no idle source"))))];
        let up = session.clone();
        let discover = Box::new(move || (*up.lock().unwrap()).then(SessionEnv::default));
        let sup = Supervisor::new(Sinks { foreground: ftx, events: etx }, discover, focus, idle, now);
        Fixture { sup, foreground, session, lives, focus_starts }
    }

    fn secs(t: Instant, n: u64) -> Instant {
        t + Duration::from_secs(n)
    }

    fn seen(focus: &'static str, focus_error: Option<&str>) -> Option<Backends> {
        Some(Backends { focus, idle: "none", focus_error: focus_error.map(str::to_string), idle_error: Some(NOTHING_HERE.into()) })
    }

    #[test]
    fn picks_the_first_candidate_that_starts_and_reports_the_names_once() {
        let t = Instant::now();
        let mut f = fixture(Arc::new(Mutex::new(true)), t);
        assert_eq!(f.sup.tick(t), seen("wm", None));
        assert_eq!(f.sup.tick(secs(t, 2)), None);
    }

    #[test]
    fn without_a_session_nothing_is_started_and_that_is_the_reason() {
        let t = Instant::now();
        let mut f = fixture(Arc::new(Mutex::new(true)), t);
        *f.session.lock().unwrap() = false;
        let why = Some(NO_SESSION.to_string());
        assert_eq!(f.sup.tick(t), Some(Backends { focus_error: why.clone(), idle_error: why, ..Backends::NONE }));
        assert_eq!(f.sup.tick(secs(t, 30)), None);
        assert_eq!(f.focus_starts.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_backend_that_is_missing_is_probed_again_after_30_seconds() {
        let t = Instant::now();
        let wm_up = Arc::new(Mutex::new(false));
        let mut f = fixture(wm_up.clone(), t);
        assert_eq!(f.sup.tick(t), seen("none", Some("wm: down")));
        *wm_up.lock().unwrap() = true;
        assert_eq!(f.sup.tick(secs(t, 29)), None);
        assert_eq!(f.sup.tick(secs(t, 30)), seen("wm", None));
    }

    #[test]
    fn a_stable_backend_that_dies_is_replaced_at_once_and_clears_the_focus() {
        let t = Instant::now();
        let mut f = fixture(Arc::new(Mutex::new(true)), t);
        f.sup.tick(t);
        f.lives.lock().unwrap().clear();
        assert_eq!(f.sup.tick(secs(t, 60)), None);
        assert_eq!(f.focus_starts.load(Ordering::Relaxed), 2);
        assert_eq!(f.foreground.try_recv().unwrap(), None);
    }

    #[test]
    fn a_dead_backend_is_reported_lost_when_it_cannot_be_replaced() {
        let t = Instant::now();
        let wm_up = Arc::new(Mutex::new(true));
        let mut f = fixture(wm_up.clone(), t);
        f.sup.tick(t);
        *wm_up.lock().unwrap() = false;
        f.lives.lock().unwrap().clear();
        assert_eq!(f.sup.tick(secs(t, 60)), seen("none", Some("wm: down")));
    }

    #[test]
    fn a_backend_that_dies_right_after_starting_waits_for_the_next_probe() {
        let t = Instant::now();
        let mut f = fixture(Arc::new(Mutex::new(true)), t);
        f.sup.tick(t);
        f.lives.lock().unwrap().clear();
        assert_eq!(f.sup.tick(secs(t, 2)), seen("none", Some("wm stopped")));
        assert_eq!(f.focus_starts.load(Ordering::Relaxed), 1);
        assert_eq!(f.sup.tick(secs(t, 30)), seen("wm", None));
    }

    #[test]
    fn a_lost_idle_backend_announces_the_loss_of_presence() {
        let t = Instant::now();
        let (ftx, _foreground) = mpsc::channel();
        let (etx, events) = mpsc::channel();
        let lives = Arc::new(Mutex::new(Vec::new()));
        let idle: Vec<IdleStart> = vec![(
            "idle",
            Box::new({
                let lives = lives.clone();
                move |_, _| {
                    let (run, life) = running("idle");
                    lives.lock().unwrap().push(life);
                    Ok(run)
                }
            }),
        )];
        let mut sup = Supervisor::new(Sinks { foreground: ftx, events: etx }, Box::new(|| Some(SessionEnv::default())), Vec::new(), idle, t);
        let found = Backends { focus: "none", idle: "idle", focus_error: Some(NOTHING_HERE.into()), idle_error: None };
        assert_eq!(sup.tick(t), Some(found));
        lives.lock().unwrap().clear();
        sup.tick(secs(t, 60));
        assert!(matches!(events.try_recv(), Ok(Msg::PresenceLost)));
    }

    #[test]
    fn a_failure_is_reported_again_only_when_its_reason_changes() {
        let t = Instant::now();
        let (ftx, _foreground) = mpsc::channel();
        let (etx, _events) = mpsc::channel();
        let why = Arc::new(Mutex::new("the extension is off".to_string()));
        let focus: Vec<FocusStart> = vec![
            ("kwin", Box::new(|_, _| Err(absent("org.kde.KWin is not on the bus")))),
            ("gnome-shell", Box::new({
                let why = why.clone();
                move |_, _| Err(anyhow!(why.lock().unwrap().clone()).context("cannot start"))
            })),
        ];
        let mut sup = Supervisor::new(Sinks { foreground: ftx, events: etx }, Box::new(|| Some(SessionEnv::default())), focus, Vec::new(), t);
        let error = |b: Option<Backends>| b.and_then(|b| b.focus_error);
        assert_eq!(error(sup.tick(t)), Some("gnome-shell: cannot start: the extension is off".into()));
        assert_eq!(sup.tick(secs(t, 30)), None);
        *why.lock().unwrap() = "no session bus".into();
        assert_eq!(error(sup.tick(secs(t, 60))), Some("gnome-shell: cannot start: no session bus".into()));
    }

    #[test]
    fn headless_matches_only_when_both_backends_report_no_session() {
        let why = Some(NO_SESSION.to_string());
        assert!(headless(&Backends { focus_error: why.clone(), idle_error: why.clone(), ..Backends::NONE }));
        assert!(!headless(&Backends { focus: "x11", focus_error: None, idle_error: why.clone(), ..Backends::NONE }));
        assert!(!headless(&Backends { focus_error: Some("gnome-shell: off".into()), idle_error: why, ..Backends::NONE }));
    }

    #[test]
    fn an_error_is_one_short_line_without_the_home_folder() {
        let home = std::env::var("HOME").unwrap_or_default();
        let e = anyhow!("cannot read {home}/.config/kairos {}\nsecond line", "x".repeat(300));
        let line = error_line(&e);
        assert!(!line.contains("second line") && line.chars().count() == ERROR_MAX);
        if home.len() > 1 {
            assert!(line.starts_with("cannot read ~/.config/kairos x"), "{line}");
        }
        assert!(absent("x").context("outer").chain().any(|c| c.is::<Absent>()));
    }
}
