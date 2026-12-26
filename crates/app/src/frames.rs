//! The Frames tab. kairosd answers for the days and does the deleting and moving. The pictures are read from its folder,
//! only those on the screen.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::thread;
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Local, NaiveDate};
use kairos_core::paths;
use slint::{ComponentHandle, Image, Model, SharedString, Timer, TimerMode, VecModel, Weak};

use crate::api::{starting_again, Frame, Frames, FramesDay, NOT_RUNNING};
use crate::pictures::{Job, Loader, Pixels, Size};
use crate::{view, App, Fact, FrameCell, FrameRun};

/// Frames of one app and project with less than this between them are one run.
const RUN_GAP: f64 = 300.0;
/// While kairosd is starting again.
const TRY_AGAIN: Duration = Duration::from_secs(5);
const WATCH_EVERY: Duration = Duration::from_millis(300);
/// kairosd takes up to 64 KB at once, about 970 pictures.
const MOVE_AT_ONCE: usize = 500;
const DELETE_AT_ONCE: usize = 20;

/// Around the frames, in logical pixels.
const HEAD: f32 = 70.0;
const PAD: f32 = 20.0;
const GAP: f32 = 12.0;
const TIME: f32 = 25.0;
const BETWEEN: f32 = 10.0;
const NARROWEST: f32 = 160.0;
/// How far above and below what is on the screen frames are ready.
const AHEAD: f32 = 300.0;

#[derive(Default)]
struct State {
    /// Newest first.
    days: Vec<NaiveDate>,
    /// The day on screen when it was stepped to. Otherwise the newest one.
    stepped: Option<NaiveDate>,
    day: Option<NaiveDate>,
    shown: FramesDay,
    runs: Vec<Range<usize>>,
    grid: Grid,
    picked: HashSet<String>,
    small: HashMap<String, Small>,
    viewing: Option<Viewing>,
    loader: Option<Loader>,
    cells: Rc<VecModel<FrameCell>>,
    heads: Rc<VecModel<FrameRun>>,
    /// The newest question asked, so that a late answer to an older one is left.
    asked: u64,
}

struct Small {
    size: Size,
    image: Image,
}

struct Viewing {
    /// Among the day's pictures.
    at: usize,
    picture: String,
    ready: bool,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::default();
    static WATCH: Timer = Timer::default();
}

fn with<T>(f: impl FnOnce(&mut State) -> T) -> T {
    STATE.with_borrow_mut(f)
}

impl State {
    fn pictures(&self) -> impl Iterator<Item = (&Frame, &str)> {
        self.shown.frames.iter().filter_map(|f| Some((f, f.picture.as_deref()?)))
    }

    fn job(&self, picture: &str, size: Size) -> Option<Job> {
        Some(Job { day: paths::data_dir().join("frames").join(self.day?.to_string()), picture: picture.into(), size })
    }
}

