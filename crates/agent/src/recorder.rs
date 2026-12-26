use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::{Local, NaiveDate, TimeZone};
use kairos_core::alive;
use kairos_core::credit::{is_work, Rule, BRIDGE_MAX_SECS, TURN_MAX_SECS};
use kairos_core::event::{input_bits, load_events_with, log_files, Class, Event, Kind, INPUT_WINDOW_SECS};
use kairos_core::paths;
use kairos_core::project::renames;

use crate::beats::Beats;
use crate::diag::diag;
use crate::log::Log;
use crate::machine;
use crate::platform::Backends;
use crate::status::{self, Shared};
use crate::watch::Watch;
use crate::{now, Msg};

const PRESENT_EVERY: Duration = Duration::from_secs(60);
/// The clocks are read one after the other, so they can seem to drift apart a little.
const MIN_SLEEP_SECS: f64 = 2.0;
const STATUS_EVERY: Duration = Duration::from_secs(10);
/// Days of events; past it the oldest go.
const MAX_UNWRITTEN: usize = 20_000;
/// A pause cut shorter is written as a resume and a new pause right after it.
const SAME_PAUSE_SECS: f64 = 1.0;

pub struct Recorder {
    log: Log,
    status: Shared,
    hooks: bool,
    active: bool,
    next_present: Option<Instant>,
    /// The minute running now began at a `present`. A `present` stands for the whole minute before it, so one written
    /// early is only right when the start of that minute is already vouched for.
    after_present: bool,
    input: Seen,
    keys: Seen,
    injected: Seen,
    paused_until: Option<f64>,
    // The newest focus seen while paused, written when tracking resumes so credit starts from the
    // window that is actually in front.
    held_focus: Option<Event>,
    pauses: Pauses,
    turns: Turns,
    // The ends of turns that were over during the pause, written once it is, so nothing says when in it they came.
    ended: Vec<Event>,
    work: bool,
    left_work: Option<f64>,
    // Facts about the computer and kairosd from outside a session, the newest of each (counts added up). They go out
    // with the next event that does, at its time, so they never say when the computer was on.
    held: Vec<Event>,
    /// What the log couldn't take (a full disk), in order. The readers have moved past it, so it's tried again from here.
    unwritten: VecDeque<Event>,
    beats: Beats,
    today: Today,
    /// When kairosd last looked and what the clocks of `machine` read then.
    awake: Option<(f64, (f64, f64))>,
    next_status: Instant,
    watch: Option<Sender<Watch>>,
}

/// The seconds of one kind of input. Only kept while the presence backend reports that kind; without it a present
/// carries no bits for it.
#[derive(Default)]
struct Seen {
    tracked: bool,
    at: Vec<f64>,
}

impl Seen {
    fn push(&mut self, t: f64) {
        if self.tracked {
            self.at.retain(|&s| s >= t - INPUT_WINDOW_SECS);
            self.at.push(t);
        }
    }

    fn bits(&self, ts: f64) -> Option<String> {
        self.tracked.then(|| input_bits(ts, &self.at))
    }
}

/// When each pause began and ended. One that is extended or cut shorter stays one pause.
#[derive(Default)]
struct Pauses(Vec<(f64, f64)>);

impl Pauses {
    fn note(&mut self, e: &Event) {
        match (&e.kind, self.0.last_mut()) {
            (Kind::Pause { until }, Some(last)) if (last.0..=last.1 + SAME_PAUSE_SECS).contains(&e.ts) => last.1 = *until,
            (Kind::Pause { until }, _) => self.0.push((e.ts, *until)),
            (Kind::Resume {}, Some(last)) => last.1 = last.1.min(e.ts),
            _ => {}
        }
    }

    fn at(&self, at: f64) -> Option<(f64, f64)> {
        self.0.iter().find(|p| p.0 <= at && at < p.1).copied()
    }

    /// When the pause that covers `at` began.
    fn covering(&self, at: f64) -> Option<f64> {
        self.at(at).map(|p| p.0)
    }
}

/// The turns in the log whose end isn't: each session's newest prompt or agent_start since its last reply.
#[derive(Default)]
struct Turns(HashMap<String, Turn>);

struct Turn {
    from: f64,
    project: Option<String>,
    harness: Option<String>,
}

impl Turns {
    fn note(&mut self, e: &Event) {
        match &e.kind {
            Kind::Prompt { session, .. } | Kind::AgentStart { session } => {
                self.0.retain(|_, t| e.ts - t.from < TURN_MAX_SECS);
                // Before 0.1.68 a project could go by its folder's whole Windows path.
                let project = e.project.clone().filter(|p| !p.contains('\\'));
                self.0.insert(session.clone(), Turn { from: e.ts, project, harness: e.harness.clone() });
            }
            Kind::ReplyDone { session, .. } => {
                self.0.remove(session);
            }
            _ => {}
        }
    }

    /// The end at `at` of the session's turn, if one was running then. What it says besides is from before `at`.
    fn end(&self, session: &str, at: f64) -> Option<Event> {
        let t = self.0.get(session).filter(|t| (0.0..TURN_MAX_SECS).contains(&(at - t.from)))?;
        let kind = Kind::ReplyDone { session: session.into(), reply_words: 0, tools: 0, files_changed: 0, model: None, wrote: Vec::new() };
        Some(Event { harness: t.harness.clone(), ..Event::new(at, t.project.clone(), kind) })
    }
}

struct Today {
    date: NaiveDate,
    events: Vec<Event>,
    dirty: bool,
    cached_secs: f64,
    by_project: Vec<(String, f64)>,
}

impl Today {
    fn from_events(date: NaiveDate, events: Vec<Event>) -> Today {
        Today { date, dirty: !events.is_empty(), cached_secs: 0.0, by_project: Vec::new(), events }
    }

    fn push(&mut self, e: Event) {
        let date = Local::now().date_naive();
        if date != self.date {
            // The window in front at midnight is still in front, and only the day before says which it is.
            let since = midnight(self.date);
            self.events.retain(|e| e.ts >= since);
            self.date = date;
            self.dirty = true;
        }
        self.events.push(e);
        self.dirty = true;
    }

    fn credited_secs(&mut self) -> f64 {
        if !self.dirty {
            return self.cached_secs;
        }
        let start = midnight(self.date);
        let mut secs = 0.0;
        let mut projects: BTreeMap<String, f64> = BTreeMap::new();
        let renames = renames(&self.events);
        for c in Rule::CURRENT.apply_renamed(&self.events, &[], &renames) {
            if c.end > start {
                let counted = c.end - c.start.max(start);
                secs += counted;
                if let Some(p) = c.project {
                    *projects.entry(renames.get(&p).cloned().unwrap_or(p)).or_default() += counted;
                }
            }
        }
        self.by_project = projects.into_iter().collect();
        self.by_project.sort_by(|a, b| b.1.total_cmp(&a.1));
        self.cached_secs = secs;
        self.dirty = false;
        secs
    }
}

fn midnight(date: NaiveDate) -> f64 {
    Local.from_local_datetime(&date.and_hms_opt(0, 0, 0).unwrap_or_default()).earliest().map_or(0.0, |t| t.timestamp() as f64)
}

