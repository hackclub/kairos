//! The frames page kairosd serves on this computer, at a path with a key only this user can read (the `frames-page`
//! file in the data folder), so other web pages and other people on the computer can't see the pictures. The person
//! looks over their frames there, deletes a picture (and its making time) and puts frames in a project.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::Mutex;

use kairos_core::event::{Event, Kind};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tiny_http::{Header, Request, Response};

use super::{edits, lines, note_in, shared, Line, DIR};
use crate::diag::diag;
use crate::{now, Msg};

pub const URL_FILE: &str = "frames-page";
const MAX_BODY: u64 = 64 * 1024;
const MAX_PICTURES: usize = 2000;
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' blob:; font-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

const HTML: &str = include_str!("page/index.html");
const JS: &str = include_str!("page/page.js");
const CSS: &str = include_str!("page/page.css");
const DRIP: &str = include_str!("../../../server/static/drip.js");
const FONTS: [(&str, &[u8]); 4] = [
    ("fonts/funnel-display.woff2", include_bytes!("../../../server/static/fonts/funnel-display.woff2")),
    ("fonts/funnel-sans.woff2", include_bytes!("../../../server/static/fonts/funnel-sans.woff2")),
    ("fonts/plex-mono-400.woff2", include_bytes!("../../../server/static/fonts/plex-mono-400.woff2")),
    ("fonts/plex-mono-500.woff2", include_bytes!("../../../server/static/fonts/plex-mono-500.woff2")),
];

pub struct Page {
    dir: PathBuf,
    key: String,
    hosts: [String; 2],
    origins: [String; 2],
    msgs: Sender<Msg>,
}

static URL: Mutex<Option<String>> = Mutex::new(None);