pub fn wire(app: &App) {
    with(|s| {
        app.set_frame_cells(s.cells.clone().into());
        app.set_frame_runs(s.heads.clone().into());
        let weak = app.as_weak();
        s.loader = Some(Loader::new(move |job, px| {
            let _ = weak.upgrade_in_event_loop(move |app| loaded(&app, job, px));
        }));
    });
    let weak = app.as_weak();
    let on = |f: fn(&App)| {
        let weak = weak.clone();
        move || {
            if let Some(app) = weak.upgrade() {
                f(&app);
            }
        }
    };
    app.on_frames_opened(on(|app| {
        draw_grid(app);
        load(app.as_weak());
    }));
    app.on_frames_moved(on(draw_grid));
    app.on_pick_all(on(|app| {
        with(|s| s.picked = s.pictures().map(|(_, h)| h.to_string()).collect());
        show_picked(app);
    }));
    app.on_pick_none(on(|app| {
        with(|s| s.picked.clear());
        show_picked(app);
    }));
    app.on_watch_day(on(|app| {
        open(app, 0);
        play(app);
    }));
    app.on_view_picked(on(|app| {
        let at = with(|s| s.pictures().position(|(_, h)| s.picked.contains(h)));
        open(app, at.unwrap_or(0));
    }));
    app.on_play_or_pause(on(|app| if app.get_playing() { pause(app) } else { play(app) }));
    app.on_close_viewer(on(close));
    app.on_viewer_sized(on(load_large));
    app.on_delete_picked(on(|app| {
        let pictures = with(|s| s.picked.iter().cloned().collect());
        delete(app, pictures);
    }));
    app.on_delete_viewed(on(|app| {
        pause(app);
        let picture = with(|s| s.viewing.as_ref().map(|v| v.picture.clone()));
        delete(app, picture.into_iter().collect());
    }));
    let on = |f: fn(&App, i32)| {
        let weak = weak.clone();
        move |n| {
            if let Some(app) = weak.upgrade() {
                f(&app, n);
            }
        }
    };
    app.on_step_frames(on(step_day));
    app.on_flip_frame(on(|app, i| {
        with(|s| {
            let Some(picture) = s.shown.frames.get(i as usize).and_then(|f| f.picture.clone()) else { return };
            if !s.picked.remove(&picture) {
                s.picked.insert(picture);
            }
        });
        show_picked(app);
    }));
    app.on_view_frame(on(|app, i| {
        let at = with(|s| s.shown.frames.iter().take(i as usize).filter(|f| f.picture.is_some()).count());
        open(app, at);
    }));
    app.on_step_picture(on(|app, by| {
        pause(app);
        let at = with(|s| s.viewing.as_ref().map(|v| v.at)).and_then(|at| at.checked_add_signed(by as isize));
        if let Some(at) = at {
            go(app, at);
        }
    }));
    app.on_go_to_picture(on(|app, at| {
        pause(app);
        go(app, at as usize);
    }));
    app.on_put_in_project({
        let weak = weak.clone();
        move |chosen, typed| {
            if let Some(app) = weak.upgrade() {
                put(&app, chosen, typed.trim());
            }
        }
    });
}

fn step_day(app: &App, n: i32) {
    with(|s| {
        let to = s.day.and_then(|d| neighbour(&s.days, d, n));
        if to.is_some() {
            // Back on the newest one, it follows along to the next day.
            s.stepped = to.filter(|d| s.days.first() != Some(d));
        }
    });
    load(app.as_weak());
}

/// The day with frames before (-1) or after (1) this one. `days` has the newest first.
fn neighbour(days: &[NaiveDate], day: NaiveDate, by: i32) -> Option<NaiveDate> {
    if by < 0 { days.iter().find(|d| **d < day) } else { days.iter().rev().find(|d| **d > day) }.copied()
}

type Loaded = (Vec<NaiveDate>, Option<NaiveDate>, FramesDay);

pub fn load(weak: Weak<App>) {
    let (this, stepped) = with(|s| {
        s.asked += 1;
        (s.asked, s.stepped)
    });
    thread::spawn(move || {
        let ask = || -> Result<Loaded> {
            let kairosd = Frames::new()?;
            let days = kairosd.days()?;
            let day = stepped.filter(|d| days.contains(d)).or(days.first().copied());
            let frames = day.map_or_else(|| Ok(FramesDay::default()), |d| kairosd.day(d))?;
            Ok((days, day, frames))
        };
        let answer = ask();
        let skipped = Frames::new().and_then(|f| f.skipped()).ok().flatten();
        let _ = weak.upgrade_in_event_loop(move |app| {
            if with(|s| s.asked) != this {
                return;
            }
            app.set_frames_busy(false);
            app.set_frames_skipped(skipped.map_or_else(String::new, |f| format!("No frames of {f}: a file with the same name is in a folder you excluded.")).into());
            match answer {
                Ok(answer) => show(&app, answer),
                Err(e) if with(|s| s.day.is_none()) && e.to_string() == NOT_RUNNING && starting_again(None) => {
                    let weak = app.as_weak();
                    Timer::single_shot(TRY_AGAIN, move || {
                        if weak.upgrade().is_some_and(|a| a.get_tab() == 4 && !a.get_frames_busy()) {
                            load(weak);
                        }
                    });
                }
                Err(e) if with(|s| s.day.is_none()) => app.set_frames_empty(format!("Couldn't load your frames: {e}").into()),
                // What is on the screen is still right.
                Err(_) => {}
            }
        });
    });
}