/// A pause that was still on when kairosd last stopped holds across a restart: the server leaves out everything
/// until it ends, so recording again would only send what the person asked not to. Today's events come from the same read.
fn load_startup(dir: &Path, date: NaiveDate) -> (Option<f64>, Pauses, Turns, Today) {
    let files = log_files(dir);
    let today_path = paths::log_path(&date.to_string());
    let mut until = None;
    let (mut pauses, mut turns) = (Pauses::default(), Turns::default());
    let mut today_events = Vec::new();
    let mut loaded_today = false;
    for path in &files[files.len().saturating_sub(2)..] {
        let is_today = path == &today_path;
        loaded_today |= is_today;
        let _ = load_events_with(path, |e| {
            match e.kind {
                Kind::Pause { until: u } => until = Some(u),
                Kind::Resume {} => until = None,
                _ => {}
            }
            pauses.note(&e);
            turns.note(&e);
            if is_today {
                today_events.push(e);
            }
        });
    }
    if !loaded_today && today_path.exists() {
        let _ = load_events_with(&today_path, |e| today_events.push(e));
    }
    today_events.shrink_to_fit();
    (until.filter(|u| *u > now()), pauses, turns, Today::from_events(date, today_events))
}

#[cfg(test)]
fn pending_pause(dir: &Path) -> Option<f64> {
    load_startup(dir, Local::now().date_naive()).0
}

fn is_fact(k: &Kind) -> bool {
    matches!(
        k,
        Kind::Start { .. }
            | Kind::Backends { .. }
            | Kind::Machine { .. }
            | Kind::WakatimeSetup { .. }
            | Kind::Exclusions { .. }
            | Kind::Blocked { .. }
            | Kind::Uploads { .. }
            | Kind::Reader { .. }
    )
}

fn same_fact(a: &Event, b: &Event) -> bool {
    match (&a.kind, &b.kind) {
        (Kind::Blocked { folder: x, .. }, Kind::Blocked { folder: y, .. }) => x == y,
        (Kind::Reader { .. }, Kind::Reader { .. }) => a.harness == b.harness,
        _ => std::mem::discriminant(&a.kind) == std::mem::discriminant(&b.kind),
    }
}

fn describe(e: &Event) -> String {
    let mut s = e.kind.name().to_string();
    match &e.kind {
        Kind::Focus { class, .. } => s.push_str(&format!(" class={}", class.as_str())),
        Kind::FileSave { count, .. } => s.push_str(&format!(" count={count}")),
        Kind::Backends { focus, idle, .. } => s.push_str(&format!(" focus={focus} idle={idle}")),
        Kind::Commit { files, added, removed, .. } | Kind::Diff { files, added, removed, .. } => {
            s.push_str(&format!(" files={files} added={added} removed={removed}"))
        }
        Kind::AgentEdit { added, removed, .. } => s.push_str(&format!(" added={added} removed={removed}")),
        Kind::ProjectAlias { from } => s.push_str(&format!(" from={from}")),
        Kind::ProjectRepo { url } => s.push_str(&format!(" url={url}")),
        _ => {}
    }
    if let Some(p) = &e.project {
        s.push_str(&format!(" project={p}"));
    }
    if let Some(h) = &e.harness {
        s.push_str(&format!(" harness={h}"));
    }
    s
}

/// When the pause that covers `at`, a time near the end of the log, was set to end.
pub fn pause_end(dir: &Path, at: f64) -> Option<f64> {
    load_startup(dir, Local::now().date_naive()).1.at(at).map(|p| p.1)
}

impl Recorder {
    pub fn open(dir: &Path, status: Shared, hooks: bool) -> Result<Recorder> {
        let log = Log::open(&dir.to_path_buf())?;
        let (paused_until, pauses, turns, today) = load_startup(dir, Local::now().date_naive());
        Ok(Recorder {
            log,
            status,
            hooks,
            active: false,
            next_present: None,
            after_present: false,
            input: Seen::default(),
            keys: Seen::default(),
            injected: Seen::default(),
            paused_until,
            held_focus: None,
            pauses,
            turns,
            ended: Vec::new(),
            work: false,
            left_work: None,
            held: Vec::new(),
            unwritten: VecDeque::new(),
            beats: Beats::load(dir),
            today,
            awake: None,
            next_status: Instant::now(),
            watch: None,
        })
    }

    /// Who hears that an alias or a repo address is in the log.
    pub fn tell(&mut self, watch: Sender<Watch>) {
        self.watch = Some(watch);
    }

    fn write(&mut self, e: Event) {
        for mut f in std::mem::take(&mut self.held) {
            f.ts = e.ts;
            self.append(f);
        }
        self.append(e);
    }

    fn append(&mut self, e: Event) {
        self.pauses.note(&e);
        self.turns.note(&e);
        let stuck = !self.unwritten.is_empty();
        self.unwritten.push_back(e);
        if self.unwritten.len() > MAX_UNWRITTEN {
            self.unwritten.pop_front();
        }
        if let (Err(err), false) = (self.flush(), stuck) {
            diag!("kairosd: write failed, trying again until it works: {err}");
        }
    }

    fn flush(&mut self) -> Result<()> {
        while let Some(e) = self.unwritten.front() {
            let written = self.log.append(e.clone())?;
            self.unwritten.pop_front();
            self.beats.add(&written);
            diag!("kairosd: {}", describe(&written));
            if let (Some(watch), Kind::ProjectAlias { .. } | Kind::ProjectRepo { .. }) = (&self.watch, &written.kind) {
                let _ = watch.send(Watch::Written(written.clone()));
            }
            self.today.push(written);
        }
        Ok(())
    }

    /// Presence goes out only in a coding session: while a coding window is in front and for BRIDGE_MAX_SECS after it
    /// left, the longest stretch away that can still earn credit. The rest stays on this computer.
    fn send(&mut self, e: Event) {
        if self.in_session(e.ts) {
            self.write(e);
        } else if let Err(err) = self.log.keep_local(&e) {
            diag!("kairosd: local write failed: {err}");
        }
    }

    fn fact(&mut self, mut e: Event) {
        if self.in_session(e.ts) {
            return self.write(e);
        }
        if let Some(i) = self.held.iter().position(|f| same_fact(f, &e)) {
            // Counts held from earlier add up; for the rest the newest wins.
            match (&mut e.kind, self.held.remove(i).kind) {
                (Kind::Reader { read, unreadable, skipped, longest_pass }, Kind::Reader { read: r, unreadable: u, skipped: s, longest_pass: p }) => {
                    (*read, *unreadable) = (*read + r, *unreadable + u);
                    for (label, n) in s {
                        *skipped.entry(label).or_default() += n;
                    }
                    *longest_pass = (*longest_pass).max(p);
                }
                (Kind::Uploads { failed, since }, Kind::Uploads { failed: f, since: s }) => (*failed, *since) = (*failed + f, since.min(s)),
                _ => {}
            }
        }
        self.held.push(e);
    }

    fn in_session(&self, t: f64) -> bool {
        self.work || self.left_work.is_some_and(|l| t - l <= BRIDGE_MAX_SECS)
    }

    fn focus(&mut self, e: Event) {
        let Kind::Focus { class, .. } = &e.kind else { return self.write(e) };
        // A making app is only Making while the person has frames on.
        if is_work(*class) || *class == Class::Making {
            // A new session's first present must not carry input from before it.
            if !self.in_session(e.ts) {
                self.start_presence();
            }
            self.work = true;
        } else if self.work {
            self.work = false;
            self.left_work = Some(e.ts);
        }
        self.send(e);
    }

    fn publish(&mut self) {
        let started = Instant::now();
        let secs = self.today.credited_secs();
        crate::slow::note_n("credit_today", "status", started, self.today.events.len());
        let paused_until = self.paused_until;
        let projects = self.today.by_project.clone();
        status::set(&self.status, |s| {
            s.today_secs = secs;
            s.today_projects = projects;
            s.paused_until = paused_until;
        });
        self.next_status = Instant::now() + STATUS_EVERY;
    }

