//! Frames, experimental and opt-in. Every 30 seconds while a making app (Blender, Krita, KiCad, ...) or the person's own
//! program is the window in front and there was input, kairosd keeps a small picture of that window's own content in
//! the frames folder on this computer, with where the pointer went over it. The log gets the picture's blake3, how much
//! the window changed and the pointer counts, never the picture.

pub mod page;
mod place;
mod share;

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use anyhow::Result;
use chrono::{Local, NaiveDate, TimeZone};
use kairos_core::account::{self, Account};
use kairos_core::event::{Class, Event, Kind, Pointer, Testing, GRID_H, GRID_W};
use kairos_core::exclude::Exclusions;
use kairos_core::paths::frames_kept;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};

use place::of_title;
pub use place::{known_projects, note_root, Place};

use crate::classify::{is_browser, is_one_of, is_terminal, normalize, titles_matter, Classified, Terminal};
use crate::diag::diag;
use crate::http::{self, Fresh};
use crate::platform::Foreground;
use crate::status::Shared;
use crate::{now, platform, Msg};

const EVERY: f64 = 30.0;
const INPUT_WITHIN: f64 = 30.0;
const POLL_FIRST: Duration = Duration::from_secs(20);
const POLL_EVERY: Duration = Duration::from_secs(5 * 60);
const KEEP_DAYS: i64 = 30;
const SETTINGS_FILE: &str = "frames.json";
pub const DIR: &str = "frames";
pub const MAX_W: u32 = 960;
const QUALITY: u8 = 70;
// A channel has to move this much for a pixel to count as changed, so dithering and video noise don't.
const PIXEL_STEP: u8 = 16;
const REMEMBER: usize = 8;
const MAX_EXTRA: usize = 50;
pub const INDEX: &str = "frames.jsonl";
const CELLS: usize = GRID_W as usize * GRID_H as usize;

// Lowercase executable names and window classes, matched like the other app lists (`gimp` also takes `gimp-2.10`).
const APPS: &[&str] = &[
    "blender", "krita", "org.kde.krita", "aseprite", "libresprite", "pixelorama", "inkscape", "org.inkscape.inkscape",
    "gimp", "org.gimp.gimp", "mypaint", "kicad", "eeschema", "pcbnew", "freecad", "org.freecad.freecad", "openscad",
    "librecad", "fusion360", "photoshop", "illustrator", "clipstudiopaint", "magicavoxel", "prusa-slicer", "orca-slicer",
    "bambu-studio",
];

/// A picture of a window, RGB, at most `MAX_W` wide.
#[derive(Debug, Clone, PartialEq)]
pub struct Image {
    pub w: u32,
    pub h: u32,
    pub rgb: Vec<u8>,
}

/// Where the pointer is over a window, in the window's own pixels (off it when outside 0..w, 0..h), and whether a
/// button is down where the system tells.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spot {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub down: Option<bool>,
}

/// The pointer samples of one window since the last frame.
#[derive(Debug, Clone, PartialEq)]
struct Trail {
    window: u64,
    grid: [u16; CELLS],
    outside: u16,
    moved: f64,
    last: Option<(f64, f64)>,
    clicks: u32,
    buttons: bool,
    down: bool,
    samples: u32,
}

impl Default for Trail {
    fn default() -> Trail {
        Trail { window: 0, grid: [0; CELLS], outside: 0, moved: 0.0, last: None, clicks: 0, buttons: false, down: false, samples: 0 }
    }
}

impl Trail {
    fn add(&mut self, window: u64, s: &Spot) {
        if window != self.window {
            *self = Trail { window, ..Trail::default() };
        }
        if !(s.w >= 1.0 && s.h >= 1.0 && s.x.is_finite() && s.y.is_finite()) {
            return;
        }
        self.samples += 1;
        let (rx, ry) = (s.x / s.w, s.y / s.h);
        if (0.0..1.0).contains(&rx) && (0.0..1.0).contains(&ry) {
            let cell = (ry * f64::from(GRID_H)) as usize * GRID_W as usize + (rx * f64::from(GRID_W)) as usize;
            self.grid[cell] = self.grid[cell].saturating_add(1);
        } else {
            self.outside = self.outside.saturating_add(1);
        }
        if let Some((lx, ly)) = self.last {
            self.moved += (s.x - lx).hypot(s.y - ly) / s.w.hypot(s.h);
        }
        self.last = Some((s.x, s.y));
        if let Some(down) = s.down {
            self.buttons = true;
            if down && !self.down {
                self.clicks += 1;
            }
            self.down = down;
        }
    }

    /// The counts for a frame of `window`, starting over (where the pointer was and whether a button is held stay).
    fn take(&mut self, window: u64) -> Option<Pointer> {
        let out = (self.window == window && self.samples > 0).then(|| Pointer {
            grid: self.grid.iter().enumerate().filter(|(_, n)| **n > 0).map(|(i, n)| (i as u8, *n)).collect(),
            outside: self.outside,
            moved: (self.moved * 1000.0).round().min(f64::from(u32::MAX)) as u32,
            clicks: self.buttons.then_some(self.clicks),
        });
        *self = Trail { window: self.window, last: self.last, down: self.down, ..Trail::default() };
        out
    }
}