/// Where the page is, once kairosd serves it.
pub fn url() -> Option<String> {
    URL.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

impl Page {
    pub fn new(dir: PathBuf, port: u16, msgs: Sender<Msg>) -> Option<Page> {
        let mut raw = [0u8; 16];
        if let Err(e) = getrandom::fill(&mut raw) {
            diag!("kairosd: no frames page: {e}");
            return None;
        }
        let key: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let url = format!("http://127.0.0.1:{port}/frames/{key}/");
        if let Err(e) = write_private(&dir.join(URL_FILE), &url) {
            diag!("kairosd: could not save where the frames page is: {e}");
        }
        *URL.lock().unwrap_or_else(|e| e.into_inner()) = Some(url);
        Some(Page {
            dir,
            key,
            hosts: [format!("127.0.0.1:{port}"), format!("localhost:{port}")],
            origins: [format!("http://127.0.0.1:{port}"), format!("http://localhost:{port}")],
            msgs,
        })
    }
}

#[cfg(unix)]
fn write_private(file: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = file.with_extension("tmp");
    let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    f.write_all(text.as_bytes())?;
    fs::rename(tmp, file)
}

// The data folder is the person's own (LOCALAPPDATA), which other users can't read.
#[cfg(not(unix))]
fn write_private(file: &Path, text: &str) -> std::io::Result<()> {
    let tmp = file.with_extension("tmp");
    fs::write(&tmp, text)?;
    fs::rename(tmp, file)
}

pub struct Answer {
    pub status: u16,
    pub kind: &'static str,
    pub body: Vec<u8>,
}

impl Answer {
    fn json(status: u16, v: &impl Serialize) -> Answer {
        Answer { status, kind: "application/json", body: serde_json::to_vec(v).unwrap_or_default() }
    }

    fn error(status: u16, message: &str) -> Answer {
        Answer::json(status, &json!({ "error": message }))
    }

    pub fn into_response(self) -> Response<std::io::Cursor<Vec<u8>>> {
        let mut r = Response::from_data(self.body).with_status_code(self.status);
        for (name, value) in [
            ("Content-Type", self.kind),
            ("Cache-Control", "no-store"),
            ("X-Content-Type-Options", "nosniff"),
            ("Referrer-Policy", "no-referrer"),
            ("Content-Security-Policy", CSP),
            ("Cross-Origin-Resource-Policy", "same-origin"),
        ] {
            if let Ok(h) = Header::from_bytes(name.as_bytes(), value.as_bytes()) {
                r.add_header(h);
            }
        }
        r
    }
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Answers a request whose path starts with /frames/.
pub fn serve(page: Option<&Page>, mut request: Request, host: Option<&str>, origin: Option<&str>) {
    let method = request.method().as_str().to_string();
    let path = request.url().split('?').next().unwrap_or_default().to_string();
    let mut body = Vec::new();
    if method == "POST" && request.as_reader().take(MAX_BODY + 1).read_to_end(&mut body).is_err() {
        body.clear();
    }
    let answer = match page {
        Some(p) => answer(p, &method, &path, host, origin, &body),
        None => Answer::error(404, "not found"),
    };
    let _ = request.respond(answer.into_response());
}

pub fn answer(p: &Page, method: &str, path: &str, host: Option<&str>, origin: Option<&str>, body: &[u8]) -> Answer {
    if !host.is_some_and(|h| p.hosts.iter().any(|ok| ok.eq_ignore_ascii_case(h))) {
        return Answer::error(403, "unexpected Host");
    }
    let Some(rest) = path.strip_prefix("/frames/") else { return Answer::error(404, "not found") };
    let (key, rest) = rest.split_once('/').unwrap_or((rest, ""));
    if !same(key, &p.key) {
        return Answer::error(404, "not found");
    }
    // A page elsewhere can't learn the key, and even so a request from it carries its own origin.
    if origin.is_some_and(|o| !p.origins.iter().any(|ok| ok == o)) {
        return Answer::error(403, "origin not allowed");
    }
    match (method, rest) {
        ("GET", "") => Answer { status: 200, kind: "text/html; charset=utf-8", body: HTML.as_bytes().to_vec() },
        ("GET", "page.js") => Answer { status: 200, kind: "text/javascript; charset=utf-8", body: JS.as_bytes().to_vec() },
        ("GET", "page.css") => Answer { status: 200, kind: "text/css; charset=utf-8", body: CSS.as_bytes().to_vec() },
        ("GET", "drip.js") => Answer { status: 200, kind: "text/javascript; charset=utf-8", body: DRIP.as_bytes().to_vec() },
        ("GET", r) if r.starts_with("fonts/") => match FONTS.iter().find(|(name, _)| *name == r) {
            Some((_, bytes)) => Answer { status: 200, kind: "font/woff2", body: bytes.to_vec() },
            None => Answer::error(404, "not found"),
        },
        ("GET", "days") => Answer::json(200, &days(&p.dir)),
        ("GET", "skipped") => Answer::json(200, &json!({ "file": super::skipped(now()) })),
        ("GET", r) if r.starts_with("day/") => match valid_day(&r[4..]) {
            Some(d) => Answer::json(200, &day(&p.dir, d)),
            None => Answer::error(404, "no such day"),
        },
        ("GET", r) if r.starts_with("pic/") => picture(&p.dir, &r[4..]),
        ("POST", "delete") => match serde_json::from_slice::<Delete>(body) {
            Ok(d) => delete(p, d),
            Err(e) => Answer::error(400, &format!("invalid body: {e}")),
        },
        ("POST", "project") => match serde_json::from_slice::<Put>(body) {
            Ok(put) => put_in(p, put),
            Err(e) => Answer::error(400, &format!("invalid body: {e}")),
        },
        (_, "" | "page.js" | "page.css" | "drip.js" | "days" | "skipped" | "delete" | "project") => Answer::error(405, "method not allowed"),
        _ => Answer::error(404, "not found"),
    }
}

fn valid_day(s: &str) -> Option<&str> {
    let ok = s.len() == 10 && s.bytes().enumerate().all(|(i, b)| if i == 4 || i == 7 { b == b'-' } else { b.is_ascii_digit() });
    ok.then_some(s)
}

fn valid_picture(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(Serialize)]
struct Day {
    day: String,
    pictures: usize,
}

fn days(dir: &Path) -> Vec<Day> {
    let Ok(entries) = fs::read_dir(dir.join(DIR)) else { return Vec::new() };
    let mut out: Vec<Day> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            valid_day(&name)?;
            let pictures = fs::read_dir(e.path()).map(|f| f.flatten().filter(|f| f.file_name().to_string_lossy().ends_with(".jpg")).count()).unwrap_or(0);
            Some(Day { day: name, pictures })
        })
        .collect();
    out.sort_by(|a, b| b.day.cmp(&a.day));
    out
}

