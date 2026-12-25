use std::process::Command;
use std::rc::Rc;
use std::thread;
use std::time::Duration;

use anyhow::Result;
use chrono::Local;
use kairos_core::paths;
use slint::winit_030::{winit, EventResult, WinitWindowAccessor};
use slint::{ComponentHandle, PhysicalPosition, Timer, TimerMode, Weak};

use crate::api::{Api, Pause, Status};
use crate::data::{self, duration, Day};
use crate::{draw, now, single, view, Panel};

const REFRESH: Duration = Duration::from_secs(5);
/// Clicking the icon again takes focus from the panel, which closes it, and then opens a new one. This close together it was
/// one click, meant to close it.
const SAME_CLICK: Duration = Duration::from_millis(400);
/// Left by a click on the icon while the panel is still open, where that click didn't take its focus.
const TOGGLE: &str = "panel.toggle";
const MARGIN: i32 = 8;
/// About how big a tray icon is, for desktops that only say where the click was.
const ICON: i32 = 28;

/// Where the tray icon is, in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Anchor {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Anchor {
    /// `x y` or `x y width height`.
    pub fn parse(args: &[String]) -> Option<Anchor> {
        let n: Vec<i32> = args.iter().map_while(|a| a.parse().ok()).collect();
        match n[..] {
            // Desktops that don't say where the click was send zeros.
            [x, y] | [x, y, 0, 0] if (x, y) != (0, 0) => Some(Anchor { x: x - ICON / 2, y: y - ICON / 2, w: ICON, h: ICON }),
            [_, _, 0, 0] => None,
            [x, y, w, h] => Some(Anchor { x, y, w, h }),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

/// Next to the icon, on the side that has room, and all of it on the icon's screen.
fn place(icon: Anchor, screen: Rect, w: i32, h: i32, margin: i32) -> (i32, i32) {
    let (cx, cy) = (icon.x + icon.w / 2, icon.y + icon.h / 2);
    let x = (cx - w / 2).min(screen.x + screen.w - w - margin).max(screen.x + margin);
    let y = if cy > screen.y + screen.h / 2 { icon.y - h - margin } else { icon.y + icon.h + margin };
    (x, y.min(screen.y + screen.h - h - margin).max(screen.y + margin))
}

pub fn run(anchor: Option<Anchor>) -> Result<()> {
    let Some(lock) = single::lock("panel.lock")? else {
        single::ask(TOGGLE);
        return Ok(());
    };
    single::asked(TOGGLE);
    if lock.touched_within(SAME_CLICK) {
        return Ok(());
    }
    select_backend()?;
    let panel = Panel::new()?;
    let api = Api::new()?;
    show(&panel, &data::load(&paths::data_dir(), Local::now().date_naive(), now()), api.status().ok().as_ref());

    let close = {
        let lock = Rc::new(lock);
        move || {
            lock.touch();
            let _ = slint::quit_event_loop();
        }
    };
    panel.on_dismiss(close.clone());
    let toggle = Timer::default();
    toggle.start(TimerMode::Repeated, Duration::from_millis(100), {
        let close = close.clone();
        move || {
            if single::asked(TOGGLE) {
                close();
            }
        }
    });
    panel.on_open({
        let close = close.clone();
        move || {
            if let Ok(me) = std::env::current_exe() {
                let _ = Command::new(me).spawn();
            }
            close();
        }
    });
    panel.on_pause({
        let (weak, api) = (panel.as_weak(), api.clone());
        move |minutes| ask(weak.clone(), api.clone(), move |api| api.pause(if minutes > 0 { Pause::Minutes(minutes as u32) } else { Pause::Tomorrow }))
    });
    panel.on_resume({
        let (weak, api) = (panel.as_weak(), api.clone());
        move || ask(weak.clone(), api.clone(), |api| api.resume())
    });

    panel.show()?;
    let mut had_focus = false;
    panel.window().on_winit_window_event({
        let weak = panel.as_weak();
        move |_, e| {
            match e {
                winit::event::WindowEvent::Focused(true) => had_focus = true,
                winit::event::WindowEvent::Focused(false) if had_focus => close(),
                winit::event::WindowEvent::Resized(size) => {
                    if let (Some(p), Some(a)) = (weak.upgrade(), anchor) {
                        move_to(&p, a, *size);
                    }
                }
                _ => {}
            }
            EventResult::Propagate
        }
    });
    let ready = Timer::default();
    ready.start(TimerMode::SingleShot, Duration::ZERO, {
        let weak = panel.as_weak();
        move || {
            let Some(p) = weak.upgrade() else { return };
            if let (Some(a), Some(size)) = (anchor, p.window().with_winit_window(|w| w.outer_size())) {
                move_to(&p, a, size);
            }
            p.window().with_winit_window(|w| w.focus_window());
        }
    });
    let refresh = Timer::default();
    refresh.start(TimerMode::Repeated, REFRESH, {
        let weak = panel.as_weak();
        move || ask(weak.clone(), api.clone(), |_| Ok(()))
    });
    slint::run_event_loop()?;
    panel.hide()?;
    Ok(())
}

fn move_to(p: &Panel, icon: Anchor, size: winit::dpi::PhysicalSize<u32>) {
    let screen = p.window().with_winit_window(|w| {
        let rect = |m: winit::monitor::MonitorHandle| Rect { x: m.position().x, y: m.position().y, w: m.size().width as i32, h: m.size().height as i32 };
        let all: Vec<Rect> = w.available_monitors().map(rect).collect();
        let (x, y) = (icon.x + icon.w / 2, icon.y + icon.h / 2);
        let on = |r: &Rect| (r.x..r.x + r.w).contains(&x) && (r.y..r.y + r.h).contains(&y);
        all.iter().copied().find(on).or_else(|| all.first().copied())
    });
    if let Some(Some(screen)) = screen {
        let margin = (MARGIN as f32 * p.window().scale_factor()).round() as i32;
        let (x, y) = place(icon, screen, size.width as i32, size.height as i32, margin);
        p.window().set_position(PhysicalPosition::new(x, y));
    }
}

/// Asks kairosd for something off the window's thread, then shows how things are.
fn ask(weak: Weak<Panel>, api: Api, call: impl FnOnce(&Api) -> Result<()> + Send + 'static) {
    thread::spawn(move || {
        if let Err(e) = call(&api) {
            eprintln!("kairos-app: {e:#}");
        }
        let day = data::load(&paths::data_dir(), Local::now().date_naive(), now());
        let status = api.status().ok();
        let _ = weak.upgrade_in_event_loop(move |p| show(&p, &day, status.as_ref()));
    });
}

fn show(p: &Panel, day: &Day, status: Option<&Status>) {
    let paused = status.and_then(|s| s.paused_until).filter(|u| *u > now());
    let live = day.sessions.iter().rev().find(|s| s.live);
    let (now_project, tool) = match (status, paused, live) {
        (None, ..) => ("Kairos isn't running".to_string(), String::new()),
        (_, Some(until), _) => (format!("Paused until {}", view::clock(until)), String::new()),
        (Some(s), ..) if s.username.is_none() || s.token_rejected => ("Not signed in".to_string(), String::new()),
        (.., Some(s)) if s.project.is_some() => {
            (data::short(s.project.as_deref().unwrap_or_default()).to_string(), s.tools.first().cloned().unwrap_or_default())
        }
        _ => ("Tracking".to_string(), String::new()),
    };
    p.set_offline(status.is_none());
    p.set_paused(paused.is_some());
    p.set_tracking(status.is_some() && paused.is_none());
    p.set_now_project(now_project.into());
    p.set_now_tool(tool.into());
    p.set_total(duration(day.secs).into());
    p.set_agents(if day.agent_secs >= 30.0 { duration(day.agent_secs).into() } else { Default::default() });
    p.set_projects(view::panel_projects(day));
    let cell = (112.0 * p.window().scale_factor() / 25.0).round().max(1.0) as u32;
    p.set_dial(draw::dial(day, now(), None, cell));
}

fn select_backend() -> Result<()> {
    let select = slint::BackendSelector::new().backend_name("winit".into()).renderer_name("software".into());
    let select = select.with_winit_window_attributes_hook(|a| {
        #[cfg(windows)]
        let a = winit::platform::windows::WindowAttributesExtWindows::with_skip_taskbar(a, true);
        #[cfg(target_os = "linux")]
        let a = winit::platform::x11::WindowAttributesExtX11::with_x11_window_type(a, vec![winit::platform::x11::WindowType::Utility]);
        a
    });
    #[cfg(target_os = "macos")]
    let select = {
        use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
        let mut events = winit::event_loop::EventLoop::with_user_event();
        events.with_activation_policy(ActivationPolicy::Accessory);
        select.with_winit_event_loop_builder(events)
    };
    // A Wayland app can't say where its window goes. X11 apps can, and nearly every Wayland desktop runs those too.
    #[cfg(target_os = "linux")]
    let select = if std::env::var_os("DISPLAY").is_some() {
        use winit::platform::x11::EventLoopBuilderExtX11;
        let mut events = winit::event_loop::EventLoop::with_user_event();
        events.with_x11();
        select.with_winit_event_loop_builder(events)
    } else {
        select
    };
    Ok(select.select()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: Rect = Rect { x: 0, y: 0, w: 1920, h: 1080 };

    #[test]
    fn it_opens_above_a_taskbar_and_below_a_menu_bar() {
        assert_eq!(place(Anchor { x: 1600, y: 1040, w: 24, h: 40 }, SCREEN, 352, 400, 8), (1436, 632));
        assert_eq!(place(Anchor { x: 1600, y: 0, w: 24, h: 24 }, SCREEN, 352, 400, 8), (1436, 32));
    }

    #[test]
    fn it_stays_on_the_icons_screen() {
        assert_eq!(place(Anchor { x: 1900, y: 1040, w: 24, h: 40 }, SCREEN, 352, 400, 8).0, 1560);
        let left = Rect { x: -1280, y: 0, w: 1280, h: 1024 };
        assert_eq!(place(Anchor { x: -1270, y: 0, w: 24, h: 24 }, left, 352, 400, 8), (-1272, 32));
    }

    #[test]
    fn an_icon_without_a_place_gives_none() {
        let parse = |s: &str| Anchor::parse(&s.split_whitespace().map(String::from).collect::<Vec<_>>());
        assert_eq!(parse("0 0"), None);
        assert_eq!(parse(""), None);
        assert_eq!(parse("0 0 0 0"), None);
        assert_eq!(parse("-5 14 0 0"), Some(Anchor { x: -19, y: 0, w: 28, h: 28 }));
        assert_eq!(parse("1 2 3 4"), Some(Anchor { x: 1, y: 2, w: 3, h: 4 }));
    }
}