/// Box-filters 4-byte pixels (BGRx when `bgr`, else RGBx) down to at most `MAX_W` wide.
pub fn shrink(px: &[u8], w: u32, h: u32, stride: usize, bgr: bool) -> Image {
    let f = w.div_ceil(MAX_W).max(1);
    let (tw, th) = (w / f, h / f);
    let mut rgb = Vec::with_capacity((tw * th * 3) as usize);
    let n = f * f;
    for ty in 0..th {
        for tx in 0..tw {
            let mut sum = [0u32; 3];
            for y in ty * f..ty * f + f {
                let row = y as usize * stride;
                for x in tx * f..tx * f + f {
                    let i = row + x as usize * 4;
                    for (c, s) in sum.iter_mut().enumerate() {
                        *s += u32::from(px[i + c]);
                    }
                }
            }
            let [a, b, c] = sum.map(|s| (s / n) as u8);
            rgb.extend(if bgr { [c, b, a] } else { [a, b, c] });
        }
    }
    Image { w: tw, h: th, rgb }
}

/// The share of pixels that differ, to 4 places. None when the sizes differ.
pub fn change(a: &Image, b: &Image) -> Option<f64> {
    if (a.w, a.h) != (b.w, b.h) || a.rgb.is_empty() {
        return None;
    }
    let moved = a.rgb.chunks_exact(3).zip(b.rgb.chunks_exact(3)).filter(|(p, q)| p.iter().zip(q.iter()).any(|(x, y)| x.abs_diff(*y) >= PIXEL_STEP)).count();
    Some((moved as f64 / (a.rgb.len() / 3) as f64 * 10_000.0).round() / 10_000.0)
}

/// The window in front as the focus thread last classified it.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub window: u64,
    pub pid: u32,
    pub name: String,
    pub wclass: String,
    pub class: Class,
    pub project: Option<String>,
    pub testing: Option<Testing>,
    /// A terminal's window, or one of an app that runs a shell and may show it.
    pub terminal: bool,
    /// Where the file its title names is.
    pub file: Place,
    /// When the window came to front.
    pub since: f64,
}

static TARGET: Mutex<Option<Target>> = Mutex::new(None);
// The file name of the last window `namesake` named, and when it was in front. For the frames page only: a name never
// goes into an event, the log or an upload.
static SKIPPED: Mutex<Option<(String, f64)>> = Mutex::new(None);
const TELL_SKIPPED: f64 = 600.0;
static INPUT: AtomicU64 = AtomicU64::new(0);
static APPS_ON: Mutex<Option<Vec<String>>> = Mutex::new(None);

/// The focus thread calls this on every look, so a window that stays in front keeps when it came to front. One that
/// changes class or showed an excluded file starts over, or a frame would cover time that wasn't making.
pub fn set_target(t: Option<Target>) {
    let mut held = TARGET.lock().unwrap_or_else(|e| e.into_inner());
    let t = t.map(|mut t| {
        if let Some(old) = held.as_ref().filter(|o| o.window == t.window && o.pid == t.pid && !o.file.kept_out()) {
            if old.class == t.class || old.file == Place::Looking || t.file == Place::Looking {
                t.since = old.since;
            }
        }
        t
    });
    // The one that was in front until now, then the one in front.
    let extra = apps_on().unwrap_or_default();
    for name in [held.as_ref(), t.as_ref()].into_iter().flatten().filter_map(|t| namesake(t, &extra)) {
        *SKIPPED.lock().unwrap_or_else(|e| e.into_inner()) = Some((name.to_string(), now()));
    }
    *held = t;
}

/// The file name of a window that gets no frames only because a folder kept out holds a file of the same name.
fn namesake<'a>(t: &'a Target, extra: &[String]) -> Option<&'a str> {
    let Place::Namesake(name) = &t.file else { return None };
    let else_taken = match t.class {
        // A making app stays Other while its file is kept out.
        Class::Other => !t.terminal && listed(&t.name, &t.wclass, extra).is_some(),
        _ => pick(&Target { file: Place::Unknown, ..t.clone() }, extra).is_some(),
    };
    else_taken.then_some(name)
}

/// The file the frames page says got no frames, if its window was in front in the last ten minutes.
fn skipped(at: f64) -> Option<String> {
    let held = SKIPPED.lock().unwrap_or_else(|e| e.into_inner());
    held.as_ref().filter(|(_, seen)| at - seen <= TELL_SKIPPED).map(|(name, _)| name.clone())
}

