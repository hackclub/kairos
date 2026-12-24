//! Desktops that tell which window is in front through a Wayland protocol: COSMIC's own, and
//! wlr-foreign-toplevel-management (labwc, Wayfire and other wlroots compositors). Neither says which process a window
//! belongs to, so `owner` works that out.

use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::Sender;
use std::thread;

use anyhow::{anyhow, Result};
use cosmic_protocols::toplevel_info::v1::client::zcosmic_toplevel_handle_v1::{self, ZcosmicToplevelHandleV1};
use cosmic_protocols::toplevel_info::v1::client::zcosmic_toplevel_info_v1::{self, ZcosmicToplevelInfoV1};
use wayland_client::backend::ObjectId;
use wayland_client::globals::{registry_queue_init, BindError, GlobalListContents};
use wayland_client::protocol::wl_registry;
use wayland_client::{event_created_child, Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1};
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1};
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1};

use super::backend::{absent, running, Running};
use super::owner;
use super::session::{self, SessionEnv};
use crate::platform::Foreground;

pub const COSMIC: &str = "cosmic";
pub const WLR: &str = "wlr-toplevel";

// `activated` in both protocols.
const ACTIVATED: u32 = 2;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Window {
    /// Counted from 1, since protocol ids are handed out again.
    pub id: u64,
    pub app_id: String,
    pub title: String,
}

/// Every window open, in the order they were seen.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Windows {
    pub open: Vec<Window>,
    /// The activated ones, the newest last. More than one while focus moves, or with a second seat.
    active: Vec<u64>,
}

impl Windows {
    pub fn front(&self) -> Option<&Window> {
        let id = self.active.last()?;
        self.open.iter().find(|w| w.id == *id)
    }

    #[cfg(test)]
    pub fn of(front: Window) -> Windows {
        Windows { active: vec![front.id], open: vec![front] }
    }

    fn get(&mut self, id: u64) -> Option<&mut Window> {
        self.open.iter_mut().find(|w| w.id == id)
    }

    fn activated(&mut self, id: u64, state: &[u8]) {
        if !state.as_chunks().0.contains(&ACTIVATED.to_ne_bytes()) {
            self.active.retain(|a| *a != id);
        } else if !self.active.contains(&id) {
            self.active.push(id);
        }
    }

    fn close(&mut self, id: u64) {
        self.open.retain(|w| w.id != id);
        self.active.retain(|a| *a != id);
    }
}

#[derive(Default)]
struct State {
    windows: Windows,
    ids: HashMap<ObjectId, u64>,
    last: u64,
    cosmic: Option<ZcosmicToplevelInfoV1>,
    handles: HashMap<u64, ZcosmicToplevelHandleV1>,
    finished: bool,
}

impl State {
    fn opened(&mut self, handle: ObjectId) -> u64 {
        self.last += 1;
        self.ids.insert(handle, self.last);
        self.windows.open.push(Window { id: self.last, ..Window::default() });
        self.last
    }

    fn window(&mut self, handle: &ObjectId) -> Option<&mut Window> {
        self.windows.get(*self.ids.get(handle)?)
    }