fn show(app: &App, (days, day, shown): Loaded) {
    let today = Local::now().date_naive();
    let (new_day, same) = with(|s| (s.day != day, s.day == day && s.shown == shown));
    let is_today = day.is_none_or(|d| d == today);
    app.set_frames_day(view::day_title(day.unwrap_or(today)));
    app.set_frames_prev(day.is_some_and(|d| neighbour(&days, d, -1).is_some()));
    app.set_frames_next(day.is_some_and(|d| neighbour(&days, d, 1).is_some()));
    app.set_frames_empty(match () {
        () if !shown.frames.is_empty() => "".into(),
        () if is_today => "Open an app you make things in, like Krita, Blender or KiCad, and a picture shows up here every 30 seconds.".into(),
        () => "No frames that day.".into(),
    });
    let pictures = shown.frames.iter().filter(|f| f.picture.is_some()).count();
    app.set_frames_caption(match (pictures, is_today) {
        (1, true) => "picture today",
        (_, true) => "pictures today",
        (1, false) => "picture that day",
        (_, false) => "pictures that day",
    }.into());
    with(|s| s.days = days);
    if same {
        return;
    }

    let projects = shown.projects.clone();
    let before = with(|s| s.shown.projects.clone());
    with(|s| {
        s.day = day;
        s.runs = runs(&shown.frames);
        s.shown = shown;
        let there: HashSet<String> = s.pictures().map(|(_, h)| h.to_string()).collect();
        s.picked.retain(|h| !new_day && there.contains(h));
        s.grid = Grid::default();
    });
    app.set_frames_count(pictures as i32);
    with(|s| {
        app.set_frames_apps(s.shown.frames.iter().map(|f| &f.app).collect::<HashSet<_>>().len() as i32);
        app.set_frames_shared(s.pictures().filter(|(f, _)| f.shared).count() as i32);
    });
    if projects != before {
        let all: Vec<Option<&str>> = projects.iter().map(|p| Some(p.as_str())).collect();
        let chosen = usize::try_from(app.get_chosen_project()).ok();
        let typing = chosen.is_some_and(|i| i >= before.len());
        let still = chosen.and_then(|i| before.get(i)).and_then(|was| projects.iter().position(|p| p == was));
        app.set_frame_projects(view::model(projects.iter().map(|p| view::project_name(p, &all).into()).collect()));
        app.set_chosen_project(if typing { projects.len() as i32 } else { still.map_or(-1, |i| i as i32) });
    }
    if new_day {
        app.set_frames_trouble("".into());
        app.invoke_scroll_to_top();
    }
    // A question about deleting stays up when a new frame comes in.
    if with(|s| s.picked.len()) as i32 != app.get_picked_count() {
        app.set_confirming(false);
    }
    app.set_picked_count(with(|s| s.picked.len()) as i32);
    draw_grid(app);

    // The one open in the viewer may have gone, or moved.
    let viewing = with(|s| {
        let v = s.viewing.as_ref()?;
        let pictures: Vec<&str> = s.pictures().map(|(_, h)| h).collect();
        Some(if pictures.get(v.at) == Some(&v.picture.as_str()) { v.at } else { pictures.iter().position(|h| *h == v.picture).unwrap_or(v.at.min(pictures.len().saturating_sub(1))) })
    });
    match viewing {
        Some(_) if pictures == 0 => close(app),
        Some(at) => go(app, at),
        None => {}
    }
}

/// Frames next to each other of the same app and project, at most a few minutes apart, make a run.
fn runs(frames: &[Frame]) -> Vec<Range<usize>> {
    let mut out: Vec<Range<usize>> = Vec::new();
    for (i, f) in frames.iter().enumerate() {
        let last = i.checked_sub(1).map(|p| &frames[p]);
        match out.last_mut() {
            Some(run) if last.is_some_and(|l| l.app == f.app && l.project == f.project && f.ts - l.ts <= RUN_GAP) => run.end = i + 1,
            _ => out.push(i..i + 1),
        }
    }
    out
}

/// Where every frame of the day goes, in logical pixels.
#[derive(Debug, Default, PartialEq)]
struct Grid {
    width: f32,
    across: usize,
    /// A picture's width and height.
    cell: (f32, f32),
    /// Top and height.
    runs: Vec<(f32, f32)>,
    cells: Vec<(f32, f32)>,
    height: f32,
}

