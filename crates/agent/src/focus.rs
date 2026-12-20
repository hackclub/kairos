use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use kairos_core::event::{App, Class, Event, Kind, Testing};

use crate::browser::BrowserState;
use crate::classify::{agent_app, runs_children};
use crate::diag::diag;
use crate::exclusions::Excluded;
use crate::frames::{self, Place, Target};
use crate::platform::{self, Foreground};
use crate::watch::Watch;
use crate::{now, Msg};

const RECHECK: Duration = Duration::from_secs(15);
// An agent or a dev server started in the terminal or editor in front changes its class without changing the window,
// and a desktop agent can switch projects in the same window.
const RECHECK_HOST: Duration = Duration::from_secs(3);
const GODOT_READY_RETRY: Duration = Duration::from_secs(30);

struct GodotAuto {
    data: PathBuf,
    handled: HashSet<PathBuf>,
    not_ready_at: Option<Instant>,
}

impl GodotAuto {
    fn new(data: PathBuf) -> Self {
        Self { data, handled: HashSet::new(), not_ready_at: None }
    }

    fn check(&mut self, dir: &Path) {
        if self.handled.contains(dir) {
            return;
        }
        if self.not_ready_at.is_some_and(|at| at.elapsed() < GODOT_READY_RETRY) {
            return;
        }
        if !kairos_core::godot::ready(&self.data) {
            self.not_ready_at = Some(Instant::now());
            return;
        }
        self.not_ready_at = None;
        match kairos_core::godot::ensure_addon(&self.data, dir) {
            Ok(kairos_core::godot::Outcome::Added) => {
                diag!("kairosd: added Godot Super-Wakatime to {} (starts next time Godot opens it)", dir.display());
                self.handled.insert(dir.to_path_buf());
            }
            Ok(kairos_core::godot::Outcome::AlreadyThere | kairos_core::godot::Outcome::AlreadyRecorded) => {
                self.handled.insert(dir.to_path_buf());
            }
            Ok(kairos_core::godot::Outcome::Unparseable) => {
                diag!("kairosd: skipped {} (project.godot is not a Godot 4 config Kairos can edit safely)", dir.display());
                self.handled.insert(dir.to_path_buf());
            }
            Ok(kairos_core::godot::Outcome::Skipped) => {}
            Err(e) => {
                diag!("kairosd: could not add Godot Super-Wakatime to {}: {e:#}", dir.display());
                self.handled.insert(dir.to_path_buf());
            }
        }
    }
}

pub fn spawn(reports: Receiver<Option<Foreground>>, events: Sender<Msg>, watch: Sender<Watch>, browser: Arc<BrowserState>, excluded: Arc<Excluded>, data: PathBuf) {
    thread::spawn(move || run(&reports, &events, &watch, &browser, &excluded, data));
}

fn run(reports: &Receiver<Option<Foreground>>, events: &Sender<Msg>, watch: &Sender<Watch>, browser: &BrowserState, excluded: &Excluded, data: PathBuf) {
    let mut current: Option<Foreground> = None;
    let mut last: Option<(Class, Option<String>, Option<App>, Option<Testing>)> = None;
    let mut recheck = RECHECK;
    let mut godot = GodotAuto::new(data);
    loop {
        match reports.recv_timeout(recheck) {
            Ok(report) => {
                current = report;
                while let Ok(newer) = reports.try_recv() {
                    current = newer;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        recheck = RECHECK;
        let state = match &current {
            None => {
                frames::set_target(None);
                (Class::Other, None, None, None)
            }
            Some(fg) => {
                let ex = excluded.current();
                let mut c = platform::classify(fg, &ex);
                // While frames are on, a making app is a window of its own class, in the project of the file its title
                // names. A file in an excluded folder leaves it Other, so no frames are taken of it.
                if c.class == Class::Other && frames::making_app(&c.app, &fg.wclass).is_some() {
                    match frames::of_title(&fg.title, &ex) {
                        Place::Excluded => {}
                        Place::Project(p) => (c.class, c.project) = (Class::Making, Some(p)),
                        Place::Unknown => c.class = Class::Making,
                    }
                }
                if let Some(dir) = &c.godot_project {
                    godot.check(dir);
                }
                if let Some(p) = &c.project {
                    frames::note_root(&p.root, &p.id);
                }
                frames::set_target(Some(Target {
                    window: fg.window,
                    pid: fg.pid,
                    name: c.app.clone(),
                    wclass: fg.wclass.clone(),
                    class: c.class,
                    project: c.project.as_ref().map(|p| p.id.clone()),
                    testing: c.testing,
                    since: now(),
                }));
                let app = agent_app(&c.app, &fg.wclass);
                if runs_children(&c.app, &fg.wclass) || matches!(app, Some(App::OpencodeDesktop | App::AntigravityApp)) {
                    recheck = RECHECK_HOST;
                }
                if let Some(p) = &c.project {
                    if watch.send(Watch::Root(p.root.clone(), p.id.clone())).is_err() {
                        return;
                    }
                }
                match (c.class, browser.current(&c.app)) {
                    (Class::BrowserUnknown, Some(tab)) => (tab.class, tab.project, None, (tab.class == Class::Testing).then_some(Testing::Localhost)),
                    (Class::AgentApp, _) => (Class::AgentApp, c.project.map(|p| p.id), app, None),
                    (class, _) => (class, c.project.map(|p| p.id), None, c.testing),
                }
            }
        };
        if last.as_ref() != Some(&state) {
            let e = Event::new(now(), state.1.clone(), Kind::Focus { class: state.0, app: state.2, testing: state.3 });
            if events.send(Msg::Event(e)).is_err() {
                return;
            }
            last = Some(state);
        }
    }
}