/// A frame as the page shows it, with what the person did to it applied.
#[derive(Serialize, Debug, PartialEq)]
struct Shown {
    ts: f64,
    app: String,
    picture: Option<String>,
    project: Option<String>,
    /// The person put it in its project.
    put: bool,
    shared: bool,
    change: Option<f64>,
    front: Option<f64>,
}

fn day(dir: &Path, day: &str) -> serde_json::Value {
    let folder = dir.join(DIR).join(day);
    let index = lines(&folder);
    let (deleted, put) = edits(&index);
    let share: HashSet<String> = shared().into_iter().collect();
    let mut frames = Vec::new();
    let mut projects = recent_projects(dir);
    let mut listed: HashSet<String> = projects.iter().cloned().collect();
    for p in super::known_projects() {
        if listed.insert(p.clone()) {
            projects.push(p);
        }
    }
    let mut before = None;
    for l in &index {
        let Kind::Frame { app, change, picture, front, .. } = &l.kind else { continue };
        // A frame that kept no picture goes where the picture before it was put, if it's of the same app and project.
        let assigned = match picture.as_deref() {
            Some(h) => {
                let to = put.get(h).copied();
                before = Some((app, &l.project, to));
                to
            }
            None => before.filter(|(a, p, _)| *a == app && *p == &l.project).and_then(|(_, _, to)| to),
        };
        if picture.as_deref().is_some_and(|h| deleted.contains(h)) {
            continue;
        }
        // Only frames whose picture is still here, and the ones that kept none (nothing changed).
        if picture.as_ref().is_some_and(|h| !folder.join(format!("{h}.jpg")).exists()) {
            continue;
        }
        let project = assigned.map(str::to_string).or_else(|| l.project.clone());
        if let Some(p) = &project {
            if listed.insert(p.clone()) {
                projects.push(p.clone());
            }
        }
        frames.push(Shown {
            ts: l.ts,
            app: app.clone(),
            picture: picture.clone(),
            shared: project.as_ref().is_some_and(|p| share.contains(p)),
            project,
            put: assigned.is_some(),
            change: *change,
            front: *front,
        });
    }
    frames.sort_by(|a, b| a.ts.total_cmp(&b.ts));
    json!({ "day": day, "frames": frames, "projects": projects })
}

const RECENT_DAYS: i64 = 30;
const MOST_PROJECTS: usize = 100;

/// The projects this device worked on in the last month, newest first, from its own event log. Read again at most
/// every few minutes, since the log is a few megabytes a day.
fn recent_projects(dir: &Path) -> Vec<String> {
    static CACHE: Mutex<Option<(PathBuf, std::time::Instant, Vec<String>)>> = Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, when, list)) = cache.as_ref() {
        if at == dir && when.elapsed().as_secs() < 300 {
            return list.clone();
        }
    }
    #[derive(Deserialize)]
    struct Logged {
        project: Option<String>,
    }
    let oldest = (chrono::Local::now() - chrono::Duration::days(RECENT_DAYS)).format("events-%Y-%m-%d.jsonl").to_string();
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|f| f.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("events-") && n.ends_with(".jsonl") && n >= oldest.as_str()))
        .collect();
    files.sort();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for file in files.iter().rev() {
        let Ok(text) = fs::read_to_string(file) else { continue };
        for line in text.lines().rev().filter(|l| l.contains("\"project\":")) {
            if let Ok(Logged { project: Some(p) }) = serde_json::from_str(line) {
                // Before 0.1.68 a project could go by its folder's whole Windows path.
                if !p.contains('\\') && seen.insert(p.clone()) {
                    out.push(p);
                }
            }
        }
        if out.len() >= MOST_PROJECTS {
            break;
        }
    }
    out.truncate(MOST_PROJECTS);
    *cache = Some((dir.to_path_buf(), std::time::Instant::now(), out.clone()));
    out
}