impl Grid {
    fn new(runs: &[Range<usize>], width: f32) -> Grid {
        let inner = (width - 2.0 * PAD).max(NARROWEST);
        let across = ((inner + GAP) / (NARROWEST + GAP)).floor() as usize;
        let w = ((inner + GAP) / across as f32 - GAP).floor();
        let cell = (w, (w * 10.0 / 16.0).round());
        let mut g = Grid { width, across, cell, runs: Vec::new(), cells: Vec::new(), height: 0.0 };
        for run in runs {
            let top = g.height;
            let at = |i: usize| (PAD + (i % across) as f32 * (w + GAP), top + HEAD + (i / across) as f32 * g.pitch());
            let cells: Vec<(f32, f32)> = (0..run.len()).map(at).collect();
            let height = HEAD + run.len().div_ceil(across) as f32 * g.pitch() - GAP + PAD;
            g.cells.extend(cells);
            g.runs.push((top, height));
            g.height += height + BETWEEN;
        }
        g
    }

    /// From one row to the next.
    fn pitch(&self) -> f32 {
        self.cell.1 + TIME + GAP
    }

    fn cells_in(&self, from: f32, to: f32) -> Range<usize> {
        let first = self.cells.partition_point(|c| c.1 + self.pitch() <= from);
        first..self.cells.partition_point(|c| c.1 < to).max(first)
    }

    fn runs_in(&self, from: f32, to: f32) -> Range<usize> {
        let first = self.runs.partition_point(|r| r.0 + r.1 <= from);
        first..self.runs.partition_point(|r| r.0 < to).max(first)
    }

    /// At most this many cells and runs are ever in a window this high.
    fn most_in(&self, height: f32) -> (usize, usize) {
        let rows = |of: f32| (height / of).ceil() as usize + 1;
        (rows(self.pitch()) * self.across, rows(HEAD + self.pitch() + PAD - GAP + BETWEEN))
    }
}

fn clock(ts: f64) -> String {
    DateTime::from_timestamp(ts as i64, 0).map_or_else(String::new, |t| t.with_timezone(&Local).format("%H:%M:%S").to_string())
}

/// The app as its program is called, with a capital.
fn app_name(app: &str) -> String {
    app.chars().take(1).flat_map(char::to_uppercase).chain(app.chars().skip(1)).collect()
}

fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Puts the frames near the screen into as few elements as fit there. A frame keeps its element while it is on the screen,
/// so scrolling moves no focus.
fn draw_grid(app: &App) {
    let (width, height, scale) = (app.get_frames_width(), app.get_frames_visible(), app.window().scale_factor());
    if app.get_tab() != 4 || width <= 0.0 {
        return;
    }
    let new = with(|s| {
        let new = s.grid.width != width;
        if new {
            s.grid = Grid::new(&s.runs, width);
        }
        new.then(|| (s.grid.cell, s.grid.height))
    });
    if let Some(((w, h), all)) = new {
        app.set_frame_width(w);
        app.set_frame_height(h);
        app.set_frames_height(all);
    }
    let top = app.get_frames_top();
    let (from, to) = (top - AHEAD, top + height + AHEAD);
    with(|s| {
        let projects: Vec<Option<&str>> = s.runs.iter().map(|r| s.shown.frames[r.start].project.as_deref()).collect();
        let (most_cells, most_runs) = s.grid.most_in(to - from);
        let near = s.grid.cells_in(from, to);
        let size = Size::Fill((s.grid.cell.0 * scale).round() as u32, (s.grid.cell.1 * scale).round() as u32);

        let kept: HashSet<&str> = s.shown.frames[near.clone()].iter().filter_map(|f| f.picture.as_deref()).collect();
        s.small.retain(|h, _| kept.contains(h.as_str()));
        let mut missing: Vec<usize> = near.clone().filter(|i| s.shown.frames[*i].picture.as_ref().is_some_and(|h| s.small.get(h).is_none_or(|p| p.size != size))).collect();
        let seen = s.grid.cells_in(top, top + height);
        missing.sort_by_key(|i| !seen.contains(i));
        let jobs = missing.iter().filter_map(|i| s.job(s.shown.frames[*i].picture.as_deref()?, size)).collect();
        if let Some(l) = &s.loader {
            l.rest(jobs);
        }

        let mut cells = vec![FrameCell::default(); most_cells];
        for i in near {
            let (f, (x, y)) = (&s.shown.frames[i], s.grid.cells[i]);
            cells[i % most_cells] = FrameCell {
                shown: true,
                id: i as i32,
                x,
                y,
                time: clock(f.ts).into(),
                picture: f.picture.is_some(),
                picked: f.picture.as_ref().is_some_and(|h| s.picked.contains(h)),
                small: f.picture.as_ref().and_then(|h| s.small.get(h)).map(|p| p.image.clone()).unwrap_or_default(),
            };
        }
        fill(&s.cells, cells);

        let mut heads = vec![FrameRun::default(); most_runs];
        for r in s.grid.runs_in(from, to) {
            let ((y, height), run) = (s.grid.runs[r], &s.shown.frames[s.runs[r].clone()]);
            let (first, last) = (view::clock(run[0].ts), view::clock(run[run.len() - 1].ts));
            let n = run.iter().filter(|f| f.picture.is_some()).count();
            // Only the part near the screen: a day's card can be higher than can be drawn.
            let (start, end) = (y.max(from), (y + height).min(to));
            heads[r % most_runs] = FrameRun {
                shown: true,
                y,
                card_y: start,
                card_height: end - start,
                app: app_name(&run[0].app).into(),
                project: run[0].project.as_deref().map_or("No project", |p| view::project_name(p, &projects)).into(),
                shared: run[0].shared,
                facts: format!("{}, {}", if first == last { first.to_string() } else { format!("{first} to {last}") }, count(n, "picture", "pictures")).into(),
            };
        }
        fill(&s.heads, heads);
    });
}

/// Setting a row makes its element draw again, so only those that changed.
fn fill<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    if model.row_count() != rows.len() {
        return model.set_vec(rows);
    }
    for (i, row) in rows.into_iter().enumerate() {
        if model.row_data(i).as_ref() != Some(&row) {
            model.set_row_data(i, row);
        }
    }
}

fn loaded(app: &App, job: Job, px: Option<Pixels>) {
    match job.size {
        Size::Fill(..) => {
            let Some(px) = px else { return };
            let image = Image::from_rgb8(px);
            with(|s| {
                if s.job(&job.picture, job.size).as_ref() != Some(&job) {
                    return;
                }
                let mut near = false;
                for i in 0..s.cells.row_count() {
                    let Some(cell) = s.cells.row_data(i).filter(|c| c.shown) else { continue };
                    if s.shown.frames.get(cell.id as usize).and_then(|f| f.picture.as_ref()) == Some(&job.picture) {
                        near = true;
                        s.cells.set_row_data(i, FrameCell { small: image.clone(), ..cell });
                    }
                }
                if near {
                    s.small.insert(job.picture, Small { size: job.size, image });
                }
            });
        }
        Size::Within(..) => {
            let current = with(|s| s.viewing.as_mut().filter(|v| v.picture == job.picture).map(|v| v.ready = true).is_some());
            if current {
                app.set_large(px.map(Image::from_rgb8).unwrap_or_default());
            }
        }
    }
}

fn show_picked(app: &App) {
    app.set_picked_count(with(|s| s.picked.len()) as i32);
    app.set_confirming(false);
    draw_grid(app);
}

fn open(app: &App, at: usize) {
    app.set_large(Image::default());
    app.set_frames_trouble("".into());
    with(|s| s.viewing = Some(Viewing { at, picture: String::new(), ready: false }));
    go(app, at);
    app.set_viewing(with(|s| s.viewing.is_some()));
}

fn close(app: &App) {
    pause(app);
    with(|s| s.viewing = None);
    app.set_viewing(false);
    app.set_large(Image::default());
}