fn target() -> Option<Target> {
    TARGET.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The recorder calls this for every input it keeps (none while paused).
pub fn saw_input(t: f64) {
    INPUT.fetch_max(t.to_bits(), Ordering::Relaxed);
}

fn last_input() -> f64 {
    f64::from_bits(INPUT.load(Ordering::Relaxed))
}

/// The entry of the frames list (or of the apps the person added) a window matches. Never a browser, terminal, editor
/// or agent app (code and prompts stay private), whatever the person added.
fn listed(name: &str, wclass: &str, extra: &[String]) -> Option<String> {
    let wclass = wclass.to_lowercase();
    if name.is_empty() || is_browser(name, &wclass) || is_terminal(name, &wclass) || titles_matter(name, &wclass) {
        return None;
    }
    let find = |set: &[&str]| [name, wclass.as_str()].into_iter().find_map(|n| set.iter().find(|a| is_one_of(&[**a], n)).map(|a| a.to_string()));
    let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
    find(APPS).or_else(|| find(&extra))
}

/// Where the file a window shows is, while frames are on. A making app gets a class of its own and that file's project. An
/// excluded file, or one still being looked for, leaves it Other, and no frames are taken of either.
pub fn file_of(c: &mut Classified, fg: &Foreground, ex: &Exclusions) -> Place {
    let making = c.class == Class::Other && c.terminal != Terminal::Yes && making_app(&c.app, &fg.wclass).is_some();
    if !making && !(c.class == Class::Testing && !c.terminal.has_shell() && on()) {
        return Place::Unknown;
    }
    let file = match of_title(&fg.title, ex) {
        Place::Unknown | Place::Namesake(_) if c.excluded => Place::Excluded,
        file => file,
    };
    if making {
        match &file {
            Place::Excluded | Place::Namesake(_) | Place::Looking => {}
            Place::Project(p) => (c.class, c.project) = (Class::Making, Some(p.clone())),
            Place::Unknown => c.class = Class::Making,
        }
    }
    file
}

/// While frames are on, the list entry a window of class Other matches: such a window is a making app's.
fn making_app(name: &str, wclass: &str) -> Option<String> {
    listed(name, wclass, &apps_on()?)
}

/// What a frame of the window in front is of: a making app's window, or the person's own program in its project (by its
/// list entry when it has one, else its program name). Own means its file is in the project or a runtime started there
/// runs it, so a player or editor merely started from the project's folder gets no frames.
pub fn pick(t: &Target, extra: &[String]) -> Option<String> {
    if t.file.kept_out() || t.file == Place::Looking {
        return None;
    }
    match t.class {
        Class::Making => listed(&t.name, &t.wclass, extra),
        Class::Testing if t.project.is_some() => {
            let wclass = t.wclass.to_lowercase();
            if t.terminal || t.name.is_empty() || is_browser(&t.name, &wclass) || is_terminal(&t.name, &wclass) || titles_matter(&t.name, &wclass) {
                return None;
            }
            listed(&t.name, &t.wclass, extra).or_else(|| matches!(t.testing, Some(Testing::Program | Testing::Runtime)).then(|| t.name.clone()))
        }
        _ => None,
    }
}

#[derive(Serialize, Deserialize, Default, Clone)]
struct Settings {
    apps: Vec<String>,
    /// Projects whose frames the person shares.
    #[serde(default)]
    share: Vec<String>,
}

static SHARE: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn settings_file(dir: &Path) -> PathBuf {
    dir.join(SETTINGS_FILE)
}

/// What the person added, cleaned the way the lists are written. None while frames are off.
fn apps_on() -> Option<Vec<String>> {
    APPS_ON.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn on() -> bool {
    APPS_ON.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

/// The frames page, while frames are on or there are pictures left to look at and delete.
pub fn page_url(dir: &Path) -> Option<String> {
    page::url().filter(|_| on() || frames_kept(dir))
}

/// The projects whose frames go to the server.
pub fn shared() -> Vec<String> {
    SHARE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn clean(apps: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out: Vec<String> = apps.iter().map(|a| normalize(a.trim())).filter(|a| !a.is_empty() && a.len() <= 100 && seen.insert(a.clone())).collect();
    out.truncate(MAX_EXTRA);
    out
}

fn set(dir: &Path, settings: Option<Settings>) {
    let settings = settings.map(|s| Settings { apps: clean(s.apps), share: s.share });
    let file = settings_file(dir);
    let stored = match &settings {
        Some(s) => serde_json::to_string(s).map_err(std::io::Error::from).and_then(|j| fs::write(&file, j)),
        None => fs::remove_file(&file).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) }),
    };
    if let Err(e) = stored {
        diag!("kairosd: could not save {SETTINGS_FILE}: {e}");
    }
    *SHARE.lock().unwrap_or_else(|e| e.into_inner()) = settings.as_ref().map(|s| s.share.clone()).unwrap_or_default();
    *APPS_ON.lock().unwrap_or_else(|e| e.into_inner()) = settings.map(|s| s.apps);
}

/// Picks up whether frames were on when kairosd last ran.
pub fn init(dir: &Path) {
    let settings = fs::read_to_string(settings_file(dir)).ok().and_then(|s| serde_json::from_str::<Settings>(&s).ok());
    *SHARE.lock().unwrap_or_else(|e| e.into_inner()) = settings.as_ref().map(|s| s.share.clone()).unwrap_or_default();
    *APPS_ON.lock().unwrap_or_else(|e| e.into_inner()) = settings.map(|s| clean(s.apps));
}

#[derive(Deserialize)]
struct Answer {
    on: bool,
    #[serde(default)]
    apps: Vec<String>,
    #[serde(default)]
    share: Vec<String>,
    /// Pictures of shared projects the server doesn't have yet.
    #[serde(default)]
    want: Vec<String>,
}

enum Fail {
    Retry(String),
    Rejected,
}

fn ask(acct: &Account, client: &reqwest::blocking::Client) -> Result<(Option<Settings>, Vec<String>), Fail> {
    let url = format!("{}/api/v1/frames", acct.server.trim_end_matches('/'));
    let res = client.get(&url).bearer_auth(&acct.token).send().map_err(|e| Fail::Retry(e.to_string()))?;
    match res.status() {
        StatusCode::OK => {
            let a: Answer = res.json().map_err(|e| Fail::Retry(format!("unreadable answer: {e}")))?;
            Ok(if a.on { (Some(Settings { apps: a.apps, share: a.share }), a.want) } else { (None, Vec::new()) })
        }
        StatusCode::UNAUTHORIZED => Err(Fail::Rejected),
        // A server from before frames: they stay off.
        StatusCode::NOT_FOUND => Ok((None, Vec::new())),
        s => Err(Fail::Retry(format!("server answered {s}"))),
    }
}

fn poll(dir: PathBuf) {
    let mut client = match Fresh::new(http::client) {
        Ok(c) => c,
        Err(e) => return diag!("kairosd: frames disabled: {e}"),
    };
    let mut halted: Option<Account> = None;
    let mut told: Option<String> = None;
    let mut share_told: Option<String> = None;
    let mut wait = POLL_FIRST;
    loop {
        thread::sleep(wait);
        wait = POLL_EVERY;
        let Some(acct) = account::load(&dir) else {
            set(&dir, None);
            continue;
        };
        if halted.as_ref() == Some(&acct) {
            continue;
        }
        match ask(&acct, client.get()) {
            Ok((settings, want)) => {
                set(&dir, settings);
                told = None;
                if !want.is_empty() {
                    match share::send(&acct, client.get(), &dir, &shared(), &want) {
                        Ok(_) => share_told = None,
                        Err(e) => {
                            if share_told.as_ref() != Some(&e) {
                                diag!("kairosd: sharing frames stopped: {e}, trying again in {}s", POLL_EVERY.as_secs());
                            }
                            client.mark();
                            share_told = Some(e);
                        }
                    }
                }
            }
            Err(Fail::Retry(e)) => {
                if told.as_ref() != Some(&e) {
                    diag!("kairosd: frames settings failed: {e}, trying again in {}s", POLL_EVERY.as_secs());
                }
                client.mark();
                told = Some(e);
            }
            Err(Fail::Rejected) => {
                set(&dir, None);
                halted = Some(acct);
            }
        }
    }
}

pub fn day_dir(dir: &Path, ts: f64) -> PathBuf {
    let day = Local.timestamp_opt(ts as i64, 0).single().map_or_else(|| "unknown".into(), |t| t.format("%Y-%m-%d").to_string());
    dir.join(DIR).join(day)
}

/// A line of a day's index: a frame, or what the person did to frames of that day.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Line {
    pub ts: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(flatten)]
    pub kind: Kind,
}

