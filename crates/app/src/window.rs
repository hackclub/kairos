use std::cell::RefCell;
use std::thread;
use std::time::Duration;

use anyhow::Result;
use chrono::{Days, Local, NaiveDate};
use kairos_core::paths;
use slint::{CloseRequestResponse, ComponentHandle, Timer, TimerMode, Weak};

use crate::data::{self, duration, Day};
use crate::{draw, now, single, tools, view, App, ToolRow};

/// Asks the window that is already open to come to the front.
const SHOW: &str = "app.show";
const REFRESH: Duration = Duration::from_secs(5);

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
    let Some(_lock) = single::lock("app.lock")? else {
        single::ask(SHOW);
        return Ok(());
    };
    single::asked(SHOW);
    slint::BackendSelector::new().backend_name("winit".into()).renderer_name("software".into()).select()?;
    let app = App::new()?;
    let _ = slint::set_xdg_app_id("kairos");
    app.set_mark(draw::mark(6, [0xff, 0xff, 0xff]));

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
    app.window().on_close_requested(|| {
        let _ = slint::quit_event_loop();
        CloseRequestResponse::HideWindow
    });

    load_day(app.as_weak());
    load_week(app.as_weak());
    load_tools(app.as_weak());
    let (refresh, front) = (Timer::default(), Timer::default());
    refresh.start(TimerMode::Repeated, REFRESH, {
        let weak = app.as_weak();
        move || {
            if with(|s| s.date.is_none()) {
                load_day(weak.clone());
            }
        }
    });
    front.start(TimerMode::Repeated, Duration::from_millis(300), {
        let weak = app.as_weak();
        move || {
            if single::asked(SHOW) {
                if let Some(app) = weak.upgrade() {
                    to_front(&app);
                }
            }
        }
    });
    app.run()?;
    Ok(())
}

fn moved(d: NaiveDate, by: i64) -> NaiveDate {
    let n = Days::new(by.unsigned_abs());
    if by < 0 { d.checked_sub_days(n) } else { d.checked_add_days(n) }.unwrap_or(d)
}

fn to_front(app: &App) {
    use slint::winit_030::WinitWindowAccessor;
    app.window().with_winit_window(|w| {
        w.set_minimized(false);
        w.focus_window();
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
        let dir = paths::data_dir();
        let days: Vec<Day> = thread::scope(|sc| {
            let jobs: Vec<_> = view::week_days(last).into_iter().map(|d| sc.spawn({ let dir = &dir; move || data::load(dir, d, now()) })).collect();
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
        let name = device_name();
        let _ = weak.upgrade_in_event_loop(move |app| {
            app.set_device(name.into());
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