    fn paused(&self) -> bool {
        self.paused_until.is_some()
    }

    fn set_backends(&mut self, b: &Backends) {
        status::set(&self.status, |s| {
            s.focus = b.focus;
            s.idle = b.idle;
            s.focus_error = b.focus_error.clone();
            s.idle_error = b.idle_error.clone();
        });
        let (focus_error, idle_error) = (b.focus_error.clone(), b.idle_error.clone());
        self.fact(Event::new(now(), None, Kind::Backends { focus: b.focus.into(), idle: b.idle.into(), focus_error, idle_error }));
    }

    fn start_presence(&mut self) {
        self.next_present = (self.active && !self.paused()).then(|| Instant::now() + PRESENT_EVERY);
        self.after_present = false;
    }

    /// Writes the minute so far, before a pause, when the desktop goes away or when the process is asked to stop. Presents go on from here if it isn't ended.
    fn stop(&mut self) {
        self.stop_at(now());
    }

    fn stop_at(&mut self, ts: f64) {
        if self.after_present && self.next_present.is_some() {
            self.write_present(ts);
            self.next_present = Some(Instant::now() + PRESENT_EVERY);
        }
    }

    /// A present stands for the minute before it, so one a sleep fell in ends where kairosd last looked before the sleep, and
    /// the next begins now.
    fn looked(&mut self, at: f64, clocks: Option<(f64, f64)>) {
        let last = std::mem::replace(&mut self.awake, clocks.map(|c| (at, c)));
        let (Some((before, then)), Some(clocks)) = (last, clocks) else { return };
        if machine::slept(then, clocks) >= MIN_SLEEP_SECS {
            self.stop_at(before);
            self.start_presence();
        }
    }

    fn pause(&mut self, until: f64) {
        if until <= now() {
            return;
        }
        self.stop();
        // A shorter pause takes over from a longer one, which would still hold in the log after it.
        if self.paused_until.is_some_and(|u| u > until) {
            self.write(Event::new(now(), None, Kind::Resume {}));
        }
        self.paused_until = Some(until);
        self.next_present = None;
        self.write(Event::new(now(), None, Kind::Pause { until }));
        self.publish();
    }

    fn resume(&mut self, explicit: bool) {
        if !self.paused() {
            return;
        }
        self.paused_until = None;
        self.write_ended();
        if explicit {
            self.write(Event::new(now(), None, Kind::Resume {}));
        }
        if let Some(mut f) = self.held_focus.take() {
            f.ts = now();
            self.focus(f);
        }
        self.start_presence();
        self.publish();
    }

    // The readers are a few seconds behind, and further after a restart, so a pause can be over when they get to it.
    fn from_pause(&self, e: &Event) -> bool {
        e.kind.session().is_some() && self.pauses.covering(e.ts).is_some()
    }

    /// Of what an agent does in a pause only that a turn from before it was over is kept, as if it was when the pause began.
    /// A session at work again after that has its turn left running.
    fn in_pause(&mut self, e: Event) {
        let (Kind::Prompt { session, .. } | Kind::AgentStart { session } | Kind::ReplyDone { session, .. }) = &e.kind else { return };
        self.ended.retain(|x| x.kind.session() != Some(session));
        if matches!(e.kind, Kind::ReplyDone { .. }) {
            match self.pauses.covering(e.ts) {
                Some(from) => self.ended.extend(self.turns.end(session, from)),
                None if self.turns.end(session, e.ts).is_some() => self.ended.push(e),
                None => {}
            }
        }
        if !self.paused() {
            self.write_ended();
        }
    }