/// Adds a line to the index of the day `day_of` is in.
pub fn note(dir: &Path, day_of: f64, line: &Line) -> Result<()> {
    note_in(&day_dir(dir, day_of), line)
}

/// Adds a line to the index of the day folder `day`.
pub fn note_in(day: &Path, line: &Line) -> Result<()> {
    fs::create_dir_all(day)?;
    let mut f = OpenOptions::new().create(true).append(true).open(day.join(INDEX))?;
    let mut json = serde_json::to_vec(line)?;
    json.push(b'\n');
    f.write_all(&json)?;
    Ok(())
}

/// A day's index, lines that don't read skipped.
pub fn lines(day: &Path) -> Vec<Line> {
    fs::read_to_string(day.join(INDEX)).map(|s| s.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()).unwrap_or_default()
}

/// The pictures of a day the person deleted, and the project they put others in.
fn edits(index: &[Line]) -> (HashSet<&str>, HashMap<&str, &str>) {
    let mut deleted = HashSet::new();
    let mut put = HashMap::new();
    for l in index {
        match &l.kind {
            Kind::FrameDeleted { picture, .. } => {
                deleted.insert(picture.as_str());
            }
            Kind::FrameProject { pictures, to, .. } => put.extend(pictures.iter().map(|h| (h.as_str(), to.as_str()))),
            _ => {}
        }
    }
    (deleted, put)
}

/// Writes the picture as a JPEG named by its blake3, which is what goes into the log.
fn keep(dir: &Path, ts: f64, img: &Image) -> Result<String> {
    let mut jpg = Vec::new();
    jpeg_encoder::Encoder::new(&mut jpg, QUALITY).encode(&img.rgb, img.w as u16, img.h as u16, jpeg_encoder::ColorType::Rgb)?;
    let hash = blake3::hash(&jpg).to_hex().to_string();
    let day = day_dir(dir, ts);
    fs::create_dir_all(&day)?;
    let file = day.join(format!("{hash}.jpg"));
    let tmp = file.with_extension("tmp");
    fs::write(&tmp, &jpg)?;
    fs::rename(&tmp, &file)?;
    Ok(hash)
}

/// Days older than `KEEP_DAYS` go.
fn prune(dir: &Path, today: NaiveDate) {
    let Ok(days) = fs::read_dir(dir.join(DIR)) else { return };
    for d in days.flatten() {
        let name = d.file_name().to_string_lossy().into_owned();
        let old = NaiveDate::parse_from_str(&name, "%Y-%m-%d").map_or(name == "unknown", |day| (today - day).num_days() > KEEP_DAYS);
        if old {
            let _ = fs::remove_dir_all(d.path());
        }
    }
}

type Capture = fn(&str, u64, u32) -> Result<Option<Image>>;
type Point = fn(&str, u64, u32) -> Option<Spot>;
type PointEvery = fn(&str) -> Option<Duration>;

struct Taker {
    dir: PathBuf,
    capture: Capture,
    point: Point,
    point_every: PointEvery,
    seen: VecDeque<(u64, Image)>,
    told: Option<String>,
    pruned: f64,
    trail: Trail,
}

impl Taker {
    fn new(dir: PathBuf, capture: Capture, point: Point, point_every: PointEvery) -> Taker {
        Taker { dir, capture, point, point_every, seen: VecDeque::new(), told: None, pruned: 0.0, trail: Trail::default() }
    }

    /// The window in front, its list entry and the focus backend when a frame of it would be taken now.
    fn ready(status: &Shared, ts: f64, extra: &[String]) -> Option<(Target, String, &'static str)> {
        let (paused, backend) = status.read().map(|s| (s.paused_until.is_some_and(|u| u > ts), s.focus)).unwrap_or((true, "none"));
        if paused || ts - last_input() > INPUT_WITHIN {
            return None;
        }
        let t = target()?;
        let app = pick(&t, extra)?;
        Some((t, app, backend))
    }