/// Shows the day's picture number `at` in the viewer.
fn go(app: &App, at: usize) {
    let shown = with(|s| {
        let all = s.pictures().count();
        let (f, picture) = s.pictures().nth(at).map(|(f, h)| (f.clone(), h.to_string()))?;
        let projects: Vec<Option<&str>> = s.shown.frames.iter().map(|f| f.project.as_deref()).collect();
        let project = f.project.as_deref().map_or("none".to_string(), |p| view::project_name(p, &projects).to_string());
        let v = s.viewing.as_mut()?;
        v.at = at;
        let new = v.picture != picture;
        v.picture = picture;
        v.ready &= !new;
        Some((f, project, all, s.day?, new))
    });
    let Some((f, project, all, day, new)) = shown else { return };
    app.set_viewer_title(format!("{}, {}  {}", day_name(day, Local::now().date_naive()), clock(f.ts), app_name(&f.app)).into());
    app.set_viewer_facts(view::model(facts(&f, &project).into_iter().map(|(name, value)| Fact { name: name.into(), value }).collect()));
    app.set_viewer_at(at as i32);
    app.set_viewer_count(all as i32);
    if new {
        app.set_confirming(false);
        load_large(app);
    }
}

fn load_large(app: &App) {
    let scale = app.window().scale_factor();
    let px = |n: f32| (n * scale).round().max(1.0) as u32;
    let size = Size::Within(px(app.get_large_width()), px(app.get_large_height()));
    with(|s| {
        let job = s.viewing.as_ref().and_then(|v| s.job(&v.picture, size));
        if let (Some(l), Some(job)) = (&s.loader, job) {
            l.first(job);
        }
    });
}

fn day_name(day: NaiveDate, today: NaiveDate) -> String {
    match (today - day).num_days() {
        0 => "Today".into(),
        1 => "Yesterday".into(),
        _ => day.format("%a, %b %-d").to_string(),
    }
}

fn facts(f: &Frame, project: &str) -> Vec<(&'static str, SharedString)> {
    let mut out = vec![("Project", project.into())];
    out.extend(f.front.map(|s| ("In front", format!("{} s", s.round()).into())));
    out.extend(f.change.map(|c| ("Changed", format!("{}%", (c * 100.0).round()).into())));
    out.extend(f.shared.then(|| ("Shared", "yes".into())));
    out
}

fn play(app: &App) {
    let (at, all) = (app.get_viewer_at(), app.get_viewer_count());
    if at >= all - 1 {
        go(app, 0);
    }
    app.set_playing(true);
    let weak = app.as_weak();
    WATCH.with(|t| {
        t.start(TimerMode::Repeated, WATCH_EVERY, move || {
            let Some(app) = weak.upgrade() else { return };
            let Some((at, ready)) = with(|s| s.viewing.as_ref().map(|v| (v.at, v.ready))) else { return };
            match at + 1 < app.get_viewer_count() as usize {
                true if ready => go(&app, at + 1),
                true => {}
                false => pause(&app),
            }
        });
    });
}

fn pause(app: &App) {
    WATCH.with(Timer::stop);
    app.set_playing(false);
}

/// Asks kairosd for a change off the window's thread, then shows the day as it is.
fn change(app: &App, call: impl FnOnce(&Frames, NaiveDate) -> Result<()> + Send + 'static, trouble: impl FnOnce(String) -> String + Send + 'static) {
    let Some(day) = with(|s| {
        // An answer on its way is from before the change.
        s.asked += 1;
        s.day
    }) else {
        return;
    };
    app.set_frames_trouble("".into());
    app.set_confirming(false);
    app.set_frames_busy(true);
    let weak = app.as_weak();
    thread::spawn(move || {
        let done = Frames::new().and_then(|f| call(&f, day));
        let _ = weak.upgrade_in_event_loop(move |app| {
            if let Err(e) = done {
                app.set_frames_trouble(trouble(e.to_string()).into());
            }
            draw_grid(&app);
            load(app.as_weak());
        });
    });
}

/// The number of picked ones goes down as they are done, and what is left stays picked if it stops.
fn done(weak: &Weak<App>, pictures: &[String]) {
    let pictures = pictures.to_vec();
    let _ = weak.upgrade_in_event_loop(move |app| {
        let left = with(|s| {
            s.picked.retain(|h| !pictures.contains(h));
            s.picked.len()
        });
        app.set_picked_count(left as i32);
    });
}

