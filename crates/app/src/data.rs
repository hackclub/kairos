//! What the screens show, worked out from this device's own log with the same rule the server credits by.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::path::Path;

use chrono::{Days, Local, NaiveDate};
use kairos_core::credit::{agent_turns, CreditClass, Renames, Rule, TURN_MAX_SECS};
use kairos_core::event::{day_start, load_events_with, log_files, Event, Kind as EventKind, Via};
use kairos_core::{total_secs, union, Interval};

/// Work in one project with less than this between two moments of it (yours or your agent's) is one session.
const SESSION_GAP: f64 = 15.0 * 60.0;
/// The last session is still going when its last moment is this recent.
const LIVE: f64 = 3.0 * 60.0;
/// Events this far outside a day can change what it is credited.
const AROUND: f64 = 2.0 * TURN_MAX_SECS;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Work {
    Typing,
    Reading,
    Editing,
    Testing,
    Terminal,
    Making,
    Bridge,
    Trip,
    Remote,
    Other,
}

impl Work {
    pub const ALL: [Work; 10] =
        [Work::Typing, Work::Reading, Work::Editing, Work::Testing, Work::Terminal, Work::Making, Work::Bridge, Work::Trip, Work::Remote, Work::Other];

    fn of(class: CreditClass) -> Work {
        match class {
            CreditClass::Typing => Work::Typing,
            CreditClass::Reading => Work::Reading,
            CreditClass::Editing => Work::Editing,
            CreditClass::Testing => Work::Testing,
            CreditClass::Terminal => Work::Terminal,
            CreditClass::Making => Work::Making,
            CreditClass::Bridge => Work::Bridge,
            CreditClass::Trip => Work::Trip,
            CreditClass::Remote => Work::Remote,
            CreditClass::WebAgent | CreditClass::Docs => Work::Other,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Work::Typing => "Typing",
            Work::Reading => "Reading",
            Work::Editing => "Editing",
            Work::Testing => "Testing",
            Work::Terminal => "Terminal",
            Work::Making => "Making",
            Work::Bridge => "Bridging time",
            Work::Trip => "Trips",
            Work::Remote => "Phone and web",
            Work::Other => "Other",
        }
    }