    // Not through `write`, as the held facts would take their time.
    fn write_ended(&mut self) {
        for e in std::mem::take(&mut self.ended) {
            self.append(e);
        }
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Hook(_) if !self.hooks => {}
            // What the person does on the frames page still counts while paused, and a late prompt is about an earlier time.
            Msg::Event(e) if matches!(e.kind, Kind::FrameDeleted { .. } | Kind::FrameProject { .. } | Kind::LatePrompt { .. }) => self.write(e),
            Msg::Event(e) if self.paused() && matches!(e.kind, Kind::Focus { .. }) => self.held_focus = Some(e),
            // Sent once, so a pause can't drop them: they go out with the next event.
            Msg::Event(e) if self.paused() && matches!(e.kind, Kind::ProjectAlias { .. } | Kind::ProjectRepo { .. }) => self.held.push(e),
            Msg::Event(e) | Msg::Hook(e) if self.paused() || self.from_pause(&e) => self.in_pause(e),
            Msg::Event(e) if matches!(e.kind, Kind::Focus { .. }) => self.focus(e),
            // A receipt is stamped when it arrives, so held back it would still say when the computer was on.
            Msg::Event(e) if matches!(e.kind, Kind::Screen { .. } | Kind::Slept { .. } | Kind::Receipt { .. }) => self.send(e),
            Msg::Event(e) if is_fact(&e.kind) => self.fact(e),
            Msg::Event(e) if self.beats.has(&e) => {}
            Msg::Event(e) | Msg::Hook(e) => self.write(e),
            Msg::PresenceReady => {
                diag!("kairosd: presence detection active");
                self.active = true;
                crate::wsl::set_present(true);
                self.stop_input();
                self.start_presence();
            }
            Msg::InputReady => self.input.tracked = true,
            Msg::InputKinds { keys, injected } => (self.keys.tracked, self.injected.tracked) = (keys, injected),
            Msg::Input(t) if !self.paused() => {
                self.input.push(t);
                crate::frames::saw_input(t);
                crate::wsl::saw_input(t);
            }
            // A reading only shows the newest input, so a key press that a mouse move overtook arrives here alone.
            Msg::Keys(t) if !self.paused() => {
                self.keys.push(t);
                self.input.push(t);
                crate::frames::saw_input(t);
                crate::wsl::saw_input(t);
            }
            Msg::Injected(t) if !self.paused() => self.injected.push(t),
            Msg::Input(_) | Msg::Keys(_) | Msg::Injected(_) => {}
            Msg::PresenceLost => {
                self.stop();
                self.active = false;
                crate::wsl::set_present(false);
                self.stop_input();
                self.next_present = None;
            }
            Msg::Resumed => {
                self.active = true;
                crate::wsl::set_present(true);
                self.start_presence();
            }
            Msg::Idled => {
                self.next_present = None;
                if self.active {
                    self.active = false;
                    if !self.paused() {
                        self.send(Event::new(now(), None, Kind::Idle {}));
                    }
                }
            }
            Msg::Pause(until) => self.pause(until),
            Msg::Resume => self.resume(true),
            Msg::Backends(b) => self.set_backends(&b),
            Msg::Stop(done) => {
                self.wind_down();
                let _ = done.send(());
            }
            Msg::Quit(done) => {
                self.wind_down();
                // Not through `write`, as with `write_ended`.
                self.append(Event::new(now(), None, Kind::Quit {}));
                if let Err(err) = self.log.sync() {
                    diag!("kairosd: could not save the quit to disk: {err}");
                }
                let _ = done.send(());
            }
        }
    }

    fn wind_down(&mut self) {
        self.stop();
        // The readers won't come back to these.
        self.write_ended();
        let _ = self.flush();
    }

    fn stop_input(&mut self) {
        for seen in [&mut self.input, &mut self.keys, &mut self.injected] {
            seen.tracked = false;
        }
    }

    fn write_present(&mut self, ts: f64) {
        let (input, keys, injected) = (self.input.bits(ts), self.keys.bits(ts), self.injected.bits(ts));
        self.send(Event::new(ts, None, Kind::Present { input, keys, injected }));
    }

    fn tick(&mut self) {
        if self.paused_until.is_some_and(|u| now() >= u) {
            self.resume(false);
        }
        if let Some(t) = self.next_present {
            if Instant::now() >= t {
                self.write_present(now());
                self.next_present = Some((t + PRESENT_EVERY).max(Instant::now()));
                self.after_present = true;
            }
        }
        if Instant::now() >= self.next_status {
            let _ = self.flush();
            self.publish();
        }
    }

    fn next_wake(&self) -> Duration {
        let mut wake = self.next_status;
        if let Some(t) = self.next_present {
            wake = wake.min(t);
        }
        let mut d = wake.saturating_duration_since(Instant::now());
        if let Some(u) = self.paused_until {
            d = d.min(Duration::from_secs_f64((u - now()).max(0.0)));
        }
        d
    }

    /// The first start on a new device goes out right away, so a working install can be told from one that never ran.
    fn started(&mut self) {
        let e = Event::new(now(), None, Kind::Start { version: env!("CARGO_PKG_VERSION").into(), os: std::env::consts::OS.into() });
        if self.log.is_new() {
            self.write(e);
        } else {
            self.fact(e);
        }
    }

    pub fn run(mut self, backends: Backends, rx: Receiver<Msg>) -> Result<()> {
        let _worker = crate::stuck::worker("recorder");
        self.started();
        self.set_backends(&backends);
        loop {
            let msg = alive::rest(|| rx.recv_timeout(self.next_wake()));
            self.looked(now(), machine::clocks());
            match msg {
                Ok(msg) => {
                    let (started, name) = (Instant::now(), msg.name());
                    self.handle(msg);
                    crate::slow::note("recorder_msg", name, started);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
            self.tick();
        }
    }
}

#[cfg(test)]
mod tests {
    use kairos_core::event::{Class, FileChange, Via};

    use super::*;

    #[test]
    fn a_pause_holds_across_a_restart_until_it_ends_or_is_resumed() {
        let dir = std::env::temp_dir().join(format!("kairos-pause-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write = |day: &str, kinds: Vec<Kind>| {
            let text: String = kinds.into_iter().map(|k| serde_json::to_string(&Event::new(1.0, None, k)).unwrap() + "\n").collect();
            std::fs::write(dir.join(format!("events-{day}.jsonl")), text).unwrap();
        };
        let later = now() + 3600.0;
        assert_eq!(pending_pause(&dir), None);
        write("2026-11-20", vec![Kind::Pause { until: later }]);
        assert_eq!(pending_pause(&dir), Some(later));
        write("2026-11-21", vec![Kind::Idle {}]);
        assert_eq!(pending_pause(&dir), Some(later), "paused yesterday, until today");
        write("2026-11-21", vec![Kind::Idle {}, Kind::Resume {}]);
        assert_eq!(pending_pause(&dir), None);
        write("2026-11-21", vec![Kind::Resume {}, Kind::Pause { until: now() - 1.0 }]);
        assert_eq!(pending_pause(&dir), None, "it ended while kairosd was down");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_log_line_has_counts_but_no_paths() {
        let changes = vec![FileChange { path: "src/private-name.rs".into(), added: 1, removed: 0 }];
        let commit = Kind::Commit {
            sha: "a".repeat(40),
            files: 1,
            added: 1,
            removed: 0,
            authored: Some(1),
            committed: Some(2),
            via: Some(Via::Commit),
            changes: changes.clone(),
            replaces: None,
            not_before: None,
        };
        let saved = Kind::FileSave { count: 1, paths: vec!["src/private-name.rs".into()] };
        let diff = Kind::Diff { files: 1, added: 1, removed: 0, changes };
        for kind in [commit, saved, diff] {
            let line = describe(&Event::new(1.0, Some("o/r".into()), kind));
            assert!(!line.contains("private-name"), "{line}");
        }
    }

    #[test]
    fn the_journal_line_for_agent_work_has_counts_and_no_paths_or_shas() {
        let edit = Event::new(1.0, Some("o/r".into()), Kind::AgentEdit { session: "s".into(), path: "secret/dir/a.rs".into(), added: 4, removed: 2 });
        assert_eq!(describe(&edit), "agent_edit added=4 removed=2 project=o/r");
        let commit = Event::new(1.0, None, Kind::AgentCommit { session: "s".into(), sha: Some("abc1234".into()) });
        assert_eq!(describe(&commit), "agent_commit");
    }

    struct TestDir(std::path::PathBuf);

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn today_goes_on_counting_after_midnight_without_a_window_switch() {
        let today = Local::now().date_naive();
        let yesterday = today.pred_opt().unwrap();
        let m = midnight(today);
        let present = |ts: f64| Event::new(ts, None, Kind::Present { input: Some(input_bits(ts, &[ts - 30.0])), keys: None, injected: None });
        let terminal = Kind::Focus { class: kairos_core::event::Class::Terminal, app: None, testing: None, editor: None };
        let mut day = Today::from_events(
            yesterday,
            vec![present(midnight(yesterday) - 60.0), Event::new(m - 120.0, Some("o/r".into()), terminal), present(m - 60.0), present(m)],
        );
        day.push(present(m + 60.0));
        day.push(present(m + 120.0));
        assert_eq!(day.date, today);
        assert_eq!(day.credited_secs(), 120.0, "the terminal in front since before midnight");
        assert_eq!(day.by_project, [("o/r".to_string(), 120.0)]);
        assert_eq!(day.events.len(), 5, "the day before yesterday is let go");
    }

    #[test]
    fn a_project_renamed_today_is_listed_once() {
        let today = Local::now().date_naive();
        let m = midnight(today);
        let ev = |ts: f64, project: &str, kind: Kind| Event::new(m + ts, Some(project.into()), kind);
        let editor = || Kind::Focus { class: Class::Editor, app: None, testing: None, editor: None };
        let present = |ts: f64| Event::new(m + ts, None, Kind::Present { input: Some(input_bits(m + ts, &[m + ts - 30.0])), keys: None, injected: None });
        let mut day = Today::from_events(
            today,
            vec![
                ev(0.0, "game", editor()),
                present(60.0),
                ev(60.0, "ada/game", Kind::ProjectAlias { from: "game".into() }),
                ev(60.0, "ada/game", editor()),
                present(120.0),
            ],
        );
        assert_eq!(day.credited_secs(), 120.0);
        assert_eq!(day.by_project, [("ada/game".to_string(), 120.0)]);
    }

    fn recorder(name: &str) -> (Recorder, TestDir) {
        let dir = std::env::temp_dir().join(format!("kairos-recorder-{}-{name}", std::process::id()));
        let mut rec = Recorder::open(&dir, status::shared(), false).unwrap();
        rec.today = Today::from_events(Local::now().date_naive(), Vec::new());
        rec.handle(Msg::Event(focus(900.0, Class::Editor)));
        (rec, TestDir(dir))
    }

    fn focus(ts: f64, class: Class) -> Event {
        Event::new(ts, None, Kind::Focus { class, app: None, testing: None, editor: None })
    }

    fn last_present_input(rec: &Recorder) -> Option<String> {
        match &rec.today.events.last().expect("an event was written").kind {
            Kind::Present { input, .. } => input.clone(),
            other => panic!("not a present: {other:?}"),
        }
    }

    #[test]
    fn stopping_writes_the_minute_so_far_only_when_its_start_is_vouched_for() {
        let presents = |rec: &Recorder| rec.today.events.iter().filter(|e| matches!(e.kind, Kind::Present { .. })).count();
        let stop = |rec: &mut Recorder| {
            let (tx, rx) = std::sync::mpsc::channel();
            rec.handle(Msg::Stop(tx));
            assert!(rx.try_recv().is_ok(), "it answers");
        };
        let minute = |rec: &mut Recorder| {
            rec.next_present = Some(Instant::now());
            rec.tick();
        };

        let (mut rec, _dir) = recorder("stop-first");
        rec.handle(Msg::PresenceReady);
        stop(&mut rec);
        assert_eq!(presents(&rec), 0, "nothing vouches for the start of the first minute");

        let (mut rec, _dir) = recorder("stop");
        rec.handle(Msg::PresenceReady);
        minute(&mut rec);
        stop(&mut rec);
        assert_eq!(presents(&rec), 2, "the seconds since the last present");
        assert!(rec.next_present.is_some(), "and the minutes after, when kairosd wasn't ended");

        let (mut rec, _dir) = recorder("stop-idle");
        rec.handle(Msg::PresenceReady);
        minute(&mut rec);
        rec.handle(Msg::Idled);
        stop(&mut rec);
        assert_eq!(presents(&rec), 1, "nobody was there");

        let (mut rec, _dir) = recorder("stop-back");
        rec.handle(Msg::PresenceReady);
        minute(&mut rec);
        rec.handle(Msg::Idled);
        rec.handle(Msg::Resumed);
        stop(&mut rec);
        assert_eq!(presents(&rec), 1, "back from a break: the minute began at the return");
    }

    #[test]
    fn a_minute_the_computer_slept_in_ends_where_the_sleep_began() {
        let (mut rec, _dir) = recorder("slept");
        rec.handle(Msg::PresenceReady);
        rec.handle(Msg::InputReady);
        rec.next_present = Some(Instant::now());
        rec.tick();
        let presents = |rec: &Recorder| rec.today.events.iter().filter(|e| matches!(e.kind, Kind::Present { .. })).map(|e| e.ts).collect::<Vec<_>>();
        let first = presents(&rec)[0];
        rec.looked(first + 39.0, Some((500.0, 900.0)));
        rec.handle(Msg::Input(first + 39.5));
        rec.looked(first + 40.0, Some((501.0, 901.0)));
        // Windows counts the sleep in `Instant` too, so the minute is over the moment it wakes.
        rec.next_present = Some(Instant::now());
        rec.looked(first + 640.0, Some((501.5, 1501.0)));
        rec.tick();
        assert_eq!(presents(&rec), [first, first + 40.0], "the 40 s before the sleep, and none of the sleep");
        assert!(last_present_input(&rec).is_some_and(|bits| bits != "000000000000000"), "with its input");
        assert!(rec.next_present.is_some_and(|t| t > Instant::now() + Duration::from_secs(50)));
        rec.looked(first + 1240.0, Some((502.0, 2101.0)));
        assert_eq!(presents(&rec).len(), 2, "asleep again before the minute was over");
        rec.handle(Msg::Idled);
        rec.looked(first + 1840.0, Some((502.5, 2701.0)));
        assert!(rec.next_present.is_none(), "nobody is there");
    }

    #[test]
    fn a_pause_keeps_the_minute_so_far() {
        let (mut rec, _dir) = recorder("pause-minute");
        rec.handle(Msg::PresenceReady);
        rec.next_present = Some(Instant::now());
        rec.tick();
        let before = rec.today.events.len();
        rec.handle(Msg::Pause(now() + 1000.0));
        rec.handle(Msg::Pause(now() + 2000.0));
        rec.handle(Msg::Pause(now() + 500.0));
        let names: Vec<&str> = rec.today.events[before..].iter().map(|e| e.kind.name()).collect();
        assert_eq!(names, ["present", "pause", "pause", "resume", "pause"], "the shorter one ends the longer ones");
        assert!(rec.next_present.is_none());

        let (mut rec, _dir) = recorder("pause-first");
        rec.handle(Msg::PresenceReady);
        rec.handle(Msg::Pause(now() + 1000.0));
        assert_eq!(rec.today.events.last().map(|e| e.kind.name()), Some("pause"));
        assert!(!rec.today.events.iter().any(|e| matches!(e.kind, Kind::Present { .. })), "nothing vouches for the start of the first minute");
    }

    #[test]
    fn a_desktop_that_restarts_keeps_the_minute_before() {
        let presents = |rec: &Recorder| -> Vec<Option<String>> {
            rec.today.events.iter().filter_map(|e| if let Kind::Present { input, .. } = &e.kind { Some(input.clone()) } else { None }).collect()
        };
        let (mut rec, _dir) = recorder("desktop-restart");
        rec.handle(Msg::PresenceReady);
        rec.handle(Msg::InputReady);
        rec.next_present = Some(Instant::now());
        rec.tick();
        rec.handle(Msg::Input(now() - 1.0));
        rec.handle(Msg::PresenceLost);
        let got = presents(&rec);
        assert_eq!(got.len(), 2);
        assert!(got[1].as_deref().is_some_and(|b| b != "000000000000000"), "with its input: {got:?}");
        assert!(rec.next_present.is_none(), "nothing more until the desktop is back");
        rec.handle(Msg::PresenceReady);
        rec.handle(Msg::PresenceLost);
        assert_eq!(presents(&rec).len(), 2, "nothing vouches for the start of the first minute after");

        let (mut rec, _dir) = recorder("desktop-gone-idle");
        rec.handle(Msg::PresenceReady);
        rec.next_present = Some(Instant::now());
        rec.tick();
        rec.handle(Msg::Idled);
        rec.handle(Msg::PresenceLost);
        assert_eq!(presents(&rec).len(), 1, "nobody was there");
    }

    #[test]
    fn events_the_log_could_not_take_are_written_in_order_once_it_can() {
        let dir = std::env::temp_dir().join(format!("kairos-recorder-{}-full", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut rec = Recorder::open(&dir, status::shared(), false).unwrap();
        let _dir = TestDir(dir.clone());
        // A folder where the day's log goes: no write to it works.
        let blocked: Vec<_> = (0..2).map(|d| dir.join(format!("events-{}.jsonl", Local::now().date_naive() + chrono::Duration::days(d)))).collect();
        blocked.iter().for_each(|p| std::fs::create_dir(p).unwrap());
        let commit = |sha: &str| Event::new(900.0, None, Kind::AgentCommit { session: "s".into(), sha: Some(sha.into()) });
        rec.handle(Msg::Event(commit("a")));
        rec.handle(Msg::Event(commit("b")));
        assert!(rec.today.events.is_empty());
        blocked.iter().for_each(|p| std::fs::remove_dir(p).unwrap());
        rec.next_status = Instant::now();
        rec.tick();
        rec.handle(Msg::Event(commit("c")));
        let mut lines = Vec::new();
        for f in log_files(&dir) {
            load_events_with(&f, |e| lines.push(e)).unwrap();
        }
        let shas: Vec<&str> = lines.iter().filter_map(|e| match &e.kind { Kind::AgentCommit { sha, .. } => sha.as_deref(), _ => None }).collect();
        assert_eq!(shas, ["a", "b", "c"]);
        assert_eq!((lines[1].prev.clone(), lines[2].prev.clone()), (lines[0].hash.clone(), lines[1].hash.clone()));
    }

    #[test]
    fn a_present_carries_the_seconds_with_input() {
        let (mut rec, _dir) = recorder("bits");
        rec.handle(Msg::PresenceReady);
        rec.handle(Msg::InputReady);
        for t in [930.0, 940.0, 941.7, 941.9, 999.5, 1000.0] {
            rec.handle(Msg::Input(t));
        }
        rec.write_present(1000.0);
        assert_eq!(last_present_input(&rec).as_deref(), Some("800000000000003"));
        rec.write_present(1001.0);
        assert_eq!(last_present_input(&rec).as_deref(), Some("c00000000000001"));
    }

    #[test]
    fn a_backend_without_input_gets_presents_without_the_field() {
        let (mut rec, _dir) = recorder("none");
        rec.handle(Msg::PresenceReady);
        rec.handle(Msg::Input(999.0));
        rec.write_present(1000.0);
        assert_eq!(last_present_input(&rec), None);

        rec.handle(Msg::InputReady);
        rec.handle(Msg::Input(999.0));
        rec.write_present(1000.0);
        assert_eq!(last_present_input(&rec).as_deref(), Some("800000000000000"));

        rec.handle(Msg::PresenceLost);
        rec.handle(Msg::PresenceReady);
        rec.write_present(1000.0);
        assert_eq!(last_present_input(&rec), None);
    }

    #[test]
    fn a_present_carries_key_and_injected_seconds_only_from_a_backend_that_tells_them_apart() {
        let (mut rec, _dir) = recorder("kinds");
        let kinds = |rec: &Recorder| match &rec.today.events.last().expect("an event was written").kind {
            Kind::Present { keys, injected, .. } => (keys.clone(), injected.clone()),
            other => panic!("not a present: {other:?}"),
        };
        rec.handle(Msg::PresenceReady);
        rec.handle(Msg::InputReady);
        rec.handle(Msg::Keys(999.0));
        rec.write_present(1000.0);
        assert_eq!(kinds(&rec), (None, None));

        rec.handle(Msg::InputKinds { keys: true, injected: true });
        for t in [941.0, 999.5] {
            rec.handle(Msg::Input(t));
            rec.handle(Msg::Keys(t));
        }
        rec.handle(Msg::Injected(942.2));
        rec.write_present(1000.0);
        assert_eq!(last_present_input(&rec).as_deref(), Some("800000000000002"));
        assert_eq!(kinds(&rec), (Some("800000000000002".into()), Some("000000000000004".into())));

        rec.handle(Msg::PresenceReady);
        rec.handle(Msg::InputReady);
        rec.handle(Msg::InputKinds { keys: true, injected: false });
        rec.write_present(1000.0);
        assert_eq!(kinds(&rec), (Some("800000000000002".into()), None));
    }

    #[test]
    fn a_key_press_overtaken_by_the_mouse_is_still_a_second_with_input() {
        let (mut rec, _dir) = recorder("overtaken");
        rec.handle(Msg::PresenceReady);
        rec.handle(Msg::InputReady);
        rec.handle(Msg::InputKinds { keys: true, injected: false });
        rec.handle(Msg::Keys(941.0));
        rec.handle(Msg::Input(942.0));
        rec.write_present(1000.0);
        let Kind::Present { input, keys, .. } = &rec.today.events.last().unwrap().kind else { panic!("not a present") };
        assert_eq!((input.as_deref(), keys.as_deref()), (Some("000000000000006"), Some("000000000000002")));
    }

    #[test]
    fn input_while_paused_is_not_kept() {
        let (mut rec, _dir) = recorder("paused");
        rec.handle(Msg::PresenceReady);
        rec.handle(Msg::InputReady);
        rec.handle(Msg::Pause(now() + 1000.0));
        rec.handle(Msg::Input(990.0));
        rec.handle(Msg::InputKinds { keys: true, injected: true });
        rec.handle(Msg::Keys(990.0));
        rec.handle(Msg::Injected(990.0));
        rec.handle(Msg::Resume);
        rec.write_present(1000.0);
        assert_eq!(last_present_input(&rec).as_deref(), Some("000000000000000"));
        let Kind::Present { keys, injected, .. } = &rec.today.events.last().unwrap().kind else { panic!("not a present") };
        assert_eq!((keys.as_deref(), injected.as_deref()), (Some("000000000000000"), Some("000000000000000")));
    }

    #[test]
    fn presence_away_from_coding_stays_on_the_computer_past_the_longest_bridge() {
        let (mut rec, dir) = recorder("session");
        rec.handle(Msg::PresenceReady);
        rec.handle(Msg::Event(focus(1000.0, Class::Other)));
        rec.write_present(1000.0 + BRIDGE_MAX_SECS);
        rec.write_present(1001.0 + BRIDGE_MAX_SECS);
        rec.handle(Msg::Event(focus(1300.0, Class::BrowserUnknown)));
        rec.handle(Msg::Idled);
        rec.handle(Msg::Resumed);
        rec.handle(Msg::Event(focus(1400.0, Class::Terminal)));
        rec.write_present(1460.0);
        let sent: Vec<(f64, &str)> = rec.today.events.iter().map(|e| (e.ts, e.kind.name())).collect();
        assert_eq!(sent, [(900.0, "focus"), (1000.0, "focus"), (1000.0 + BRIDGE_MAX_SECS, "present"), (1400.0, "focus"), (1460.0, "present")]);
        let local = std::fs::read_to_string(dir.0.join(format!("local-{}.jsonl", Local::now().format("%Y-%m-%d")))).unwrap();
        let kept: Vec<Event> = local.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let kept: Vec<&str> = kept.iter().map(|e| e.kind.name()).collect();
        assert_eq!(kept, ["present", "focus", "idle"]);
    }

    #[test]
    fn facts_about_the_computer_from_outside_a_session_go_out_with_the_next_event_at_its_time() {
        let (mut rec, dir) = recorder("facts");
        let backends =
            |ts: f64, idle: &str| Event::new(ts, None, Kind::Backends { focus: "x11".into(), idle: idle.into(), focus_error: None, idle_error: None });
        rec.handle(Msg::Event(backends(950.0, "a")));
        rec.handle(Msg::Event(focus(1000.0, Class::Other)));
        rec.handle(Msg::Event(Event::new(2000.0, None, Kind::Start { version: "v".into(), os: "linux".into() })));
        rec.handle(Msg::Event(backends(2100.0, "b")));
        rec.handle(Msg::Event(backends(2200.0, "c")));
        rec.handle(Msg::Event(Event::new(2300.0, None, Kind::Screen { locked: true })));
        rec.handle(Msg::Event(Event::new(2400.0, None, Kind::Slept { secs: 600.0 })));
        rec.handle(Msg::Event(focus(3000.0, Class::Editor)));
        let sent: Vec<(f64, &str)> = rec.today.events.iter().map(|e| (e.ts, e.kind.name())).collect();
        assert_eq!(sent, [(900.0, "focus"), (950.0, "backends"), (1000.0, "focus"), (3000.0, "start"), (3000.0, "backends"), (3000.0, "focus")]);
        assert!(matches!(&rec.today.events[4].kind, Kind::Backends { idle, .. } if idle == "c"));
        let local = std::fs::read_to_string(dir.0.join(format!("local-{}.jsonl", Local::now().format("%Y-%m-%d")))).unwrap();
        let kept: Vec<Event> = local.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(kept.iter().map(|e| e.kind.name()).collect::<Vec<_>>(), ["screen", "slept"]);
    }

    #[test]
    fn only_the_very_first_start_goes_out_before_a_session() {
        let dir = TestDir(std::env::temp_dir().join(format!("kairos-recorder-{}-first-start", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        let backends = Backends { focus: "x11", idle: "x11", focus_error: None, idle_error: None };
        for held in [["backends"].as_slice(), ["start", "backends"].as_slice()] {
            let mut rec = Recorder::open(&dir.0, status::shared(), false).unwrap();
            rec.started();
            rec.set_backends(&backends);
            let mut sent = Vec::new();
            for f in log_files(&dir.0) {
                load_events_with(&f, |e| sent.push(e.kind.name())).unwrap();
            }
            assert_eq!(sent, ["start"]);
            assert_eq!(rec.held.iter().map(|e| e.kind.name()).collect::<Vec<_>>(), held);
        }
    }

    #[test]
    fn what_kairosd_says_about_itself_outside_a_session_never_sends_the_held_facts_early() {
        use kairos_core::event::Guarded;
        let (mut rec, dir) = recorder("about-itself");
        let reader = |ts: f64, read: u64| {
            let skipped = [("source:exec".to_string(), read), (format!("thread:{read}"), 1)].into_iter().collect();
            let mut e = Event::new(ts, None, Kind::Reader { read, unreadable: 1, skipped, longest_pass: (read == 10).then_some(9) });
            e.harness = Some("codex".into());
            e
        };
        rec.handle(Msg::Event(focus(1000.0, Class::Other)));
        rec.handle(Msg::Event(Event::new(2000.0, None, Kind::Start { version: "v".into(), os: "macos".into() })));
        rec.handle(Msg::Event(Event::new(2001.0, None, Kind::Blocked { folder: Guarded::Documents, blocked: false })));
        rec.handle(Msg::Event(Event::new(2002.0, None, Kind::Blocked { folder: Guarded::Desktop, blocked: true })));
        rec.handle(Msg::Event(Event::new(2005.0, None, Kind::Receipt { token: "t".into() })));
        rec.handle(Msg::Event(Event::new(2010.0, None, Kind::Uploads { failed: 2, since: 1900.0 })));
        rec.handle(Msg::Event(Event::new(2020.0, None, Kind::Uploads { failed: 1, since: 2015.0 })));
        rec.handle(Msg::Event(reader(2100.0, 10)));
        rec.handle(Msg::Event(reader(2200.0, 5)));
        let sent: Vec<&str> = rec.today.events.iter().map(|e| e.kind.name()).collect();
        assert_eq!(sent, ["focus", "focus"], "nothing goes out before a session");

        rec.handle(Msg::Event(focus(3000.0, Class::Editor)));
        let sent: Vec<(f64, &str)> = rec.today.events.iter().skip(2).map(|e| (e.ts, e.kind.name())).collect();
        assert_eq!(
            sent,
            [(3000.0, "start"), (3000.0, "blocked"), (3000.0, "blocked"), (3000.0, "uploads"), (3000.0, "reader"), (3000.0, "focus")]
        );
        let Kind::Uploads { failed, since } = rec.today.events[5].kind else { panic!("not uploads") };
        assert_eq!((failed, since), (3, 1900.0));
        let Kind::Reader { read, unreadable, skipped, longest_pass } = &rec.today.events[6].kind else { panic!("not a reader") };
        assert_eq!((*read, *unreadable, *longest_pass), (15, 2, Some(9)));
        let skipped: Vec<(&str, u64)> = skipped.iter().map(|(k, n)| (k.as_str(), *n)).collect();
        assert_eq!(skipped, [("source:exec", 15), ("thread:10", 1), ("thread:5", 1)]);
        let local = std::fs::read_to_string(dir.0.join(format!("local-{}.jsonl", Local::now().format("%Y-%m-%d")))).unwrap();
        assert_eq!(local.lines().map(|l| serde_json::from_str::<Event>(l).unwrap().kind.name()).collect::<Vec<_>>(), ["receipt"]);

        rec.handle(Msg::Event(Event::new(3050.0, None, Kind::Receipt { token: "u".into() })));
        assert_eq!(rec.today.events.last().map(|e| e.kind.name()), Some("receipt"), "in a session a receipt goes out");
    }

    #[test]
    fn the_end_of_a_turn_from_before_an_update_has_no_folder_path() {
        let mut turns = Turns::default();
        for (project, named) in [(r"\\Users\\Ada L\\game", None), ("ada/game", Some("ada/game"))] {
            turns.note(&Event::new(10.0, Some(project.into()), Kind::AgentStart { session: "s".into() }));
            assert_eq!(turns.end("s", 20.0).unwrap().project.as_deref(), named);
        }
    }

    fn agent(ts: f64, session: &str, kind: &str) -> Event {
        let session = session.to_string();
        let kind = match kind {
            "prompt" => Kind::Prompt { words: 7, pasted: false, model: None, session, shape: None, version: None, via: None, permissions: None, text_hash: None, sent: None, sent_from: None },
            "start" => Kind::AgentStart { session },
            _ => Kind::ReplyDone { session, reply_words: 40, tools: 2, files_changed: 1, model: Some("m".into()), wrote: Vec::new() },
        };
        Event { harness: Some("codex".into()), ..Event::new(ts, Some("o/r".into()), kind) }
    }

    fn logged(dir: &TestDir) -> Vec<Event> {
        let mut out = Vec::new();
        for f in log_files(&dir.0) {
            load_events_with(&f, |e| out.push(e)).unwrap();
        }
        out
    }

    #[test]
    fn a_history_of_agent_heartbeats_sent_again_is_logged_once_and_counts_the_same() {
        use kairos_core::credit::agent_runtime;
        let (mut rec, dir) = recorder("beats");
        let beat = |ts: f64, at: f64, ai_lines| {
            let kind = Kind::AiHeartbeat { at, sent: true, agent: Some("claude-code".into()), path: Some("a.rs".into()), language: None, write: false, ai_lines };
            Event::new(ts, Some("o/r".into()), kind)
        };
        let mut every = vec![focus(900.0, Class::Editor)];
        for minute in 0..30 {
            let ts = 960.0 + f64::from(minute) * 60.0;
            every.push(Event::new(ts, None, Kind::Present { input: None, keys: None, injected: None }));
            match minute {
                3 => every.push(agent(ts + 1.0, "s", "prompt")),
                4 => every.push(agent(ts + 1.0, "s", "start")),
                20 => every.push(agent(ts + 1.0, "s", "reply")),
                _ => {}
            }
            every.extend((0..=minute).map(|n| beat(ts + 2.0, 100.0 + f64::from(n), None)));
        }
        every.push(beat(5000.0, 100.0, Some(4)));
        for e in &every[1..] {
            rec.handle(Msg::Event(e.clone()));
        }
        let kept = logged(&dir);
        let beats: Vec<(f64, Option<i64>)> =
            kept.iter().filter_map(|e| if let Kind::AiHeartbeat { at, ai_lines, .. } = &e.kind { Some((*at, *ai_lines)) } else { None }).collect();
        let once: Vec<(f64, Option<i64>)> = (0..30).map(|n| (100.0 + f64::from(n), None)).chain([(100.0, Some(4))]).collect();
        assert_eq!(beats, once, "and the one that says something new");
        let credit = Rule::CURRENT.apply(&every);
        assert!(!credit.is_empty());
        assert_eq!(Rule::CURRENT.apply(&kept), credit);
        assert_eq!(agent_runtime(&kept), agent_runtime(&every));
    }

    fn turn_ends(events: &[Event]) -> Vec<(f64, &str, usize)> {
        let end = |e: &Event| matches!(e.kind, Kind::ReplyDone { .. });
        events.iter().filter(|e| end(e)).map(|e| (e.ts, e.kind.session().unwrap(), if let Kind::ReplyDone { reply_words, .. } = e.kind { reply_words } else { 0 })).collect()
    }

    fn paused_at(events: &[Event]) -> f64 {
        events.iter().find(|e| matches!(e.kind, Kind::Pause { .. })).unwrap().ts
    }

    #[test]
    fn quitting_is_written_last_even_in_a_pause_and_a_plain_stop_writes_none() {
        let (mut rec, dir) = recorder("quit");
        let quits = || logged(&dir).iter().filter(|e| e.kind == Kind::Quit {}).count();
        let (tx, rx) = std::sync::mpsc::channel();
        rec.handle(Msg::Stop(tx));
        rx.try_recv().unwrap();
        assert_eq!(quits(), 0, "a signal, an update or a shutdown");
        rec.handle(Msg::Pause(now() + 1000.0));
        let (tx, rx) = std::sync::mpsc::channel();
        rec.handle(Msg::Quit(tx));
        rx.try_recv().unwrap();
        assert_eq!(logged(&dir).last().unwrap().kind, Kind::Quit {});
        assert_eq!(quits(), 1);
    }

    #[test]
    fn a_new_name_or_repo_address_found_in_a_pause_goes_out_after_it() {
        let (mut rec, dir) = recorder("repo-paused");
        let (tx, rx) = std::sync::mpsc::channel();
        rec.tell(tx);
        rec.handle(Msg::Pause(now() + 1000.0));
        let url = "https://gitlab.com/ada/game";
        rec.handle(Msg::Event(Event::new(now(), Some("ada/game".into()), Kind::ProjectRepo { url: url.into() })));
        rec.handle(Msg::Event(Event::new(now(), Some("ada/game".into()), Kind::ProjectAlias { from: "game".into() })));
        let renamed = || logged(&dir).iter().any(|e| matches!(&e.kind, Kind::ProjectAlias { from } if from == "game"));
        let sent = || logged(&dir).iter().any(|e| matches!(&e.kind, Kind::ProjectRepo { url: u } if u == url));
        assert!(!sent() && !renamed(), "nothing from the pause");
        assert_eq!(rx.try_iter().count(), 0, "not in the log yet");
        rec.handle(Msg::Resume);
        assert!(sent() && renamed());
        assert_eq!(rx.try_iter().count(), 2);
    }

    #[test]
    fn a_turn_that_ended_in_a_pause_ends_when_the_pause_began_and_says_nothing_else() {
        let (mut rec, dir) = recorder("turn-end");
        let t = now();
        for e in [agent(t - 60.0, "a", "prompt"), agent(t - 59.0, "a", "start"), agent(t - 50.0, "b", "prompt"), agent(t - 40.0, "c", "prompt"), agent(t - 30.0, "c", "done")] {
            rec.handle(Msg::Event(e));
        }
        rec.handle(Msg::Pause(t + 1000.0));
        let before = logged(&dir).len();
        for e in [agent(t + 20.0, "a", "done"), agent(t + 25.0, "c", "prompt"), agent(t + 30.0, "c", "done"), agent(t + 35.0, "new", "prompt"), agent(t + 40.0, "new", "done"), agent(t + 50.0, "b", "done"), agent(t + 60.0, "b", "start")] {
            rec.handle(Msg::Event(e));
        }
        assert_eq!(logged(&dir).len(), before, "nothing is written while paused");
        rec.handle(Msg::Resume);
        let events = logged(&dir);
        let from = paused_at(&events);
        let names: Vec<&str> = events[before..].iter().map(|e| e.kind.name()).collect();
        assert_eq!(names, ["reply_done", "resume"], "b was at work again, c was done before and new began in the pause");
        let end = &events[before];
        assert_eq!((end.ts, end.project.as_deref(), end.harness.as_deref()), (from, Some("o/r"), Some("codex")));
        assert!(matches!(&end.kind, Kind::ReplyDone { session, reply_words: 0, tools: 0, files_changed: 0, model: None, .. } if session == "a"));
        let ran: Vec<_> = kairos_core::credit::agent_turns(&events).into_iter().map(|t| t.0).collect();
        assert_eq!(ran, [(t - 59.0, from)]);
        assert!(events.windows(2).all(|w| w[1].prev == w[0].hash));
        rec.handle(Msg::Event(agent(t + 2000.0, "b", "done")));
        assert_eq!(turn_ends(&logged(&dir)).last(), Some(&(t + 2000.0, "b", 40)));
    }

    #[test]
    fn a_pause_made_longer_or_shorter_still_ends_the_turn_where_it_began() {
        for untils in [[1000.0, 3000.0], [3000.0, 1000.0]] {
            let (mut rec, dir) = recorder(&format!("turn-end-{}", untils[0]));
            let t = now();
            rec.handle(Msg::Event(agent(t - 60.0, "a", "prompt")));
            rec.handle(Msg::Pause(t + untils[0]));
            std::thread::sleep(Duration::from_millis(20));
            rec.handle(Msg::Pause(t + untils[1]));
            rec.handle(Msg::Event(agent(t + 500.0, "a", "done")));
            rec.handle(Msg::Resume);
            let events = logged(&dir);
            assert_eq!(turn_ends(&events), [(paused_at(&events), "a", 0)]);
        }
    }

    #[test]
    fn a_turn_that_ended_in_a_pause_is_not_lost_when_kairosd_restarts_in_it() {
        let (mut rec, dir) = recorder("turn-restart");
        let t = now();
        for s in ["a", "b"] {
            rec.handle(Msg::Event(agent(t - 60.0, s, "prompt")));
        }
        rec.handle(Msg::Pause(t + 1000.0));
        rec.handle(Msg::Event(agent(t + 20.0, "a", "done")));
        rec.handle(Msg::Stop(std::sync::mpsc::channel().0));
        drop(rec);
        let mut rec = Recorder::open(&dir.0, status::shared(), false).unwrap();
        assert!(rec.paused());
        rec.handle(Msg::Event(agent(t + 30.0, "b", "done")));
        rec.handle(Msg::Resume);
        let events = logged(&dir);
        let from = paused_at(&events);
        assert_eq!(turn_ends(&events), [(from, "a", 0), (from, "b", 0)]);
    }

    #[test]
    fn what_an_agent_did_in_a_pause_stays_out_when_it_is_read_after_the_pause() {
        let dir = TestDir(std::env::temp_dir().join(format!("kairos-recorder-{}-read-late", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        std::fs::create_dir_all(&dir.0).unwrap();
        let t = now() - 3000.0;
        let day: String = [agent(t - 60.0, "a", "prompt"), Event::new(t, None, Kind::Pause { until: t + 1000.0 })].iter().map(|e| serde_json::to_string(e).unwrap() + "\n").collect();
        std::fs::write(dir.0.join(format!("events-{}.jsonl", Local::now().date_naive())), day).unwrap();
        let mut rec = Recorder::open(&dir.0, status::shared(), false).unwrap();
        assert!(!rec.paused());
        for e in [agent(t + 100.0, "a", "done"), agent(t + 200.0, "a", "prompt"), agent(t + 300.0, "a", "done"), agent(t + 1100.0, "a", "prompt"), agent(t + 1200.0, "a", "done")] {
            rec.handle(Msg::Event(e));
        }
        let events = logged(&dir);
        let got: Vec<(f64, &str)> = events[2..].iter().map(|e| (e.ts, e.kind.name())).collect();
        assert_eq!(got, [(t, "reply_done"), (t + 1100.0, "prompt"), (t + 1200.0, "reply_done")]);
    }

    #[test]
    fn a_reply_from_just_before_a_pause_is_kept_whole() {
        let (mut rec, dir) = recorder("turn-before");
        let t = now();
        rec.handle(Msg::Event(agent(t - 60.0, "a", "prompt")));
        rec.handle(Msg::Pause(t + 1000.0));
        rec.handle(Msg::Event(agent(t - 1.0, "a", "done")));
        rec.handle(Msg::Resume);
        assert_eq!(turn_ends(&logged(&dir)), [(t - 1.0, "a", 40)]);
    }
}