fn delete(app: &App, pictures: Vec<String>) {
    let what = if pictures.len() == 1 { "it" } else { "them" };
    let weak = app.as_weak();
    change(
        app,
        move |kairosd, day| {
            pictures.chunks(DELETE_AT_ONCE).try_for_each(|some| {
                some.iter().try_for_each(|p| kairosd.delete(day, p))?;
                done(&weak, some);
                Ok(())
            })
        },
        move |e| format!("Couldn't delete {what}: {e}"),
    );
}

/// `chosen` is the project's place in the list, or past its end when its name was typed.
fn put(app: &App, chosen: i32, typed: &str) {
    let (project, pictures) = with(|s| {
        let project = usize::try_from(chosen).ok().and_then(|i| s.shown.projects.get(i).cloned()).unwrap_or_else(|| typed.to_string());
        let mut seen = HashSet::new();
        let pictures: Vec<String> = s.pictures().filter(|(_, h)| s.picked.contains(*h) && seen.insert(*h)).map(|(_, h)| h.to_string()).collect();
        (project, pictures)
    });
    if project.is_empty() || pictures.is_empty() {
        return;
    }
    app.set_chosen_project(-1);
    let (weak, name) = (app.as_weak(), project.clone());
    change(
        app,
        move |kairosd, day| {
            pictures.chunks(MOVE_AT_ONCE).try_for_each(|some| {
                kairosd.put(day, some, &project)?;
                done(&weak, some);
                Ok(())
            })
        },
        move |e| format!("Couldn't put them in {name}: {e}"),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(ts: f64, app: &str, project: Option<&str>) -> Frame {
        Frame { ts, app: app.into(), picture: Some(ts.to_string()), project: project.map(Into::into), shared: false, change: None, front: None }
    }

    #[test]
    fn another_app_or_project_or_a_break_starts_a_run() {
        let all = [
            frame(0.0, "krita", None),
            frame(30.0, "krita", None),
            frame(330.0, "krita", None),
            frame(631.0, "krita", None),
            frame(660.0, "krita", Some("ada/ship")),
            frame(690.0, "blender", Some("ada/ship")),
        ];
        assert_eq!(runs(&all), [0..3, 3..4, 4..5, 5..6]);
        assert!(runs(&[]).is_empty());
    }

    #[test]
    fn a_long_day_only_needs_what_is_near_the_screen() {
        let runs = [0..2000, 2000..2001, 2001..2880];
        for width in [396.0, 656.0, 1400.0] {
            let g = Grid::new(&runs, width);
            assert!(g.cell.0 >= NARROWEST && g.cells.iter().all(|c| c.0 >= PAD && c.0 + g.cell.0 <= width - PAD));
            assert_eq!(g.cells.len(), 2880);
            let height = 1200.0;
            let (most_cells, most_runs) = g.most_in(height);
            assert!(most_cells < 100, "{most_cells}");
            let mut top = -300.0;
            while top < g.height {
                let (cells, near) = (g.cells_in(top, top + height), g.runs_in(top, top + height));
                assert!(cells.len() <= most_cells && near.len() <= most_runs, "each has an element of its own at {top}");
                assert!(g.cells.iter().enumerate().all(|(i, c)| cells.contains(&i) || c.1 + g.cell.1 + TIME <= top || c.1 >= top + height));
                top += 517.0;
            }
        }
    }

    #[test]
    fn steps_go_to_days_that_have_frames() {
        let d = |n| NaiveDate::from_ymd_opt(2026, 12, n).unwrap();
        let days = [d(20), d(14), d(3)];
        assert_eq!([neighbour(&days, d(14), -1), neighbour(&days, d(14), 1)], [Some(d(3)), Some(d(20))]);
        assert_eq!([neighbour(&days, d(3), -1), neighbour(&days, d(20), 1)], [None, None]);
    }

    #[test]
    fn the_viewer_only_has_facts_that_are_known() {
        let f = Frame { front: Some(29.6), change: Some(0.123), shared: true, ..frame(0.0, "krita", None) };
        assert_eq!(facts(&f, "none").iter().map(|(n, v)| format!("{n} {v}")).collect::<Vec<_>>(), ["Project none", "In front 30 s", "Changed 12%", "Shared yes"]);
        assert_eq!(facts(&frame(0.0, "krita", None), "ship").len(), 1);
    }
}