fn picture(dir: &Path, rest: &str) -> Answer {
    let Some((d, file)) = rest.split_once('/') else { return Answer::error(404, "not found") };
    let Some(hash) = file.strip_suffix(".jpg") else { return Answer::error(404, "not found") };
    if valid_day(d).is_none() || !valid_picture(hash) {
        return Answer::error(404, "not found");
    }
    match fs::read(dir.join(DIR).join(d).join(file)) {
        Ok(body) => Answer { status: 200, kind: "image/jpeg", body },
        Err(_) => Answer::error(404, "not found"),
    }
}

/// The frame with `picture` in a day's index, and when it was taken.
fn find(dir: &Path, day: &str, picture: &str) -> Option<Line> {
    lines(&dir.join(DIR).join(day)).into_iter().find(|l| matches!(&l.kind, Kind::Frame { picture: Some(h), .. } if h == picture))
}

#[derive(Deserialize)]
struct Delete {
    day: String,
    picture: String,
}

fn delete(p: &Page, d: Delete) -> Answer {
    if valid_day(&d.day).is_none() || !valid_picture(&d.picture) {
        return Answer::error(400, "no such picture");
    }
    let Some(frame) = find(&p.dir, &d.day, &d.picture) else { return Answer::error(404, "no such picture") };
    // The folder it was found in, which isn't the day of its time after the time zone changed.
    let folder = p.dir.join(DIR).join(&d.day);
    let file = folder.join(format!("{}.jpg", d.picture));
    if let Err(e) = fs::remove_file(&file) {
        if e.kind() != std::io::ErrorKind::NotFound {
            return Answer::error(500, &format!("could not delete the picture: {e}"));
        }
    }
    let kind = Kind::FrameDeleted { picture: d.picture, at: frame.ts };
    if let Err(e) = note_in(&folder, &Line { ts: now(), project: None, kind: kind.clone() }) {
        diag!("kairosd: could not note a deleted frame: {e:#}");
    }
    let _ = p.msgs.send(Msg::Event(Event::new(now(), None, kind)));
    Answer::json(200, &json!({ "ok": true }))
}

#[derive(Deserialize)]
struct Put {
    day: String,
    pictures: Vec<String>,
    project: String,
}