    fn closed(&mut self, handle: &ObjectId) {
        let Some(id) = self.ids.remove(handle) else { return };
        self.windows.close(id);
        if let Some(h) = self.handles.remove(&id) {
            h.destroy();
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for State {
    fn event(s: &mut Self, _: &ZwlrForeignToplevelManagerV1, e: zwlr_foreign_toplevel_manager_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match e {
            zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } => {
                s.opened(toplevel.id());
            }
            zwlr_foreign_toplevel_manager_v1::Event::Finished => s.finished = true,
            _ => {}
        }
    }
    event_created_child!(State, ZwlrForeignToplevelManagerV1, [zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ())]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for State {
    fn event(s: &mut Self, h: &ZwlrForeignToplevelHandleV1, e: zwlr_foreign_toplevel_handle_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        use zwlr_foreign_toplevel_handle_v1::Event;
        match e {
            Event::Title { title } => {
                if let Some(w) = s.window(&h.id()) {
                    w.title = title;
                }
            }
            Event::AppId { app_id } => {
                if let Some(w) = s.window(&h.id()) {
                    w.app_id = app_id;
                }
            }
            Event::State { state } => {
                if let Some(&id) = s.ids.get(&h.id()) {
                    s.windows.activated(id, &state);
                }
            }
            Event::Closed => {
                s.closed(&h.id());
                h.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for State {
    fn event(s: &mut Self, _: &ExtForeignToplevelListV1, e: ext_foreign_toplevel_list_v1::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        match e {
            ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } => {
                let id = s.opened(toplevel.id());
                if let Some(info) = &s.cosmic {
                    let handle = info.get_cosmic_toplevel(&toplevel, qh, id);
                    s.handles.insert(id, handle);
                }
            }
            ext_foreign_toplevel_list_v1::Event::Finished => s.finished = true,
            _ => {}
        }
    }
    event_created_child!(State, ExtForeignToplevelListV1, [ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ())]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for State {
    fn event(s: &mut Self, h: &ExtForeignToplevelHandleV1, e: ext_foreign_toplevel_handle_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        use ext_foreign_toplevel_handle_v1::Event;
        match e {
            Event::Title { title } => {
                if let Some(w) = s.window(&h.id()) {
                    w.title = title;
                }
            }
            Event::AppId { app_id } => {
                if let Some(w) = s.window(&h.id()) {
                    w.app_id = app_id;
                }
            }
            Event::Closed => {
                s.closed(&h.id());
                h.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<ZcosmicToplevelInfoV1, ()> for State {
    fn event(_: &mut Self, _: &ZcosmicToplevelInfoV1, _: zcosmic_toplevel_info_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
    // Only version 1 announces windows itself, and it is never bound.
    event_created_child!(State, ZcosmicToplevelInfoV1, [zcosmic_toplevel_info_v1::EVT_TOPLEVEL_OPCODE => (ZcosmicToplevelHandleV1, 0)]);
}

impl Dispatch<ZcosmicToplevelHandleV1, u64> for State {
    fn event(s: &mut Self, _: &ZcosmicToplevelHandleV1, e: zcosmic_toplevel_handle_v1::Event, id: &u64, _: &Connection, _: &QueueHandle<Self>) {
        if let zcosmic_toplevel_handle_v1::Event::State { state } = e {
            if s.windows.get(*id).is_some() {
                s.windows.activated(*id, &state);
            }
        }
    }
}

type Bind = fn(&mut State, &wayland_client::globals::GlobalList, &QueueHandle<State>) -> Result<()>;

fn missing(e: BindError, what: &str) -> anyhow::Error {
    match e {
        BindError::NotPresent => absent(format!("no {what}")),
        BindError::UnsupportedVersion => anyhow!("this desktop's {what} is too old"),
    }
}

/// These say which process each window belongs to, so their own backends come first and stay the only ones, also while
/// their socket doesn't answer.
fn has_its_own(env: &SessionEnv) -> bool {
    env.hyprland_dir().is_some() || env.sway_socket().is_some() || env.niri_socket().is_some()
}

fn start(env: &SessionEnv, fg: Sender<Option<Foreground>>, name: &'static str, bind: Bind) -> Result<Running> {
    if has_its_own(env) {
        return Err(absent("a desktop with its own backend"));
    }
    let socket = env.wayland_socket().ok_or_else(|| absent("no Wayland display"))?;
    let conn = Connection::from_socket(UnixStream::connect(&socket)?).map_err(|e| anyhow!("no wayland connection: {e}"))?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let mut state = State::default();
    bind(&mut state, &globals, &queue.handle())?;
    // One round for the windows, one for what each of them says about itself.
    for _ in 0..2 {
        queue.roundtrip(&mut state)?;
    }
    // At login the desktop's own socket can come a moment after its Wayland one. By the time it answers, it's there.
    if session::discover().is_some_and(|e| has_its_own(&e)) {
        return Err(absent("a desktop with its own backend"));
    }
    let windows = owner::spawn(env.clone(), socket, state.windows.clone(), fg);
    let (handle, life) = running(name);
    thread::spawn(move || {
        let _life = life;
        let _keep = conn;
        follow(&mut queue, &mut state, &windows);
    });
    Ok(handle)
}

fn follow(queue: &mut EventQueue<State>, state: &mut State, windows: &Sender<Windows>) {
    let mut sent = state.windows.clone();
    while !state.finished && queue.blocking_dispatch(state).is_ok() {
        if state.windows != sent {
            sent.clone_from(&state.windows);
            if windows.send(sent.clone()).is_err() {
                return;
            }
        }
    }
}

pub fn start_cosmic(env: &SessionEnv, fg: Sender<Option<Foreground>>) -> Result<Running> {
    start(env, fg, COSMIC, |state, globals, qh| {
        state.cosmic = Some(globals.bind(qh, 2..=3, ()).map_err(|e| missing(e, "COSMIC window list"))?);
        let _: ExtForeignToplevelListV1 = globals.bind(qh, 1..=1, ()).map_err(|e| missing(e, "window list"))?;
        Ok(())
    })
}

pub fn start_wlr(env: &SessionEnv, fg: Sender<Option<Foreground>>) -> Result<Running> {
    start(env, fg, WLR, |_, globals, qh| {
        let _: ZwlrForeignToplevelManagerV1 = globals.bind(qh, 1..=3, ()).map_err(|e| missing(e, "wlroots window list"))?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn states(s: &[u32]) -> Vec<u8> {
        s.iter().flat_map(|v| v.to_ne_bytes()).collect()
    }

    fn open(ids: &[u64]) -> Windows {
        Windows { open: ids.iter().map(|&id| Window { id, ..Window::default() }).collect(), active: Vec::new() }
    }

    fn front(w: &Windows) -> Option<u64> {
        w.front().map(|w| w.id)
    }

    #[test]
    fn the_window_in_front_is_the_activated_one_whichever_says_so_first() {
        let mut w = open(&[1, 2]);
        w.activated(1, &states(&[0, 2]));
        assert_eq!(front(&w), Some(1));
        // The new one can come before the old one says it lost it.
        w.activated(2, &states(&[2]));
        assert_eq!(front(&w), Some(2));
        w.activated(1, &states(&[0]));
        assert_eq!(front(&w), Some(2));
        w.activated(2, &states(&[]));
        assert_eq!(front(&w), None);
    }

    #[test]
    fn closing_the_window_in_front_leaves_none() {
        let mut w = open(&[1, 2]);
        w.activated(2, &states(&[2]));
        w.close(1);
        assert_eq!(front(&w), Some(2));
        w.close(2);
        assert_eq!((front(&w), w.open.len()), (None, 0));
    }
}
