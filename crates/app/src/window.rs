use std::cell::RefCell;
use std::thread;
use std::time::Duration;

use anyhow::Result;
use chrono::{Days, Local, NaiveDate};
use kairos_core::event::log_files;
use kairos_core::paths;
use slint::{CloseRequestResponse, ComponentHandle, Timer, TimerMode, Weak};

use crate::api::Api;
use crate::data::{self, duration, Day, Log};
use crate::{draw, frames, now, settings, single, tools, view, App, ToolRow};

/// Asks the window that is already open to come to the front, or to close when it isn't from the version in the note: it
/// stays open over an update, and whoever opens Kairos after one gets the installed version.
const SHOW: &str = "app.show";
const LOCK: &str = "app.lock";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const REFRESH: Duration = Duration::from_secs(5);
const WEEK_REFRESH: Duration = Duration::from_secs(60);
/// How often one is taken.
const FRAMES_REFRESH: Duration = Duration::from_secs(30);

#[derive(Default)]
struct State {
    day: Option<Day>,
    /// The day and the last day of the week on screen, when not today.
    date: Option<NaiveDate>,
    week: Option<NaiveDate>,
    lit: Option<usize>,
}

thread_local!(static STATE: RefCell<State> = RefCell::default());

fn today() -> NaiveDate {
    Local::now().date_naive()
}

fn with<T>(f: impl FnOnce(&mut State) -> T) -> T {
    STATE.with_borrow_mut(f)
}

pub fn run() -> Result<()> {
    let mut lock = single::lock(LOCK)?;
    if lock.is_none() {
        single::ask(SHOW, VERSION);
        // One that closes lets go of the lock before it takes the note.
        if single::taken(SHOW, Duration::from_secs(5)) {
            lock = single::lock(LOCK)?;
        }
    }
    let Some(lock) = lock else { return Ok(()) };
    single::asked(SHOW);
    slint::BackendSelector::new().backend_name("winit".into()).renderer_name("software".into()).select()?;
    let app = App::new()?;
    let _ = slint::set_xdg_app_id("kairos");
    app.set_mark(draw::mark(6, [0xff, 0xff, 0xff]));
    // Shows on a light taskbar and on a dark one, like the tray icon on Linux.
    app.set_window_icon(draw::mark(7, [0x7a, 0x70, 0xe6]));

    app.on_step_day({
        let weak = app.as_weak();
        move |n| {
            with(|s| {
                let d = moved(s.date.unwrap_or_else(today), i64::from(n));
                s.date = (d < today()).then_some(d);
                s.lit = None;
            });
            load_day(weak.clone());
        }
    });
    app.on_step_week({
        let weak = app.as_weak();
        move |n| {
            with(|s| {
                let d = moved(s.week.unwrap_or_else(today), i64::from(n) * 7);
                s.week = (d < today()).then_some(d);
            });
            load_week(weak.clone());
        }
    });
    app.on_hover({
        let weak = app.as_weak();
        move |i| {
            with(|s| s.lit = usize::try_from(i).ok());
            if let Some(app) = weak.upgrade() {
                draw_dial(&app);
            }
        }
    });
    settings::wire(&app);
    frames::wire(&app);
    app.window().on_close_requested(|| {
        let _ = slint::quit_event_loop();
        CloseRequestResponse::HideWindow
    });

    load_status(app.as_weak());
    load_day(app.as_weak());
    load_week(app.as_weak());
    load_tools(app.as_weak());
    let (refresh, week, pictures, front) = (Timer::default(), Timer::default(), Timer::default(), Timer::default());
    refresh.start(TimerMode::Repeated, REFRESH, {
        let weak = app.as_weak();
        move || {
            load_status(weak.clone());
            if weak.upgrade().is_some_and(|a| a.get_tab() == 3) {
                settings::load(weak.clone());
            }
            if with(|s| s.date.is_none()) {
                load_day(weak.clone());
            }
        }
    });
    week.start(TimerMode::Repeated, WEEK_REFRESH, {
        let weak = app.as_weak();
        move || {
            if with(|s| s.week.is_none()) {
                load_week(weak.clone());
            }
        }
    });
    pictures.start(TimerMode::Repeated, FRAMES_REFRESH, {
        let weak = app.as_weak();
        move || {
            if weak.upgrade().is_some_and(|a| a.get_tab() == 4 && !a.get_frames_busy()) {
                frames::load(weak.clone());
            }
        }
    });
    front.start(TimerMode::Repeated, Duration::from_millis(300), {
        let weak = app.as_weak();
        let mut lock = Some(lock);
        move || {
            #[cfg(target_os = "macos")]
            if crate::mac::opened_again() {
                crate::open();
            }
            // Still empty while it is being written.
            let Some(version) = single::read(SHOW).filter(|v| !v.is_empty()) else { return };
            let Some(app) = weak.upgrade() else { return };
            if version == VERSION {
                to_front(&app);
            } else {
                let _ = app.hide();
                lock.take();
                let _ = slint::quit_event_loop();
            }
            single::asked(SHOW);
        }
    });
    #[cfg(windows)]
    fit(&app);
    app.show()?;
    slint::run_event_loop_until_quit()?;
    Ok(())
}

