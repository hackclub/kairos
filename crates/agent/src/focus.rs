use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use kairos_core::event::{App, Class, Event, Kind, Testing};

use crate::browser::BrowserState;
use crate::classify::{agent_app, runs_children};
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
const RECHECK_LOOKING: Duration = Duration::from_millis(500);
/// How long a window's processes and project may take to look up on Windows, where a WSL distro's share can hang.
const LOOK_LIMIT: Duration = Duration::from_secs(3);

type Seen = (Class, Option<String>, Option<App>, Option<Testing>);

// `editor` isn't compared, so on its own it makes no event.
fn change(last: &mut Option<Seen>, state: Seen, editor: Option<&str>) -> Option<Event> {
    if last.as_ref() == Some(&state) {
        return None;
    }
    let kind = Kind::Focus { class: state.0, app: state.2, testing: state.3, editor: editor.map(str::to_string) };
    let e = Event::new(now(), state.1.clone(), kind);
    *last = Some(state);
    Some(e)
}

/// Looks windows up on threads of their own, so one that hangs doesn't keep the windows after it from being seen.
struct Looks<T> {
    stuck: Vec<(Foreground, Receiver<T>)>,
}

impl<T: Send + 'static> Looks<T> {
    /// None when it takes longer than `limit`, or an earlier look at the same window still hangs.
    fn look(&mut self, fg: &Foreground, limit: Duration, run: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        self.stuck.retain(|(_, answer)| matches!(answer.try_recv(), Err(TryRecvError::Empty)));
        if self.stuck.iter().any(|(f, _)| f == fg) {
            return None;
        }
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || tx.send(run()));
        let got = rx.recv_timeout(limit).ok();
        if got.is_none() {
            self.stuck.push((fg.clone(), rx));
        }
        got
    }
}

pub fn spawn(reports: Receiver<Option<Foreground>>, events: Sender<Msg>, watch: Sender<Watch>, browser: Arc<BrowserState>, excluded: Arc<Excluded>, godot: godot::Handle) {
    thread::spawn(move || run(&reports, &events, &watch, &browser, &excluded, godot));
}

fn run(reports: &Receiver<Option<Foreground>>, events: &Sender<Msg>, watch: &Sender<Watch>, browser: &BrowserState, excluded: &Excluded, godot: godot::Handle) {
    let mut current: Option<Foreground> = None;
    let mut last: Option<Seen> = None;
    let mut recheck = RECHECK;
    let mut looks = Looks { stuck: Vec::new() };
    let mut looked: Option<Foreground> = None;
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
        let got = current.as_ref().and_then(|fg| {
            let (own, ex) = (fg.clone(), excluded.current());
            let look = move || {
                let mut c = platform::classify(&own, &ex);
                let file = frames::file_of(&mut c, &own, &ex);
                (c, file)
            };
            if cfg!(windows) { looks.look(fg, LOOK_LIMIT, look) } else { Some(look()) }
        });
        let mut editor = None;
        let state = match (&current, got) {
            // Still in front, so it stays what it was until it can be looked up again.
            (Some(fg), None) if looked.as_ref() == Some(fg) => {
                recheck = RECHECK_HOST;
                continue;
            }
            (front, None) => {
                if front.is_some() {
                    recheck = RECHECK_HOST;
                }
                looked = None;
                frames::set_target(None);
                (Class::Other, None, None, None)
            }
            (None, Some(_)) => unreachable!(),
            (Some(fg), Some((c, file))) => {
                looked = Some(fg.clone());
                if file == Place::Looking || crate::wsl::looking() {
                    recheck = RECHECK_LOOKING;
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
                    file,
                    since: now(),
                }));
                let app = agent_app(&c.app, &fg.wclass);
                if c.terminal.has_shell() || runs_children(&c.app, &fg.wclass) || matches!(app, Some(App::OpencodeDesktop | App::AntigravityApp)) || (app == Some(App::T3Code) && c.project.is_none() && !fg.title.is_empty()) {
                    recheck = recheck.min(RECHECK_HOST);
                }
                if let Some(p) = &c.project {
                    if watch.send(Watch::Root(p.root.clone(), p.id.clone())).is_err() {
                        return;
                    }
                }
                match (c.class, browser.current(&c.app)) {
                    (Class::BrowserUnknown, Some(tab)) => (tab.class, tab.project, None, (tab.class == Class::Testing).then_some(Testing::Localhost)),
                    (Class::AgentApp, _) => (Class::AgentApp, c.project.map(|p| p.id), app, None),
                    (class, _) => {
                        editor = c.editor;
                        (class, c.project.map(|p| p.id), None, c.testing)
                    }
                }
            }
        };
        if let Some(e) = change(&mut last, state, editor) {
            if events.send(Msg::Event(e)).is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn another_editor_alone_makes_no_focus_event() {
        let mut last = None;
        let state = |class| (class, None, None, None);
        let first = change(&mut last, state(Class::Editor), Some("code")).unwrap();
        assert!(matches!(first.kind, Kind::Focus { editor: Some(e), .. } if e == "code"));
        assert_eq!(change(&mut last, state(Class::Editor), Some("zed")), None);
        assert_eq!(change(&mut last, state(Class::Editor), None), None);
        assert!(change(&mut last, state(Class::Terminal), None).is_some());
    }

    #[test]
    fn a_window_whose_look_hangs_does_not_hold_up_the_next_one() {
        let fg = |pid: u32| Foreground { pid, wclass: String::new(), title: String::new(), sessions: Vec::new(), window: 0 };
        let mut looks = Looks { stuck: Vec::new() };
        let (hang, hung) = mpsc::channel::<()>();
        let limit = Duration::from_millis(50);
        let stuck = move || {
            let _ = hung.recv();
            1
        };
        assert_eq!(looks.look(&fg(1), limit, stuck), None);
        assert_eq!(looks.look(&fg(2), Duration::from_secs(10), || 2), Some(2));
        assert_eq!(looks.look(&fg(1), limit, || panic!("looked again while it hangs")), None);
        drop(hang);
        while looks.stuck[0].1.try_recv().is_err_and(|e| e == TryRecvError::Empty) {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(looks.look(&fg(1), Duration::from_secs(10), || 3), Some(3));
    }
}
