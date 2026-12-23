use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use kairos_core::event::{App, Class, Event, Kind, Testing};

use crate::browser::BrowserState;
use crate::classify::{agent_app, runs_children, Terminal};
use crate::exclusions::Excluded;
use crate::frames::{self, Place, Target};
use crate::godot;
use crate::platform::{self, Foreground};
use crate::watch::Watch;
use crate::{now, Msg};

const RECHECK: Duration = Duration::from_secs(15);
// An agent or a dev server started in the terminal or editor in front changes its class without changing the window,
// and a desktop agent can switch projects in the same window.
const RECHECK_HOST: Duration = Duration::from_secs(3);

pub fn spawn(reports: Receiver<Option<Foreground>>, events: Sender<Msg>, watch: Sender<Watch>, browser: Arc<BrowserState>, excluded: Arc<Excluded>, godot: godot::Handle) {
    thread::spawn(move || run(&reports, &events, &watch, &browser, &excluded, godot));
}

fn run(reports: &Receiver<Option<Foreground>>, events: &Sender<Msg>, watch: &Sender<Watch>, browser: &BrowserState, excluded: &Excluded, godot: godot::Handle) {
    let mut current: Option<Foreground> = None;
    let mut last: Option<(Class, Option<String>, Option<App>, Option<Testing>)> = None;
    let mut recheck = RECHECK;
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
                if c.class == Class::Other && c.terminal != Terminal::Yes && frames::making_app(&c.app, &fg.wclass).is_some() {
                    match frames::of_title(&fg.title, &ex) {
                        Place::Excluded => {}
                        Place::Project(p) => (c.class, c.project) = (Class::Making, Some(p)),
                        Place::Unknown => c.class = Class::Making,
                    }
                }
                if let Some(dir) = &c.godot_project {
                    godot.saw(dir.clone());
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
                    terminal: c.terminal.has_shell(),
                    since: now(),
                }));
                let app = agent_app(&c.app, &fg.wclass);
                if c.terminal.has_shell() || runs_children(&c.app, &fg.wclass) || matches!(app, Some(App::OpencodeDesktop | App::AntigravityApp)) || (app == Some(App::T3Code) && c.project.is_none() && !fg.title.is_empty()) {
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
