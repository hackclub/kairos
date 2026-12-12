use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use kairos_core::event::{App, Class, Event, Kind, Testing};

use crate::browser::BrowserState;
use crate::classify::{agent_app, is_opencode_desktop, runs_children, Classified};
use crate::exclusions::Excluded;
use crate::platform::{self, Foreground};
use crate::watch::Watch;
use crate::{now, Msg};

const RECHECK: Duration = Duration::from_secs(15);
// An agent or a dev server started in the terminal or editor in front changes its class without changing the window,
// and OpenCode desktop changes project when another tab opens.
const RECHECK_HOST: Duration = Duration::from_secs(3);

fn watch_of(c: &Classified) -> Option<Watch> {
    let p = c.project.as_ref()?;
    let (root, id) = (p.root.clone(), p.id.clone());
    Some(if c.loose { Watch::Seen(root, id) } else { Watch::Root(root, id) })
}

pub fn spawn(reports: Receiver<Option<Foreground>>, events: Sender<Msg>, watch: Sender<Watch>, browser: Arc<BrowserState>, excluded: Arc<Excluded>) {
    thread::spawn(move || run(&reports, &events, &watch, &browser, &excluded));
}

fn run(reports: &Receiver<Option<Foreground>>, events: &Sender<Msg>, watch: &Sender<Watch>, browser: &BrowserState, excluded: &Excluded) {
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
            None => (Class::Other, None, None, None),
            Some(fg) => {
                let c = platform::classify(fg, &excluded.current());
                if runs_children(&c.app, &fg.wclass) || is_opencode_desktop(&c.app, &fg.wclass) {
                    recheck = RECHECK_HOST;
                }
                if let Some(msg) = watch_of(&c) {
                    if watch.send(msg).is_err() {
                        return;
                    }
                }
                match (c.class, browser.current(&c.app)) {
                    (Class::BrowserUnknown, Some(tab)) => (tab.class, tab.project, None, (tab.class == Class::Testing).then_some(Testing::Localhost)),
                    (Class::AgentApp, _) => (Class::AgentApp, c.project.map(|p| p.id), agent_app(&c.app, &fg.wclass), None),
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

#[cfg(test)]
mod tests {
    use super::*;
    use kairos_core::project::Project;

    fn classified(project: bool, loose: bool) -> Classified {
        let project = project.then(|| Project { id: "scratch".into(), root: "/home/ada/scratch".into() });
        Classified { class: Class::AgentTerminal, project, app: String::new(), testing: None, loose }
    }

    #[test]
    fn a_plain_folder_an_agent_runs_in_is_noted_not_watched() {
        assert!(matches!(watch_of(&classified(true, true)), Some(Watch::Seen(root, id)) if root.ends_with("scratch") && id == "scratch"));
        assert!(matches!(watch_of(&classified(true, false)), Some(Watch::Root(..))));
        assert!(watch_of(&classified(false, false)).is_none());
    }
}