    /// How long until the next look at the pointer, None while no frame would be taken.
    fn sample_every(&self, status: &Shared, ts: f64) -> Option<Duration> {
        let (_, _, backend) = Taker::ready(status, ts, &apps_on()?)?;
        (self.point_every)(backend)
    }

    fn sample(&mut self, status: &Shared, ts: f64) {
        let Some(extra) = apps_on() else { return };
        let Some((t, _, backend)) = Taker::ready(status, ts, &extra) else { return };
        if let Some(spot) = (self.point)(backend, t.window, t.pid) {
            self.trail.add(t.window, &spot);
        }
    }

    fn tick(&mut self, status: &Shared, tx: &Sender<Msg>, ts: f64) -> bool {
        if ts - self.pruned > 3600.0 {
            prune(&self.dir, Local::now().date_naive());
            self.pruned = ts;
        }
        let Some(extra) = apps_on() else {
            self.seen.clear();
            self.trail = Trail::default();
            return true;
        };
        let Some((t, app, backend)) = Taker::ready(status, ts, &extra) else {
            self.trail = Trail::default();
            return true;
        };
        let pointer = self.trail.take(t.window);
        let img = match (self.capture)(backend, t.window, t.pid) {
            Ok(Some(img)) => img,
            Ok(None) => return true,
            Err(e) => {
                let e = format!("{e:#}");
                if self.told.as_ref() != Some(&e) {
                    diag!("kairosd: could not take a frame: {e}");
                }
                self.told = Some(e);
                return true;
            }
        };
        self.told = None;
        let change = self.seen.iter().find(|(w, _)| *w == t.window).and_then(|(_, before)| change(before, &img));
        let picture = if change == Some(0.0) {
            None
        } else {
            match keep(&self.dir, ts, &img) {
                Ok(h) => Some(h),
                Err(e) => {
                    diag!("kairosd: could not keep a frame: {e:#}");
                    return true;
                }
            }
        };
        self.seen.retain(|(w, _)| *w != t.window);
        self.seen.push_front((t.window, img));
        self.seen.truncate(REMEMBER);
        let front = ((ts - t.since).clamp(0.0, EVERY) * 10.0).round() / 10.0;
        let kind = Kind::Frame { app, change, picture, front: Some(front), pointer };
        let line = Line { ts, project: t.project.clone(), kind: kind.clone() };
        if let Err(e) = note(&self.dir, ts, &line) {
            diag!("kairosd: could not note a frame: {e:#}");
        }
        tx.send(Msg::Event(Event::new(ts, t.project, kind))).is_ok()
    }
}