fn put_in(p: &Page, put: Put) -> Answer {
    let project = put.project.trim().to_string();
    if valid_day(&put.day).is_none() || put.pictures.is_empty() || put.pictures.len() > MAX_PICTURES || !put.pictures.iter().all(|h| valid_picture(h)) {
        return Answer::error(400, "no such pictures");
    }
    if project.is_empty() || project.len() > 200 || project.chars().any(char::is_control) {
        return Answer::error(400, "that isn't a project name");
    }
    let folder = p.dir.join(DIR).join(&put.day);
    let index = lines(&folder);
    let wanted: HashSet<&str> = put.pictures.iter().map(String::as_str).collect();
    // Two frames of a day can have the same picture.
    let mut taken: BTreeMap<&str, f64> = BTreeMap::new();
    for l in &index {
        if let Kind::Frame { picture: Some(h), .. } = &l.kind {
            if wanted.contains(h.as_str()) {
                taken.entry(h).or_insert(l.ts);
            }
        }
    }
    if taken.len() != wanted.len() {
        return Answer::error(404, "no such pictures");
    }
    let at = taken.values().copied().fold(f64::INFINITY, f64::min);
    let kind = Kind::FrameProject { pictures: taken.keys().map(|h| h.to_string()).collect(), at, to: project };
    if let Err(e) = note_in(&folder, &Line { ts: now(), project: None, kind: kind.clone() }) {
        diag!("kairosd: could not note frames put in a project: {e:#}");
    }
    let _ = p.msgs.send(Msg::Event(Event::new(now(), None, kind)));
    Answer::json(200, &json!({ "ok": true }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frames::{day_dir, keep, note, Image};

    fn page(dir: &Path) -> (Page, std::sync::mpsc::Receiver<Msg>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let p = Page { dir: dir.to_path_buf(), key: "k".repeat(32), hosts: ["127.0.0.1:9".into(), "localhost:9".into()], origins: ["http://127.0.0.1:9".into(), "http://localhost:9".into()], msgs: tx };
        (p, rx)
    }

    fn get(p: &Page, path: &str) -> Answer {
        answer(p, "GET", &format!("/frames/{}/{path}", "k".repeat(32)), Some("127.0.0.1:9"), None, b"")
    }

    fn post(p: &Page, path: &str, body: &str) -> Answer {
        answer(p, "POST", &format!("/frames/{}/{path}", "k".repeat(32)), Some("127.0.0.1:9"), Some("http://127.0.0.1:9"), body.as_bytes())
    }

    fn json_of(a: &Answer) -> serde_json::Value {
        serde_json::from_slice(&a.body).unwrap()
    }

    #[test]
    fn only_the_key_and_our_host_and_origin_get_in() {
        let dir = std::env::temp_dir().join(format!("kairos-page-gate-{}", std::process::id()));
        let (p, _rx) = page(&dir);
        assert_eq!(get(&p, "").status, 200);
        assert_eq!(answer(&p, "GET", "/frames/nope/", Some("127.0.0.1:9"), None, b"").status, 404);
        assert_eq!(answer(&p, "GET", &format!("/frames/{}/", "k".repeat(31)), Some("127.0.0.1:9"), None, b"").status, 404);
        assert_eq!(answer(&p, "GET", &format!("/frames/{}/", "k".repeat(32)), Some("evil.com"), None, b"").status, 403);
        assert_eq!(answer(&p, "GET", &format!("/frames/{}/days", "k".repeat(32)), Some("127.0.0.1:9"), Some("https://evil.com"), b"").status, 403);
        assert_eq!(answer(&p, "POST", &format!("/frames/{}/delete", "k".repeat(32)), Some("127.0.0.1:9"), Some("null"), b"{}").status, 403);
        assert_eq!(get(&p, "pic/2026-01-01/../../frames.json").status, 404);
        assert_eq!(get(&p, &format!("pic/../{}.jpg", "a".repeat(64))).status, 404);
        let html = get(&p, "");
        assert_eq!(html.kind, "text/html; charset=utf-8");
        let r = html.into_response();
        assert!(r.headers().iter().any(|h| h.field.equiv("Referrer-Policy") && h.value == "no-referrer"));
    }

    #[test]
    fn the_page_asks_what_got_no_frames() {
        let dir = std::env::temp_dir().join(format!("kairos-page-skipped-{}", std::process::id()));
        let (p, _rx) = page(&dir);
        let a = get(&p, "skipped");
        assert_eq!(a.status, 200);
        assert!(json_of(&a).get("file").is_some());
        assert_eq!(post(&p, "skipped", "{}").status, 405);
        assert!(HTML.contains("id=\"skipped\"") && JS.contains("call(\"skipped\")"));
    }

    #[test]
    fn what_the_page_moves_at_once_fits_in_a_request() {
        let at_once: usize = JS.split("const MOVE_AT_ONCE = ").nth(1).and_then(|s| s.split(';').next()).unwrap().parse().unwrap();
        let body = json!({ "day": "2026-01-01", "pictures": vec!["a".repeat(64); at_once], "project": "\"".repeat(200) }).to_string();
        assert!(at_once <= MAX_PICTURES && body.len() as u64 <= MAX_BODY, "{} bytes", body.len());
        assert!(JS.contains("pictures.slice(i, i + MOVE_AT_ONCE)"));
    }

    #[test]
    fn every_file_the_page_loads_is_served() {
        let dir = std::env::temp_dir().join(format!("kairos-page-files-{}", std::process::id()));
        let (p, _rx) = page(&dir);
        let mut wanted = Vec::new();
        for (text, start, end) in [(HTML, "src=\"", '"'), (HTML, "href=\"", '"'), (CSS, "url(", ')')] {
            wanted.extend(text.split(start).skip(1).map(|s| s.split(end).next().unwrap().to_string()));
        }
        assert!(wanted.iter().any(|w| w == "drip.js") && wanted.iter().filter(|w| w.starts_with("fonts/")).count() == 4, "{wanted:?}");
        for w in wanted {
            let a = get(&p, &w);
            assert_eq!(a.status, 200, "{w}");
            assert!(!a.body.is_empty(), "{w}");
        }
        assert_eq!(get(&p, "fonts/nope.woff2").status, 404);
        assert_eq!(get(&p, "fonts/funnel-sans.woff2").kind, "font/woff2");
    }

    #[test]
    fn the_project_list_is_this_devices_recent_projects_newest_first() {
        let dir = std::env::temp_dir().join(format!("kairos-page-projects-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (p, _rx) = page(&dir);
        let day = |ago: i64| (chrono::Local::now() - chrono::Duration::days(ago)).format("events-%Y-%m-%d.jsonl").to_string();
        fs::write(dir.join(day(40)), "{\"ts\":1.0,\"project\":\"ada/ancient\",\"kind\":\"present\"}\n").unwrap();
        fs::write(dir.join(day(10)), "{\"ts\":2.0,\"project\":\"ada/old\",\"kind\":\"present\"}\n{\"ts\":3.0,\"project\":\"ada/new\",\"kind\":\"present\"}\n").unwrap();
        fs::write(dir.join(day(0)), "{\"ts\":4.0,\"project\":\"ada/new\",\"kind\":\"present\"}\n{\"ts\":5.0,\"project\":null,\"kind\":\"present\"}\nnot json \"project\":\n").unwrap();
        let shown = json_of(&get(&p, "day/2026-01-01"));
        let projects: Vec<&str> = shown["projects"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        assert_eq!(projects[..2], ["ada/new", "ada/old"]);
        assert!(!projects.contains(&"ada/ancient"), "{projects:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_page_shows_a_day_and_deleting_or_putting_frames_tells_the_server() {
        let dir = std::env::temp_dir().join(format!("kairos-page-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (p, rx) = page(&dir);
        let ts = 1_800_000_000.0;
        let a = keep(&dir, ts, &Image { w: 8, h: 8, rgb: vec![10; 192] }).unwrap();
        let b = keep(&dir, ts + 30.0, &Image { w: 8, h: 8, rgb: vec![200; 192] }).unwrap();
        let frame = |at: f64, picture: Option<&str>, project: Option<&str>| Line {
            ts: at,
            project: project.map(Into::into),
            kind: Kind::Frame { app: "krita".into(), change: Some(0.5), picture: picture.map(Into::into), front: Some(30.0), pointer: None },
        };
        note(&dir, ts, &frame(ts, Some(&a), None)).unwrap();
        note(&dir, ts, &frame(ts + 30.0, Some(&b), Some("ada/ship"))).unwrap();
        note(&dir, ts, &frame(ts + 60.0, None, Some("ada/ship"))).unwrap();
        let day = day_dir(&dir, ts).file_name().unwrap().to_string_lossy().into_owned();

        let days = json_of(&get(&p, "days"));
        assert_eq!(days, json!([{ "day": day, "pictures": 2 }]));
        let shown = json_of(&get(&p, &format!("day/{day}")));
        assert_eq!(shown["frames"].as_array().unwrap().len(), 3);
        assert_eq!(shown["frames"][0]["project"], serde_json::Value::Null);
        assert_eq!(shown["projects"], json!(["ada/ship"]));
        let pic = get(&p, &format!("pic/{day}/{a}.jpg"));
        assert_eq!((pic.status, pic.kind), (200, "image/jpeg"));

        let put = post(&p, "project", &json!({ "day": day, "pictures": [a], "project": " ada/ship " }).to_string());
        assert_eq!(put.status, 200);
        match rx.try_recv().unwrap() {
            Msg::Event(Event { kind: Kind::FrameProject { pictures, at, to }, .. }) => assert_eq!((pictures, at, to), (vec![a.clone()], ts, "ada/ship".to_string())),
            _ => panic!("not a frame_project"),
        }
        let shown = json_of(&get(&p, &format!("day/{day}")));
        assert_eq!((shown["frames"][0]["project"].as_str(), shown["frames"][0]["put"].as_bool()), (Some("ada/ship"), Some(true)));
        assert_eq!(post(&p, "project", &json!({ "day": day, "pictures": ["f".repeat(64)], "project": "x" }).to_string()).status, 404);
        assert_eq!(post(&p, "project", &json!({ "day": day, "pictures": [a], "project": "" }).to_string()).status, 400);

        assert_eq!(post(&p, "delete", &json!({ "day": day, "picture": b }).to_string()).status, 200);
        match rx.try_recv().unwrap() {
            Msg::Event(Event { kind: Kind::FrameDeleted { picture, at }, .. }) => assert_eq!((picture, at), (b.clone(), ts + 30.0)),
            _ => panic!("not a frame_deleted"),
        }
        assert!(!day_dir(&dir, ts).join(format!("{b}.jpg")).exists());
        let shown = json_of(&get(&p, &format!("day/{day}")));
        assert_eq!(shown["frames"].as_array().unwrap().len(), 2, "the deleted one is gone");
        assert_eq!(get(&p, &format!("pic/{day}/{b}.jpg")).status, 404);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn frames_without_a_picture_move_with_the_one_before_them() {
        let _g = crate::frames::tests::SHARED.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("kairos-page-still-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (p, rx) = page(&dir);
        let ts = 1_800_000_000.0;
        let a = keep(&dir, ts, &Image { w: 8, h: 8, rgb: vec![10; 192] }).unwrap();
        let b = keep(&dir, ts, &Image { w: 8, h: 8, rgb: vec![200; 192] }).unwrap();
        let taken = [
            ("krita", None, Some("ada/ship")),
            ("krita", Some(&a), Some("ada/ship")),
            ("krita", None, Some("ada/ship")),
            ("krita", None, None),
            ("blender", None, Some("ada/ship")),
            ("krita", None, Some("ada/ship")),
            ("krita", Some(&b), Some("ada/ship")),
            ("krita", None, Some("ada/ship")),
        ];
        for (i, (app, picture, project)) in taken.into_iter().enumerate() {
            let kind = Kind::Frame { app: app.into(), change: Some(0.0), picture: picture.cloned(), front: Some(30.0), pointer: None };
            note(&dir, ts, &Line { ts: ts + 30.0 * i as f64, project: project.map(Into::into), kind }).unwrap();
        }
        crate::frames::set(&dir, Some(crate::frames::Settings { apps: Vec::new(), share: vec!["ada/art".into()] }));
        let day = day_dir(&dir, ts).file_name().unwrap().to_string_lossy().into_owned();
        let shown = || -> Vec<(Option<String>, bool)> {
            let day = json_of(&get(&p, &format!("day/{day}")));
            day["frames"].as_array().unwrap().iter().map(|f| (f["project"].as_str().map(Into::into), f["shared"].as_bool().unwrap())).collect()
        };
        let put = |to: &str| {
            assert_eq!(post(&p, "project", &json!({ "day": day, "pictures": [a], "project": to }).to_string()).status, 200);
            match rx.try_recv().unwrap() {
                Msg::Event(Event { kind: Kind::FrameProject { pictures, .. }, .. }) => assert_eq!(pictures, vec![a.clone()]),
                _ => panic!("not a frame_project"),
            }
        };
        let (ship, art) = ((Some("ada/ship".to_string()), false), (Some("ada/art".to_string()), true));
        let was = shown();
        let moved = vec![ship.clone(), art.clone(), art.clone(), (None, false), ship.clone(), art.clone(), ship.clone(), ship.clone()];
        put("ada/art");
        assert_eq!(shown(), moved);
        put("ada/ship");
        assert_eq!(shown(), was, "back where they were");
        put("ada/art");
        assert_eq!(post(&p, "delete", &json!({ "day": day, "picture": a }).to_string()).status, 200);
        assert_eq!(shown(), [&moved[..1], &moved[2..]].concat(), "only the picture is deleted");
        crate::frames::set(&dir, None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_picture_taken_twice_in_a_day_moves_and_goes_as_one() {
        let dir = std::env::temp_dir().join(format!("kairos-page-twice-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (p, rx) = page(&dir);
        let ts = 1_800_000_000.0;
        let a = keep(&dir, ts, &Image { w: 8, h: 8, rgb: vec![10; 192] }).unwrap();
        for at in [ts, ts + 60.0] {
            let kind = Kind::Frame { app: "krita".into(), change: Some(0.5), picture: Some(a.clone()), front: Some(30.0), pointer: None };
            note(&dir, ts, &Line { ts: at, project: None, kind }).unwrap();
        }
        let day = day_dir(&dir, ts).file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(post(&p, "project", &json!({ "day": day, "pictures": [a], "project": "ada/ship" }).to_string()).status, 200);
        match rx.try_recv().unwrap() {
            Msg::Event(Event { kind: Kind::FrameProject { pictures, at, .. }, .. }) => assert_eq!((pictures, at), (vec![a.clone()], ts)),
            _ => panic!("not a frame_project"),
        }
        let shown = json_of(&get(&p, &format!("day/{day}")));
        assert!(shown["frames"].as_array().unwrap().iter().all(|f| f["project"] == "ada/ship"), "{shown}");
        assert_eq!(post(&p, "delete", &json!({ "day": day, "picture": a }).to_string()).status, 200);
        assert_eq!(json_of(&get(&p, &format!("day/{day}")))["frames"], json!([]));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_frame_filed_under_another_day_is_deleted_and_moved_where_it_is() {
        // After a time zone change a frame's time can fall on another day than the folder it was kept in.
        let dir = std::env::temp_dir().join(format!("kairos-page-tz-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (p, _rx) = page(&dir);
        let ts = 1_800_000_000.0;
        let a = keep(&dir, ts, &Image { w: 8, h: 8, rgb: vec![10; 192] }).unwrap();
        let b = keep(&dir, ts, &Image { w: 8, h: 8, rgb: vec![200; 192] }).unwrap();
        let frame = |picture: &str| Line {
            ts,
            project: None,
            kind: Kind::Frame { app: "krita".into(), change: Some(0.5), picture: Some(picture.into()), front: Some(30.0), pointer: None },
        };
        note(&dir, ts, &frame(&a)).unwrap();
        note(&dir, ts, &frame(&b)).unwrap();
        let other = "2001-02-03";
        fs::rename(day_dir(&dir, ts), dir.join(DIR).join(other)).unwrap();

        assert_eq!(post(&p, "delete", &json!({ "day": other, "picture": a }).to_string()).status, 200);
        assert!(!dir.join(DIR).join(other).join(format!("{a}.jpg")).exists());
        assert_eq!(post(&p, "project", &json!({ "day": other, "pictures": [b], "project": "ada/ship" }).to_string()).status, 200);
        let shown = json_of(&get(&p, &format!("day/{other}")));
        let frames = shown["frames"].as_array().unwrap();
        assert_eq!(frames.len(), 1, "the deleted one is gone");
        assert_eq!(frames[0]["project"], "ada/ship");
        assert!(!day_dir(&dir, ts).exists(), "nothing went to the day of its time");
        fs::remove_dir_all(&dir).unwrap();
    }
}