    /// The site's colors.
    pub fn color(self) -> [u8; 3] {
        match self {
            Work::Typing => [0xff, 0xd1, 0x66],
            Work::Reading => [0x6e, 0xe7, 0xc8],
            Work::Editing => [0xff, 0x8f, 0xab],
            Work::Testing => [0x8f, 0xd3, 0xff],
            Work::Terminal => [0xc3, 0xc8, 0xf5],
            Work::Making => [0xe9, 0xa6, 0xf0],
            Work::Bridge => [0xa8, 0xe6, 0xa3],
            Work::Trip => [0xd0, 0xb3, 0xff],
            Work::Remote => [0xff, 0xc2, 0xdd],
            Work::Other => [0xd9, 0xd6, 0xe8],
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Span {
    pub start: f64,
    pub end: f64,
    pub work: Work,
    pub project: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    pub start: f64,
    pub end: f64,
    pub project: Option<String>,
    pub tools: Vec<String>,
    pub secs: f64,
    pub files: usize,
    pub commits: usize,
    pub live: bool,
}

pub type ByWork = BTreeMap<Work, f64>;

#[derive(Debug, Clone, PartialEq)]
pub struct Project {
    pub name: Option<String>,
    pub secs: f64,
    pub work: ByWork,
    pub tools: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Day {
    pub date: NaiveDate,
    pub start: f64,
    pub end: f64,
    pub spans: Vec<Span>,
    pub agents: Vec<(Interval, Option<String>)>,
    pub sessions: Vec<Session>,
    /// Most time first.
    pub projects: Vec<Project>,
    pub work: ByWork,
    pub secs: f64,
    pub agent_secs: f64,
}

fn midnight(date: NaiveDate) -> f64 {
    day_start(&Local, date)
}

fn after(date: NaiveDate, days: u64) -> NaiveDate {
    date.checked_add_days(Days::new(days)).unwrap_or(date)
}

/// This device's log for some days in a row.
pub struct Log {
    /// In order of time.
    events: Vec<Event>,
    renames: Renames,
}

impl Log {
    /// kairosd files an event by the day it writes it, so what a day is credited can be in the files on either side of it:
    /// a prompt just after midnight, or work in a time zone further west than the one before.
    pub fn read(dir: &Path, first: NaiveDate, last: NaiveDate) -> Log {
        let day_before = first.checked_sub_days(Days::new(1)).unwrap_or(first);
        let (from, to) = (midnight(first) - AROUND, midnight(after(last, 1)) + AROUND);
        let mut events = Vec::new();
        let mut moves = Vec::new();
        for (date, path) in log_files(dir).into_iter().filter_map(|p| Some((date_of(&p)?, p))) {
            if date < day_before {
                continue;
            }
            if date > after(last, 1) {
                moves.extend(moves_in(&path));
                continue;
            }
            let _ = load_events_with(&path, |e| {
                moves.extend(move_of(&e));
                if (from..to).contains(&e.ts) {
                    events.push(e);
                }
            });
        }
        events.sort_by(|a, b| a.ts.total_cmp(&b.ts));
        Log { events, renames: renames(moves) }
    }

    pub fn day(&self, date: NaiveDate, now: f64) -> Day {
        let at = |t: f64| self.events.partition_point(|e| e.ts < t);
        day(date, &self.events[at(midnight(date) - AROUND)..at(midnight(after(date, 1)) + AROUND)], &self.renames, now)
    }
}

pub fn load(dir: &Path, date: NaiveDate, now: f64) -> Day {
    Log::read(dir, date, date).day(date, now)
}

fn date_of(log: &Path) -> Option<NaiveDate> {
    log.file_stem()?.to_str()?.strip_prefix("events-")?.parse().ok()
}

/// A project's old id, its new one, and when it moved.
type Move = (String, String, f64);

fn move_of(e: &Event) -> Option<Move> {
    match &e.kind {
        EventKind::ProjectAlias { from } => Some((from.clone(), e.project.clone()?, e.ts)),
        _ => None,
    }
}

fn moves_in(path: &Path) -> Vec<Move> {
    let Ok(file) = std::fs::File::open(path) else { return Vec::new() };
    let lines = BufReader::new(file).lines().map_while(Result::ok).filter(|l| l.contains("project_alias"));
    lines.filter_map(|l| move_of(&serde_json::from_str(&l).ok()?)).collect()
}

/// Each old id and the one it goes by now, as the server's `aliases::resolve` has it.
fn renames(mut moves: Vec<Move>) -> Renames {
    moves.sort_by(|a, b| a.2.total_cmp(&b.2));
    let mut parent = Renames::new();
    for (from, to, _) in moves.into_iter().filter(|m| m.0 != m.1) {
        parent.remove(&to);
        parent.insert(from, to);
    }
    let newest = |id: &String| {
        let (mut cur, mut seen) = (id, BTreeSet::from([id]));
        while let Some(next) = parent.get(cur).filter(|n| seen.insert(*n)) {
            cur = next;
        }
        cur.clone()
    };
    parent.keys().map(|id| (id.clone(), newest(id))).filter(|(id, new)| id != new).collect()
}

fn named<'a>(renames: &'a Renames, project: Option<&'a str>) -> Option<&'a str> {
    project.map(|p| renames.get(p).map_or(p, String::as_str))
}

/// The folder part of a project id says whose it is; two projects can share the rest.
pub fn short(project: &str) -> &str {
    project.rsplit('/').next().unwrap_or(project)
}

fn day(date: NaiveDate, events: &[Event], renames: &Renames, now: f64) -> Day {
    let start = midnight(date);
    let end = midnight(after(date, 1));
    let clip = |(a, b): Interval| (b > start && a < end).then(|| (a.max(start), b.min(end)));

    let mut spans: Vec<Span> = Rule::CURRENT
        .apply_renamed(events, &[], renames)
        .into_iter()
        .filter_map(|c| clip((c.start, c.end)).map(|(a, b)| Span { start: a, end: b, work: Work::of(c.class), project: named(renames, c.project.as_deref()).map(str::to_string) }))
        .collect();
    spans.sort_by(|a, b| a.start.total_cmp(&b.start));
    let agents: Vec<(Interval, Option<String>)> =
        agent_turns(events).into_iter().filter_map(|(iv, p)| Some((clip((iv.0, iv.1.min(now)))?, named(renames, p).map(str::to_string)))).collect();

    let mut work = ByWork::new();
    for s in &spans {
        *work.entry(s.work).or_default() += s.end - s.start;
    }
    // Nothing of a day that is over is still going.
    let sessions = sessions(&spans, &agents, events, renames, if now < end { now } else { f64::INFINITY });
    let projects = projects(&spans, &sessions);
    Day {
        date,
        start,
        end,
        secs: work.values().sum(),
        agent_secs: total_secs(&union(agents.iter().map(|a| a.0).collect())),
        spans,
        agents,
        sessions,
        projects,
        work,
    }
}

fn projects(spans: &[Span], sessions: &[Session]) -> Vec<Project> {
    let mut by: BTreeMap<Option<&str>, ByWork> = BTreeMap::new();
    for s in spans {
        *by.entry(s.project.as_deref()).or_default().entry(s.work).or_default() += s.end - s.start;
    }
    let mut out: Vec<Project> = by
        .into_iter()
        .map(|(name, work)| {
            let mut tools = Vec::new();
            for t in sessions.iter().filter(|s| s.project.as_deref() == name).flat_map(|s| &s.tools) {
                if !tools.contains(t) {
                    tools.push(t.clone());
                }
            }
            Project { name: name.map(str::to_string), secs: work.values().sum(), work, tools }
        })
        .collect();
    out.sort_by(|a, b| b.secs.total_cmp(&a.secs));
    out
}

fn sessions(spans: &[Span], agents: &[(Interval, Option<String>)], events: &[Event], renames: &Renames, now: f64) -> Vec<Session> {
    let mut by: BTreeMap<Option<&str>, Vec<Interval>> = BTreeMap::new();
    for s in spans {
        by.entry(s.project.as_deref()).or_default().push((s.start, s.end));
    }
    let mut out = Vec::new();
    for (project, own) in by {
        let running = agents.iter().filter(|(_, p)| p.as_deref() == project && project.is_some()).map(|(iv, _)| *iv);
        let all = union(own.iter().copied().chain(running).collect());
        let mut blocks: Vec<Interval> = Vec::new();
        for iv in all {
            match blocks.last_mut() {
                Some(last) if iv.0 - last.1 < SESSION_GAP => last.1 = last.1.max(iv.1),
                _ => blocks.push(iv),
            }
        }
        for (a, b) in blocks {
            // A session is the person's: it starts and ends with their own time, whatever an agent did around it.
            let mine: Vec<Interval> = own.iter().copied().filter(|iv| iv.0 < b && iv.1 > a).collect();
            let (Some(first), Some(last)) = (mine.iter().map(|i| i.0).min_by(f64::total_cmp), mine.iter().map(|i| i.1).max_by(f64::total_cmp)) else {
                continue;
            };
            let mut s = Session {
                start: first,
                end: last,
                project: project.map(str::to_string),
                tools: Vec::new(),
                secs: mine.iter().map(|i| i.1 - i.0).sum(),
                files: 0,
                commits: 0,
                live: now - last < LIVE,
            };
            facts(&mut s, events, renames);
            out.push(s);
        }
    }
    out.sort_by(|a, b| a.start.total_cmp(&b.start));
    // Only one project can be the one in front now.
    let newest = out.iter().map(|s| s.end).fold(f64::MIN, f64::max);
    for s in &mut out {
        s.live &= s.end == newest;
    }
    out
}

fn facts(s: &mut Session, events: &[Event], renames: &Renames) {
    // A save or a commit lands a little after the typing that led to it.
    let near = events.iter().filter(|e| e.ts >= s.start - 60.0 && e.ts <= s.end + 60.0);
    let (mut files, mut commits) = (BTreeSet::new(), BTreeSet::new());
    let (mut agents, mut editors): (BTreeMap<String, usize>, BTreeMap<String, usize>) = Default::default();
    for e in near.filter(|e| s.project.is_some() && named(renames, e.project.as_deref()) == s.project.as_deref()) {
        match &e.kind {
            EventKind::Prompt { .. } => {
                if let Some(h) = &e.harness {
                    *agents.entry(tool_name(h)).or_default() += 1;
                }
            }
            EventKind::Heartbeat { editor, path, write, .. } => {
                if let Some(name) = editor {
                    *editors.entry(editor_name(name)).or_default() += 1;
                }
                if let (true, Some(p)) = (write, path) {
                    files.insert(p.as_str());
                }
            }
            EventKind::FileSave { paths, .. } => files.extend(paths.iter().map(String::as_str)),
            EventKind::AgentEdit { path, .. } => {
                files.insert(path.as_str());
            }
            EventKind::Commit { sha, via, .. } if !matches!(via, Some(Via::Arrived | Via::Rebase | Via::Unknown)) => {
                commits.insert(sha.as_str());
            }
            _ => {}
        }
    }
    let most_used = |m: BTreeMap<String, usize>| {
        let mut v: Vec<_> = m.into_iter().collect();
        v.sort_by_key(|t| std::cmp::Reverse(t.1));
        v.into_iter().map(|t| t.0)
    };
    s.tools = most_used(agents).collect();
    for editor in most_used(editors) {
        if !s.tools.contains(&editor) {
            s.tools.push(editor);
        }
    }
    s.files = files.len();
    s.commits = commits.len();
}

pub fn tool_name(id: &str) -> String {
    match id {
        "claude-code" => "Claude Code",
        "codex" => "Codex",
        "cursor" => "Cursor",
        "copilot" => "GitHub Copilot",
        "copilot-cli" => "Copilot CLI",
        "antigravity" => "Antigravity",
        "gemini-cli" => "Gemini CLI",
        "cline" => "Cline",
        "roo-code" => "Roo Code",
        "kilo" => "Kilo",
        "opencode" => "OpenCode",
        "qwen-code" => "Qwen Code",
        "pi" => "Pi",
        "hermes" => "Hermes",
        "amp" => "Amp",
        "freebuff" => "Freebuff",
        other => other,
    }
    .to_string()
}

fn editor_name(id: &str) -> String {
    match id.to_ascii_lowercase().as_str() {
        "vscode" | "vs code" | "visual studio code" => "VS Code",
        "cursor" => "Cursor",
        "windsurf" => "Windsurf",
        "vscodium" => "VSCodium",
        "zed" => "Zed",
        "neovim" | "nvim" => "Neovim",
        "vim" => "Vim",
        "sublime" | "sublime text" => "Sublime Text",
        "godot" => "Godot",
        "intellij" | "intellijidea" | "intellij idea" => "IntelliJ IDEA",
        "pycharm" => "PyCharm",
        "webstorm" => "WebStorm",
        "androidstudio" | "android studio" => "Android Studio",
        _ => return id.to_string(),
    }
    .to_string()
}

/// Like the dashboard writes it.
pub fn duration(secs: f64) -> String {
    let m = (secs.max(0.0) / 60.0).round() as i64;
    match m / 60 {
        0 => format!("{m}m"),
        h if m % 60 == 0 => format!("{h}h"),
        h => format!("{h}h {:02}m", m % 60),
    }
}

/// The kind of work that fills most of `[a, b)`, when any does.
pub fn mostly(spans: &[Span], a: f64, b: f64, project: Option<Option<&str>>) -> Option<Work> {
    let mut by = ByWork::new();
    for s in spans.iter().filter(|s| s.end > a && s.start < b && project.is_none_or(|p| p == s.project.as_deref())) {
        *by.entry(s.work).or_default() += s.end.min(b) - s.start.max(a);
    }
    by.into_iter().max_by(|x, y| x.1.total_cmp(&y.1)).map(|x| x.0)
}

#[cfg(test)]
mod tests {
    use kairos_core::event::Class;

    use super::*;

    fn date() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 3, 4).unwrap()
    }

    fn present(ts: f64) -> Event {
        Event::new(ts, None, EventKind::Present { input: Some("fffffffffffffff".into()), keys: None, injected: None })
    }

    fn focus(ts: f64, project: Option<&str>, class: Class) -> Event {
        Event::new(ts, project.map(String::from), EventKind::Focus { class, app: None, testing: None, editor: None })
    }

    /// Testing time, which needs nothing else to be credited.
    fn block(out: &mut Vec<Event>, project: &str, from: f64, minutes: usize) {
        out.push(focus(from, Some(project), Class::Testing));
        out.extend((1..=minutes).map(|m| present(from + m as f64 * 60.0)));
        out.push(focus(from + minutes as f64 * 60.0, None, Class::Other));
    }

    #[test]
    fn a_long_break_or_another_project_starts_a_new_session() {
        let h = midnight(date()) + 10.0 * 3600.0;
        let mut ev = Vec::new();
        block(&mut ev, "a/one", h, 10);
        block(&mut ev, "a/one", h + 20.0 * 60.0, 10);
        block(&mut ev, "a/two", h + 31.0 * 60.0, 5);
        block(&mut ev, "a/one", h + 120.0 * 60.0, 10);
        let d = day(date(), &ev, &Renames::new(), h + 86400.0);
        let seen: Vec<(&str, i64)> = d.sessions.iter().map(|s| (s.project.as_deref().unwrap(), ((s.start - h) / 60.0).round() as i64)).collect();
        assert_eq!(seen, [("a/one", 0), ("a/two", 31), ("a/one", 120)]);
        assert!(d.secs > 30.0 * 60.0);
        assert!((d.sessions.iter().map(|s| s.secs).sum::<f64>() - d.secs).abs() < 1e-6, "the sessions add up to the day");
        assert!((d.projects.iter().map(|p| p.secs).sum::<f64>() - d.secs).abs() < 1e-6, "so do the projects");
        assert!((d.spans.iter().map(|s| s.end - s.start).sum::<f64>() - d.secs).abs() < 1e-6);
        assert!(d.sessions.iter().all(|s| !s.live));
        assert!(day(date(), &ev, &Renames::new(), h + 130.0 * 60.0).sessions.last().unwrap().live);
    }

    #[test]
    fn work_past_midnight_is_split_between_its_days() {
        let m = midnight(date());
        let mut ev = Vec::new();
        block(&mut ev, "a/one", m - 600.0, 20);
        let (before, after) = (day(date().pred_opt().unwrap(), &ev, &Renames::new(), m + 86400.0), day(date(), &ev, &Renames::new(), m + 86400.0));
        assert_eq!((before.secs.round(), after.secs.round()), (600.0, 600.0));
        assert_eq!(after.sessions[0].start, m);
    }

    #[test]
    fn the_day_before_is_read_from_its_own_file() {
        let dir = tempfile::tempdir().unwrap();
        let m = midnight(date());
        let mut ev = Vec::new();
        block(&mut ev, "a/one", m - 600.0, 20);
        write(dir.path(), date().pred_opt().unwrap(), &ev.iter().filter(|e| e.ts < m).collect::<Vec<_>>());
        write(dir.path(), date(), &ev.iter().filter(|e| e.ts >= m).collect::<Vec<_>>());
        assert_eq!(load(dir.path(), date(), m + 86400.0).secs.round(), 600.0);
        assert_eq!(load(dir.path(), date().succ_opt().unwrap(), m + 2.0 * 86400.0).secs, 0.0);
    }

    fn write(dir: &Path, d: NaiveDate, ev: &[&Event]) {
        let text: String = ev.iter().map(|e| serde_json::to_string(e).unwrap() + "\n").collect();
        std::fs::write(dir.join(format!("events-{d}.jsonl")), text).unwrap();
    }

    #[test]
    fn work_filed_under_the_day_after_counts_on_its_own_day() {
        let dir = tempfile::tempdir().unwrap();
        let mut ev = Vec::new();
        block(&mut ev, "a/one", midnight(date()) + 10.0 * 3600.0, 20);
        write(dir.path(), date().succ_opt().unwrap(), &ev.iter().collect::<Vec<_>>());
        let m = midnight(date()) + 3.0 * 86400.0;
        assert_eq!(load(dir.path(), date(), m).secs.round(), 1200.0);
        assert_eq!(load(dir.path(), date().succ_opt().unwrap(), m).secs, 0.0);
    }

    /// The server credits the whole history at once and then cuts it into days.
    #[test]
    fn a_day_read_alone_has_what_the_whole_history_gives_it() {
        let (days, mut seed) = (6, 7u64);
        let mut roll = |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        let first = midnight(date());
        let line = |ts: f64, project: &str, rest: &str| -> Event {
            serde_json::from_str(&format!(r#"{{"v":1,"ts":{ts},"project":"{project}","harness":"codex",{rest}}}"#)).unwrap()
        };
        let mut ev = Vec::new();
        let mut t = first + 600.0;
        while t < first + f64::from(days) * 86400.0 - 7200.0 {
            let project = ["a/one", "a/two", "old"][roll(3) as usize];
            let class = [Class::Terminal, Class::Editor, Class::Other, Class::Testing][roll(4) as usize];
            ev.push(focus(t, Some(project), class));
            for _ in 0..roll(8) {
                t += 60.0;
                ev.push(present(t));
            }
            let session = roll(3);
            ev.push(line(t, project, &format!(r#""kind":"prompt","words":{},"pasted":false,"session":"{session}""#, 5 + roll(90))));
            t += roll(900) as f64;
            ev.push(line(t, project, &format!(r#""kind":"reply_done","session":"{session}","reply_words":{},"tools":2,"files_changed":1"#, roll(400))));
            // Mostly short gaps, sometimes hours.
            t += if roll(9) == 0 { roll(6 * 3600) } else { roll(240) } as f64;
        }
        ev.push(Event::new(t, Some("a/one".into()), EventKind::ProjectAlias { from: "old".into() }));
        let dir = tempfile::tempdir().unwrap();
        let on = |n: u32| after(date(), n.into());
        for n in 0..=days {
            write(dir.path(), on(n), &ev.iter().filter(|e| e.ts >= midnight(on(n)) && e.ts < midnight(on(n + 1))).collect::<Vec<_>>());
        }
        let renames = Renames::from([("old".to_string(), "a/one".to_string())]);
        let mut total = 0.0;
        for n in 0..days {
            let (alone, whole) = (load(dir.path(), on(n), t), day(on(n), &ev, &renames, t));
            assert!((alone.secs - whole.secs).abs() < 1e-3, "day {n}: {} and {}", alone.secs, whole.secs);
            assert_eq!(alone.projects, whole.projects, "day {n}");
            total += alone.secs;
        }
        assert!(total > 3600.0 * 5.0, "{total}");
    }

    #[test]
    fn a_renamed_project_is_one_project() {
        let dir = tempfile::tempdir().unwrap();
        let h = midnight(date()) + 10.0 * 3600.0;
        let mut ev = Vec::new();
        block(&mut ev, "Lowkey", h, 10);
        block(&mut ev, "bri/lowkey", h + 660.0, 10);
        write(dir.path(), date(), &ev.iter().collect::<Vec<_>>());
        let moved = |from: &str, to: &str, ts| Event::new(ts, Some(to.into()), EventKind::ProjectAlias { from: from.into() });
        write(dir.path(), date().checked_add_days(Days::new(5)).unwrap(), &[&moved("Lowkey", "bri/lowkey", h + 5.0 * 86400.0)]);
        let d = load(dir.path(), date(), h + 6.0 * 86400.0);
        assert_eq!(d.projects.iter().map(|p| p.name.as_deref()).collect::<Vec<_>>(), [Some("bri/lowkey")]);
        assert_eq!(d.sessions.len(), 1);
        let back = [("a", "b", 1.0), ("b", "c", 2.0), ("c", "a", 3.0)].map(|(f, t, at)| (f.to_string(), t.to_string(), at));
        assert_eq!(renames(back.to_vec()), [("b", "a"), ("c", "a")].map(|(f, t)| (f.to_string(), t.to_string())).into());
    }

    #[test]
    fn a_session_counts_each_file_and_commit_once() {
        let h = midnight(date()) + 10.0 * 3600.0;
        let mut ev = Vec::new();
        block(&mut ev, "a/one", h, 10);
        let p = || Some("a/one".to_string());
        let edit = |path: &str| EventKind::AgentEdit { session: "s".into(), path: path.into(), added: 1, removed: 0 };
        let commit = |sha: &str, via| EventKind::Commit { sha: sha.into(), files: 1, added: 1, removed: 0, authored: None, committed: None, via, changes: vec![], replaces: None, not_before: None };
        let beat = |ts: f64| Event::new(ts, p(), EventKind::Heartbeat { at: ts, editor: Some("vscode".into()), language: None, category: None, path: None, write: false, ai_lines: None, human_lines: None, cursor: None });
        ev.extend([beat(h + 20.0), beat(h + 30.0)]);
        let prompt = r#"{"v":1,"ts":0,"project":"a/one","harness":"codex","kind":"prompt","words":9,"pasted":false,"session":"s"}"#;
        ev.push(Event { ts: h + 40.0, ..serde_json::from_str(prompt).unwrap() });
        ev.push(Event::new(h + 60.0, p(), edit("a.rs")));
        ev.push(Event::new(h + 70.0, p(), edit("a.rs")));
        ev.push(Event::new(h + 80.0, p(), EventKind::FileSave { count: 1, paths: vec!["b.rs".into()] }));
        ev.push(Event::new(h + 90.0, Some("a/two".into()), edit("c.rs")));
        ev.push(Event::new(h + 95.0, p(), commit("1", Some(Via::Commit))));
        ev.push(Event::new(h + 96.0, p(), commit("2", Some(Via::Arrived))));
        ev.sort_by(|a, b| a.ts.total_cmp(&b.ts));
        let d = day(date(), &ev, &Renames::new(), h + 86400.0);
        assert_eq!((d.sessions[0].files, d.sessions[0].commits), (2, 1));
        assert_eq!(d.sessions[0].tools, ["Codex", "VS Code"], "AI tools first");
    }

    #[test]
    fn durations_match_the_dashboard() {
        assert_eq!([0.0, 1560.0, 3600.0, 3840.0].map(duration), ["0m", "26m", "1h", "1h 04m"]);
    }
}