/// Windows opens a window at the size it asks for, also when the screen is smaller. Other systems keep it on the screen.
#[cfg(windows)]
fn fit(app: &App) {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETWORKAREA};

    let mut area = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    // SAFETY: the call fills in the RECT it is given.
    let (known, dpi) = unsafe { (SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut area).cast(), 0), GetDpiForSystem()) };
    if known == 0 || dpi == 0 {
        return;
    }
    let logical = |px: i32| px as f32 * 96.0 / dpi as f32;
    let (left, top, w, h) = (logical(area.left), logical(area.top), logical(area.right - area.left), logical(area.bottom - area.top));
    // What the title bar and the borders take.
    let (width, height) = ((w - 16.0).min(1120.0), (h - 40.0).min(740.0));
    app.window().set_size(slint::LogicalSize::new(width, height));
    app.window().set_position(slint::LogicalPosition::new(left + (w - 16.0 - width) / 2.0, top + (h - 40.0 - height) / 2.0));
}

fn moved(d: NaiveDate, by: i64) -> NaiveDate {
    let n = Days::new(by.unsigned_abs());
    if by < 0 { d.checked_sub_days(n) } else { d.checked_add_days(n) }.unwrap_or(d)
}

fn to_front(app: &App) {
    use slint::winit_030::WinitWindowAccessor;

    // A Wayland window can't ask to come forward, but one that opens does.
    #[cfg(target_os = "linux")]
    {
        use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let wayland = app.window().with_winit_window(|w| matches!(w.window_handle().map(|h| h.as_raw()), Ok(RawWindowHandle::Wayland(_))));
        if wayland == Some(true) {
            let _ = app.hide().and_then(|()| app.show());
            return;
        }
    }
    app.window().with_winit_window(|w| {
        w.set_minimized(false);
        w.focus_window();
    });
}

pub fn load_status(weak: Weak<App>) {
    thread::spawn(move || {
        let status = Api::new().and_then(|a| a.status()).ok();
        let has_frames = paths::frames_page(&paths::data_dir()).is_some();
        let _ = weak.upgrade_in_event_loop(move |app| {
            app.set_has_frames(has_frames);
            app.set_trouble(view::trouble(status.as_ref(), now()).unwrap_or_default().into());
            app.set_offline(status.is_none());
            app.set_tracking(view::tracking(status.as_ref(), now()));
        });
    });
}

fn load_day(weak: Weak<App>) {
    let picked = with(|s| s.date);
    thread::spawn(move || {
        let day = data::load(&paths::data_dir(), picked.unwrap_or_else(today), now());
        let _ = weak.upgrade_in_event_loop(move |app| {
            // The person may have moved on while this was read.
            if with(|s| s.date) == picked {
                show_day(&app, day, picked.is_none());
            }
        });
    });
}

fn show_day(app: &App, day: Day, is_today: bool) {
    let same = with(|s| s.day.as_ref() == Some(&day));
    app.set_day(view::day_title(day.date));
    app.set_day_next(!is_today);
    app.set_caption(if is_today { "focus time today".into() } else { day.date.format("%a, %b %-d").to_string().into() });
    app.set_empty(if is_today { "Nothing yet today. Start building and it shows up here." } else { "No focus time that day." }.into());
    if !same {
        app.set_total(duration(day.secs).into());
        app.set_agents(duration(day.agent_secs).into());
        app.set_kinds(view::kinds(&day.work));
        app.set_sessions(view::sessions(&day, app.window().scale_factor()));
        with(|s| s.day = Some(day));
    }
    draw_dial(app);
}

fn draw_dial(app: &App) {
    let cell = (300.0 * app.window().scale_factor() / 25.0).round().max(1.0) as u32;
    with(|s| {
        if let Some(day) = &s.day {
            let lit = s.lit.and_then(|i| view::shown_sessions(day).get(i).map(|s| (s.start, s.end)));
            app.set_dial(draw::dial(day, now(), lit, cell));
        }
    });
}

fn load_week(weak: Weak<App>) {
    let picked = with(|s| s.week);
    thread::spawn(move || {
        let last = picked.unwrap_or_else(today);
        let dates = view::week_days(last);
        let log = Log::read(&paths::data_dir(), dates[0], last);
        let days: Vec<Day> = thread::scope(|sc| {
            let jobs: Vec<_> = dates.iter().map(|d| sc.spawn(|| log.day(*d, now()))).collect();
            jobs.into_iter().filter_map(|j| j.join().ok()).collect()
        });
        let _ = weak.upgrade_in_event_loop(move |app| {
            if with(|s| s.week) != picked {
                return;
            }
            let w = view::week(&days, today());
            app.set_week(view::week_title(last));
            app.set_week_next(picked.is_some());
            app.set_week_caption(if picked.is_none() { "focus time this week" } else { "focus time that week" }.into());
            app.set_week_empty(if picked.is_none() { "No focus time this week yet." } else { "No focus time that week." }.into());
            app.set_week_total(duration(w.secs).into());
            app.set_week_kinds(view::kinds(&w.work));
            app.set_columns(w.columns);
            app.set_projects(w.projects);
        });
    });
}

fn load_tools(weak: Weak<App>) {
    thread::spawn(move || {
        let (ai, editors) = (tools::ai(), tools::editors());
        let (name, fresh) = (device_name(), log_files(&paths::data_dir()).len() <= 1);
        let _ = weak.upgrade_in_event_loop(move |app| {
            app.set_device(name.into());
            app.set_fresh(fresh);
            app.set_found((ai.len() + editors.len()) as i32);
            let row = |name: &str, note: String| ToolRow { name: name.into(), note: note.into() };
            app.set_ai_tools(view::model(ai.iter().map(|t| row(t.name, t.used.map_or_else(String::new, |u| tools::last_used(u, today())))).collect()));
            app.set_editors(view::model(editors.iter().map(|t| row(t.name, "Hackatime plugin added".into())).collect()));
        });
    });
}

fn device_name() -> String {
    kairos_core::pairing::hostname()
}
