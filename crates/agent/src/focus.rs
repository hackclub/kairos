use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use kairos_core::alive;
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
/// A tab that hangs is looked at again under another title only this often, and with this many hanging not at all.
const HUNG_AGAIN: Duration = Duration::from_secs(30);
const HUNG_MAX: usize = 4;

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

/// Agents and editors change a window's title while it shows the same thing.
fn same_tab(a: &Foreground, b: &Foreground) -> bool {
    (a.pid, a.window, &a.wclass, &a.sessions) == (b.pid, b.window, &b.wclass, &b.sessions)
}

struct Look<T> {
    fg: Foreground,
    since: Instant,
    answer: Receiver<T>,
}

/// Looks windows up on threads of their own, so one that hangs doesn't keep the windows after it from being seen.
struct Looks<T> {
    slow: Vec<Look<T>>,
}

impl<T: Send + 'static> Looks<T> {
    /// What the window shows, and the title it had then. None while that takes longer than `limit`: the answer is given
    /// the next time the same tab is asked about.
    fn look(&mut self, fg: &Foreground, limit: Duration, run: impl FnOnce() -> T + Send + 'static) -> Option<(T, String)> {
        let mut late = None;
        self.slow.retain(|l| match l.answer.try_recv() {
            Ok(got) => {
                if same_tab(&l.fg, fg) {
                    late = Some((got, l.fg.title.clone()));
                }
                false
            }
            Err(e) => e == TryRecvError::Empty,
        });
        if late.is_some() {
            return late;
        }
        let hung: Vec<&Look<T>> = self.slow.iter().filter(|l| same_tab(&l.fg, fg)).collect();
        if hung.len() >= HUNG_MAX || hung.iter().any(|l| l.fg == *fg || l.since.elapsed() < HUNG_AGAIN) {
            return None;
        }
        let (tx, answer) = mpsc::channel();
        thread::spawn(move || tx.send(run()));
        match answer.recv_timeout(limit) {
            Ok(got) => Some((got, fg.title.clone())),
            Err(_) => {
                self.slow.push(Look { fg: fg.clone(), since: Instant::now(), answer });
                None
            }
        }
    }
}

pub fn spawn(reports: Receiver<Option<Foreground>>, events: Sender<Msg>, watch: Sender<Watch>, browser: Arc<BrowserState>, excluded: Arc<Excluded>, godot: godot::Handle) {
    thread::spawn(move || run(&reports, &events, &watch, &browser, &excluded, godot));
}

fn run(reports: &Receiver<Option<Foreground>>, events: &Sender<Msg>, watch: &Sender<Watch>, browser: &BrowserState, excluded: &Excluded, godot: godot::Handle) {
    let _worker = crate::stuck::worker("focus reader");
    let mut current: Option<Foreground> = None;
    let mut last: Option<Seen> = None;
    let mut recheck = RECHECK;
    let mut looks = Looks { slow: Vec::new() };
    let mut looked: Option<Foreground> = None;
    loop {
        match alive::rest(|| reports.recv_timeout(recheck)) {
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
            if cfg!(windows) { looks.look(fg, LOOK_LIMIT, look) } else { Some((look(), fg.title.clone())) }
        });
        let mut editor = None;
        let state = match (&current, got) {
            // Still in front, so it stays what it was until it can be looked up again.
            (Some(fg), None) if looked.as_ref().is_some_and(|l| same_tab(l, fg)) => {
                if looked.as_ref() != Some(fg) {
                    frames::set_target(None);
                }
                recheck = RECHECK_LOOKING;
                continue;
            }
            (front, None) => {
                if front.is_some() {
                    recheck = RECHECK_LOOKING;
                }
                looked = None;
                frames::set_target(None);
                (Class::Other, None, None, None)
            }
            (None, Some(_)) => unreachable!(),
            (Some(fg), Some(((c, file), title))) => {
                if file == Place::Looking || crate::wsl::looking() {
                    recheck = RECHECK_LOOKING;
                }
                if let Some(dir) = &c.godot_project {
                    godot.saw(dir.clone());
                }
                if let Some(p) = &c.project {
                    frames::note_root(&p.root, &p.id);
                }
                // An answer about an older title says nothing about the file shown now.
                let shown = title == fg.title;
                looked = Some(Foreground { title, ..fg.clone() });
                frames::set_target(shown.then(|| Target {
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
                    (Class::BrowserUnknown, Some(tab)) => (tab.class, tab.project, None, tab.testing),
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

    fn window(pid: u32, title: &str) -> Foreground {
        Foreground { pid, wclass: String::new(), title: title.into(), sessions: Vec::new(), window: 0 }
    }

    #[test]
    fn a_window_whose_look_hangs_does_not_hold_up_the_next_one() {
        let mut looks = Looks { slow: Vec::new() };
        let (hang, hung) = mpsc::channel::<()>();
        let limit = Duration::from_millis(50);
        let stuck = move || {
            let _ = hung.recv();
            1
        };
        assert_eq!(looks.look(&window(1, "a"), limit, stuck), None);
        assert_eq!(looks.look(&window(2, ""), Duration::from_secs(10), || 2), Some((2, String::new())));
        assert_eq!(looks.look(&window(1, "a"), limit, || panic!("looked again while it hangs")), None);
        assert_eq!(looks.look(&window(1, "b"), limit, || panic!("a spinner in the title is no other tab")), None);
        drop(hang);
    }

    #[test]
    fn an_answer_that_comes_late_is_still_used() {
        let mut looks = Looks { slow: Vec::new() };
        let limit = Duration::from_millis(20);
        let slow = || {
            thread::sleep(Duration::from_millis(200));
            1
        };
        assert_eq!(looks.look(&window(1, "a"), limit, slow), None);
        thread::sleep(Duration::from_millis(600));
        assert_eq!(looks.look(&window(1, "b"), limit, || panic!("it has an answer")), Some((1, "a".into())));
        assert_eq!(looks.look(&window(1, "b"), Duration::from_secs(10), || 2), Some((2, "b".into())), "used once");

        assert_eq!(looks.look(&window(1, "a"), limit, slow), None);
        thread::sleep(Duration::from_millis(600));
        assert_eq!(looks.look(&window(2, "a"), Duration::from_secs(10), || 3), Some((3, "a".into())), "another window's isn't");
    }

    #[test]
    fn a_tab_that_goes_on_hanging_takes_only_a_few_threads() {
        let mut looks = Looks { slow: Vec::new() };
        let (hang, hung) = mpsc::channel::<()>();
        let hung = Arc::new(std::sync::Mutex::new(hung));
        for n in 0..10 {
            let hung = hung.clone();
            let _ = looks.look(&window(1, &n.to_string()), Duration::from_millis(5), move || {
                let _ = hung.lock().unwrap().recv();
            });
            looks.slow.iter_mut().for_each(|l| l.since -= HUNG_AGAIN);
        }
        assert_eq!(looks.slow.len(), HUNG_MAX);
        drop(hang);
    }
}