pub fn spawn(dir: PathBuf, status: Shared, tx: Sender<Msg>) {
    let polled = dir.clone();
    thread::spawn(move || poll(polled));
    thread::spawn(move || {
        let mut taker = Taker::new(dir, platform::capture, platform::pointer, platform::pointer_every);
        loop {
            let t = now();
            let next = t - t.rem_euclid(EVERY) + EVERY;
            let wait = taker.sample_every(&status, t).map_or(next - t, |d| d.as_secs_f64().min(next - t));
            thread::sleep(Duration::from_secs_f64(wait.max(0.0)));
            let t = now();
            if t >= next - 0.005 {
                if !taker.tick(&status, &tx, t) {
                    return;
                }
            } else {
                taker.sample(&status, t);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(name: &str, wclass: &str, class: Class, project: Option<&str>) -> Target {
        let testing = (class == Class::Testing).then_some(Testing::Program);
        Target { window: 1, pid: 2, name: name.into(), wclass: wclass.into(), class, project: project.map(Into::into), testing, terminal: false, file: Place::Unknown, since: 0.0 }
    }

    #[test]
    fn listed_apps_added_apps_and_project_programs_are_picked() {
        assert_eq!(pick(&t("blender", "Blender", Class::Making, None), &[]), Some("blender".into()));
        assert_eq!(pick(&t("gimp-2.10", "Gimp-2.10", Class::Making, None), &[]), Some("gimp".into()));
        assert_eq!(pick(&t("inkscape", "org.inkscape.Inkscape", Class::Testing, Some("art")), &[]), Some("inkscape".into()));
        assert_eq!(pick(&t("solvespace", "SolveSpace", Class::Making, None), &["solvespace".into()]), Some("solvespace".into()));
        assert_eq!(pick(&t("python3", "pygame", Class::Testing, Some("game")), &[]), Some("python3".into()));
        assert_eq!(pick(&t("solvespace", "SolveSpace", Class::Making, None), &[]), None);
        assert_eq!(pick(&t("python3", "pygame", Class::Testing, None), &[]), None);
        assert_eq!(pick(&t("blender", "Blender", Class::Other, None), &[]), None, "Other stays out: frames off or an excluded file");
    }

    #[test]
    fn a_program_only_started_from_the_project_folder_is_not_picked() {
        let started = |name: &str, testing| Target { testing: Some(testing), ..t(name, name, Class::Testing, Some("game")) };
        assert_eq!(pick(&started("mpv", Testing::Folder), &[]), None, "a player opened from a shell in the project");
        assert_eq!(pick(&started("notepad", Testing::Folder), &[]), None);
        assert_eq!(pick(&started("game", Testing::Program), &[]), Some("game".into()));
        assert_eq!(pick(&started("python3", Testing::Runtime), &[]), Some("python3".into()));
        let unlisted = Target { terminal: true, ..started("vorssaintdeveloper", Testing::Program) };
        assert_eq!(pick(&unlisted, &["vorssaintdeveloper".into()]), None, "a terminal nobody listed, running the project's program");
        assert_eq!(pick(&started("krita", Testing::Folder), &[]), Some("krita".into()), "a making app still is");
        assert_eq!(pick(&started("mpv", Testing::Folder), &["mpv".into()]), Some("mpv".into()), "added by the person");
    }

    #[test]
    fn browsers_terminals_editors_and_agent_apps_never_are_even_when_added() {
        let added: Vec<String> = ["firefox", "kitty", "code", "codex", "godot", "google-chrome"].map(String::from).to_vec();
        for (name, wclass) in [("firefox", "firefox"), ("kitty", "kitty"), ("code", "Code"), ("codex", "Codex"), ("godot", "Godot"), ("chrome", "google-chrome")] {
            for class in [Class::Making, Class::Testing] {
                assert_eq!(pick(&t(name, wclass, class, Some("p")), &added), None, "{name}");
            }
            assert_eq!(listed(name, wclass, &added), None, "{name}");
        }
        assert_eq!(pick(&t("blender", "Blender", Class::Editor, None), &[]), None);
        assert_eq!(pick(&t("blender", "Blender", Class::Docs, None), &[]), None);
    }

    #[test]
    fn a_window_that_stays_in_front_keeps_when_it_came() {
        let _g = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        set_target(Some(Target { since: 100.0, ..t("blender", "Blender", Class::Making, None) }));
        set_target(Some(Target { since: 150.0, ..t("blender", "Blender", Class::Making, Some("p")) }));
        assert_eq!(target().unwrap().since, 100.0);
        set_target(Some(Target { window: 9, since: 160.0, ..t("blender", "Blender", Class::Making, None) }));
        assert_eq!(target().unwrap().since, 160.0);
        set_target(None);
    }

    #[test]
    fn an_excluded_file_leaves_a_making_app_without_frames() {
        let _g = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("kairos-frames-excluded-{}", std::process::id()));
        let private = dir.join("private");
        fs::create_dir_all(&private).unwrap();
        set(&dir, Some(Settings::default()));
        let ex = Exclusions { roots: vec![private.clone()] };
        let see = |class, excluded, title: String| {
            let mut c = Classified { class, project: None, app: "krita".into(), testing: None, terminal: Terminal::No, godot_project: None, editor: None, excluded };
            let fg = Foreground { pid: 2, wclass: "krita".into(), title, sessions: Vec::new(), window: 1 };
            let file = file_of(&mut c, &fg, &ex);
            (c.class, file)
        };
        let inside = private.join("a.kra").display().to_string();
        assert_eq!(see(Class::Other, false, "Krita".into()), (Class::Making, Place::Unknown));
        assert_eq!(see(Class::Other, false, inside.clone()), (Class::Other, Place::Excluded));
        assert_eq!(see(Class::Other, true, "Krita".into()), (Class::Other, Place::Excluded), "started in an excluded folder, with a title that names no file");
        assert_eq!(see(Class::Testing, false, inside.clone()), (Class::Testing, Place::Excluded), "started from a project");
        fs::write(private.join("diary.kra"), "x").unwrap();
        let settle = |excluded| loop {
            match see(Class::Other, excluded, "diary.kra - Krita".into()) {
                (_, Place::Looking) => std::thread::sleep(Duration::from_millis(10)),
                seen => break seen,
            }
        };
        assert_eq!(settle(false), (Class::Other, Place::Namesake("diary.kra".into())));
        assert_eq!(settle(true), (Class::Other, Place::Excluded), "started there, so it is that file");
        set(&dir, None);
        assert_eq!(see(Class::Testing, false, inside), (Class::Testing, Place::Unknown), "off");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_window_kept_out_for_its_files_name_is_told_to_the_frames_page_for_ten_minutes() {
        let _g = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("kairos-frames-namesake-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        set(&dir, Some(Settings::default()));
        set_target(None);
        *SKIPPED.lock().unwrap() = None;
        let at = |name: &str, class, file| Target { file, ..t(name, name, class, None) };
        let namesake = || Place::Namesake("diary.kra".into());

        set_target(Some(at("krita", Class::Other, Place::Excluded)));
        set_target(Some(at("firefox", Class::Other, namesake())));
        set_target(Some(at("mygame", Class::Testing, namesake())));
        assert_eq!(skipped(now()), None, "an excluded file says nothing, nor a window that gets no frames anyway");

        set_target(Some(at("krita", Class::Other, namesake())));
        assert_eq!(pick(&target().unwrap(), &[]), None, "still no frames");
        assert_eq!(skipped(now()).as_deref(), Some("diary.kra"));
        SKIPPED.lock().unwrap().as_mut().unwrap().1 = 0.0;
        set_target(None);
        assert_eq!(skipped(now()).as_deref(), Some("diary.kra"), "it was in front until now");
        assert_eq!(skipped(now() + TELL_SKIPPED + 1.0), None);

        set_target(Some(Target { project: Some("p".into()), testing: Some(Testing::Program), ..at("mygame", Class::Testing, Place::Namesake("level.map".into())) }));
        assert_eq!(skipped(now()).as_deref(), Some("level.map"), "the person's own program");
        set_target(None);
        *SKIPPED.lock().unwrap() = None;
        set(&dir, None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_window_starts_over_when_it_wasnt_making() {
        let _g = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        let at = |since, class, file| Target { since, file, ..t("krita", "krita", class, None) };
        set_target(Some(at(100.0, Class::Other, Place::Looking)));
        assert_eq!(pick(&target().unwrap(), &[]), None);
        set_target(Some(at(101.0, Class::Making, Place::Unknown)));
        assert_eq!(target().unwrap().since, 100.0, "it was only being looked up");
        set_target(Some(at(110.0, Class::Other, Place::Excluded)));
        set_target(Some(at(120.0, Class::Other, Place::Looking)));
        set_target(Some(at(121.0, Class::Making, Place::Unknown)));
        assert_eq!(target().unwrap().since, 120.0, "an excluded file was open until then");
        set_target(Some(at(130.0, Class::Testing, Place::Unknown)));
        assert_eq!(target().unwrap().since, 130.0);
        let excluded = Target { file: Place::Excluded, ..t("krita", "krita", Class::Testing, Some("game")) };
        assert_eq!(pick(&excluded, &[]), None, "started from a project, with an excluded file open");
        set_target(None);
    }

    #[test]
    fn with_frames_off_old_pictures_still_go_and_the_page_opens_while_any_are_left() {
        let _g = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("kairos-frames-off-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        page::Page::new(dir.clone(), 9, tx.clone()).unwrap();
        set(&dir, None);
        assert_eq!(page_url(&dir), None, "nothing to see");
        let img = Image { w: 8, h: 8, rgb: vec![128; 192] };
        let (old, new) = (now() - (KEEP_DAYS + 2) as f64 * 86_400.0, now());
        keep(&dir, old, &img).unwrap();
        keep(&dir, new, &img).unwrap();
        Taker::new(dir.clone(), fake, here, often).tick(&crate::status::shared(), &tx, new);
        assert!(!day_dir(&dir, old).exists());
        assert!(page_url(&dir).is_some());
        fs::remove_dir_all(day_dir(&dir, new)).unwrap();
        assert_eq!(page_url(&dir), None);
        set(&dir, Some(Settings::default()));
        assert!(page_url(&dir).is_some(), "on");
        set(&dir, None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_trail_counts_cells_distance_and_clicks() {
        let mut trail = Trail::default();
        let at = |x: f64, y: f64, down: Option<bool>| Spot { x, y, w: 1600.0, h: 900.0, down };
        trail.add(7, &at(0.0, 0.0, Some(false)));
        trail.add(7, &at(1599.0, 899.0, Some(true)));
        trail.add(7, &at(1599.0, 899.0, Some(true)));
        trail.add(7, &at(-5.0, 10.0, Some(false)));
        trail.add(7, &at(800.0, 450.0, Some(true)));
        let p = trail.take(7).unwrap();
        assert_eq!(p.grid, vec![(0, 1), (4 * 16 + 8, 1), (143, 2)]);
        assert_eq!((p.outside, p.clicks), (1, Some(2)));
        let diag = 1600f64.hypot(900.0);
        let expect = (1599f64.hypot(899.0) + 1604f64.hypot(889.0) + 805f64.hypot(440.0)) / diag;
        assert_eq!(p.moved, (expect * 1000.0).round() as u32);
        assert_eq!(trail.take(7), None, "taken");
        trail.add(7, &at(800.0, 450.0, Some(true)));
        assert_eq!(trail.take(7).unwrap().clicks, Some(0), "still held, not a new click");
        trail.add(8, &Spot { down: None, ..at(10.0, 10.0, None) });
        assert_eq!(trail.take(7), None, "another window");
        trail.add(8, &Spot { down: None, ..at(10.0, 10.0, None) });
        assert_eq!(trail.take(8).unwrap().clicks, None, "Hyprland can't tell");
    }

    #[test]
    fn shrinking_averages_and_swaps_bgr() {
        let w = MAX_W * 2;
        let mut px = vec![0u8; (w * 2 * 4) as usize];
        for (i, p) in px.chunks_exact_mut(4).enumerate() {
            let v = if i % 2 == 0 { 10 } else { 30 };
            p.copy_from_slice(&[v, 100, 200, 255]);
        }
        let img = shrink(&px, w, 2, (w * 4) as usize, true);
        assert_eq!((img.w, img.h), (MAX_W, 1));
        assert_eq!(&img.rgb[..3], &[200, 100, 20]);
        let small = shrink(&px[..16], 2, 2, 8, false);
        assert_eq!((small.w, small.h, &small.rgb[..6]), (2, 2, &[10, 100, 200, 30, 100, 200][..]));
    }

    #[test]
    fn change_counts_pixels_that_really_moved() {
        let a = Image { w: 4, h: 1, rgb: vec![0; 12] };
        let mut b = a.clone();
        b.rgb[0] = PIXEL_STEP - 1;
        assert_eq!(change(&a, &b), Some(0.0));
        b.rgb[4] = PIXEL_STEP;
        assert_eq!(change(&a, &b), Some(0.25));
        assert_eq!(change(&a, &Image { w: 2, h: 2, rgb: vec![0; 12] }), None);
    }

    #[test]
    fn pictures_are_named_by_their_hash_and_old_days_go() {
        let dir = std::env::temp_dir().join(format!("kairos-frames-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let img = Image { w: 8, h: 8, rgb: vec![128; 192] };
        let ts = 1_800_000_000.0;
        let hash = keep(&dir, ts, &img).unwrap();
        let file = day_dir(&dir, ts).join(format!("{hash}.jpg"));
        assert_eq!(blake3::hash(&fs::read(&file).unwrap()).to_hex().to_string(), hash);
        let day = Local.timestamp_opt(ts as i64, 0).unwrap().date_naive();
        prune(&dir, day + chrono::Days::new(KEEP_DAYS as u64));
        assert!(file.exists());
        prune(&dir, day + chrono::Days::new(KEEP_DAYS as u64 + 1));
        assert!(!file.exists());
    }

    // The settings, the window in front and the last input are process-wide.
    pub(super) static SHARED: Mutex<()> = Mutex::new(());

    fn picture(v: u8) -> Image {
        Image { w: 4, h: 4, rgb: vec![v; 48] }
    }

    static SHOWN: Mutex<u8> = Mutex::new(0);

    fn fake(_: &str, _: u64, _: u32) -> Result<Option<Image>> {
        Ok(Some(picture(*SHOWN.lock().unwrap())))
    }

    fn here(_: &str, _: u64, _: u32) -> Option<Spot> {
        Some(Spot { x: 10.0, y: 10.0, w: 100.0, h: 100.0, down: Some(false) })
    }

    fn often(_: &str) -> Option<Duration> {
        Some(Duration::from_millis(100))
    }

    #[test]
    fn frames_are_taken_only_while_on_with_input_and_a_listed_app_in_front() {
        let _g = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("kairos-frames-tick-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let status = crate::status::shared();
        status.write().unwrap().focus = "hyprland";
        let (tx, rx) = std::sync::mpsc::channel();
        let mut taker = Taker::new(dir.clone(), fake, here, often);
        let ts = 1_800_000_000.0;
        let take = |taker: &mut Taker, at: f64| {
            assert!(taker.tick(&status, &tx, at));
            rx.try_recv().ok().map(|m| match m {
                Msg::Event(Event { kind: Kind::Frame { app, change, picture, front, pointer }, project, .. }) => (app, change, picture, project, front, pointer),
                _ => panic!("not a frame"),
            })
        };
        set_target(None);
        set_target(Some(Target { since: ts - 12.0, ..t("blender", "Blender", Class::Making, Some("cube")) }));
        saw_input(ts);
        set(&dir, None);
        assert_eq!(taker.sample_every(&status, ts), None, "off, no sampling");
        assert_eq!(take(&mut taker, ts), None, "off");
        set(&dir, Some(Settings::default()));
        assert_eq!(taker.sample_every(&status, ts), Some(Duration::from_millis(100)));
        taker.sample(&status, ts + 0.1);
        taker.sample(&status, ts + 0.2);
        let (app, change, picture, project, front, pointer) = take(&mut taker, ts + 1.0).unwrap();
        assert_eq!((app.as_str(), change, project.as_deref(), front), ("blender", None, Some("cube"), Some(13.0)));
        assert_eq!(pointer, Some(Pointer { grid: vec![(1, 2)], outside: 0, moved: 0, clicks: Some(0) }));
        let picture = picture.unwrap();
        assert!(day_dir(&dir, ts).join(format!("{picture}.jpg")).exists());
        let index = lines(&day_dir(&dir, ts));
        assert_eq!(index.len(), 1);
        assert!(matches!(&index[0].kind, Kind::Frame { picture: Some(p), .. } if *p == picture));
        assert_eq!(index[0].project.as_deref(), Some("cube"));
        let (_, change, picture, _, front, pointer) = take(&mut taker, ts + 2.0).unwrap();
        assert_eq!((change, picture, front, pointer), (Some(0.0), None, Some(14.0), None), "nothing changed, nothing kept, no samples");
        *SHOWN.lock().unwrap() = 200;
        saw_input(ts + 39.0);
        let (_, change, picture, _, front, _) = take(&mut taker, ts + 40.0).unwrap();
        assert_eq!((change, front), (Some(1.0), Some(EVERY)));
        assert!(picture.is_some());
        let later = ts + 39.0 + INPUT_WITHIN + 1.0;
        assert_eq!(take(&mut taker, later), None, "no input for a while");
        assert_eq!(taker.sample_every(&status, later), None);
        status.write().unwrap().paused_until = Some(ts + 100.0);
        assert_eq!(take(&mut taker, ts + 5.0), None, "paused");
        status.write().unwrap().paused_until = None;
        set_target(Some(t("kitty", "kitty", Class::Other, None)));
        assert_eq!(take(&mut taker, ts + 6.0), None, "a terminal");
        set_target(None);
        assert_eq!(take(&mut taker, ts + 7.0), None, "nothing in front");
        set(&dir, None);
    }

    #[test]
    fn added_apps_are_cleaned_and_capped() {
        let _g = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("kairos-frames-set-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut many: Vec<String> = vec![" SolveSpace.exe ".into(), "".into(), "Clip Studio".into()];
        many.extend((0..60).map(|i| format!("app{i}")));
        set(&dir, Some(Settings { apps: many, share: vec!["ada/ship".into()] }));
        let apps = apps_on().unwrap();
        assert_eq!(&apps[..2], &["solvespace", "clip-studio"]);
        assert_eq!(apps.len(), MAX_EXTRA);
        assert_eq!(making_app("solvespace", "SolveSpace").as_deref(), Some("solvespace"));
        *APPS_ON.lock().unwrap() = None;
        *SHARE.lock().unwrap() = Vec::new();
        init(&dir);
        assert_eq!(apps_on().unwrap().len(), MAX_EXTRA);
        assert_eq!(shared(), vec!["ada/ship".to_string()]);
        set(&dir, None);
        assert!(apps_on().is_none() && shared().is_empty() && !settings_file(&dir).exists());
        assert_eq!(making_app("blender", "Blender"), None, "frames off");
    }
}
