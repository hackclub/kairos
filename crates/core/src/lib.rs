pub mod account;
pub mod alive;
pub mod brand;
pub mod child;
pub mod credit;
pub mod event;
pub mod exclude;
#[cfg(target_os = "linux")]
pub mod gnome_extension;
pub mod godot;
#[cfg(feature = "client")]
pub mod http;
pub mod labels;
#[cfg(feature = "client")]
pub mod loopback;
mod parse;
#[cfg(feature = "client")]
pub mod pairing;
pub mod paths;
pub mod pkce;
pub mod project;
pub mod remote;
pub mod secret;
pub mod shape;
pub mod sources;
pub mod tokens;
pub mod update;
pub mod upload;
pub mod wakatime;
#[cfg(feature = "client")]
pub mod wakatime_cli;
pub mod wsl_editor;

use std::collections::{BTreeMap, HashMap};

use chrono::{Duration, Local, NaiveDate, TimeZone};
use serde::Serialize;

pub use parse::{
    find_session_files, last_turn, parse_file, parse_session, prompt_stats, LastTurn, Session, Turn,
};
pub use shape::{prompt_shape, Shape};

pub(crate) const READ_WPM: f64 = 230.0;
pub(crate) const TYPE_WPM: f64 = 35.0;
pub(crate) const PASTE_TYPED_WORDS_CAP: usize = 60;
pub(crate) const MIN_PROMPT_WORDS: usize = 3;
const TOP_PROJECTS: usize = 10;

#[derive(Debug, Clone)]
pub struct Options {
    pub think_secs: f64,
    pub days: usize,
}

impl Default for Options {
    fn default() -> Self {
        Options { think_secs: 120.0, days: 14 }
    }
}

#[derive(Debug, Serialize)]
pub struct Totals {
    pub human_hours: f64,
    pub agent_hours: f64,
    pub agent_to_human_ratio: f64,
    pub prompts: usize,
    pub sessions: usize,
    pub interrupts: usize,
}

#[derive(Debug, Serialize)]
pub struct DayRow {
    pub date: String,
    pub human_hours: f64,
    pub agent_hours: f64,
    pub prompts: usize,
}

#[derive(Debug, Serialize)]
pub struct ProjectRow {
    pub project: String,
    pub human_hours: f64,
}

#[derive(Debug, Serialize)]
pub struct ModelRow {
    pub model: String,
    pub turns: usize,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub totals: Totals,
    pub days: Vec<DayRow>,
    pub projects: Vec<ProjectRow>,
    pub models: Vec<ModelRow>,
}

pub type Interval = (f64, f64);

pub fn human_credits(turns: &[Turn], think_secs: f64) -> Vec<Interval> {
    let mut out = Vec::new();
    for w in turns.windows(2) {
        let (a, b) = (&w[0], &w[1]);
        let gap = b.start - a.end;
        if gap <= 0.0 || b.words < MIN_PROMPT_WORDS {
            continue;
        }
        let typed = if b.paste { b.words.min(PASTE_TYPED_WORDS_CAP) } else { b.words };
        let allowed =
            60.0 * (a.reply_words as f64 / READ_WPM + typed as f64 / TYPE_WPM) + think_secs;
        let credit = gap.min(allowed);
        if credit > 0.0 {
            out.push((a.end, a.end + credit));
        }
    }
    out
}

pub fn union(mut iv: Vec<Interval>) -> Vec<Interval> {
    iv.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut out: Vec<Interval> = Vec::new();
    for (s, e) in iv {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out
}

pub fn total_secs(iv: &[Interval]) -> f64 {
    iv.iter().map(|(s, e)| e - s).sum()
}

#[derive(Debug, Clone, Copy)]
struct OrdF64(f64);

impl PartialEq for OrdF64 {
    fn eq(&self, other: &Self) -> bool {
        self.0.total_cmp(&other.0).is_eq()
    }
}

impl Eq for OrdF64 {}

impl PartialOrd for OrdF64 {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OrdF64 {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0)
    }
}

/// Disjoint sorted half-open intervals `[start, end)`, coalescing touching or overlapping insertions in O(log n).
#[derive(Debug, Default, Clone)]
pub struct IntervalSet {
    spans: BTreeMap<OrdF64, f64>,
}

impl IntervalSet {
    pub fn new() -> Self {
        Self::default()
    }

    /// Finds uncovered gaps of `[start, end)` strictly longer than `min_len`, inserts those gaps into `self`,
    /// and writes them into `out` in ascending order.
    pub fn carve_into(&mut self, start: f64, end: f64, min_len: f64, out: &mut Vec<Interval>) {
        out.clear();
        if end <= start {
            return;
        }
        let mut cur = start;
        if let Some((_, &prev_end)) = self.spans.range(..=OrdF64(start)).next_back() {
            if prev_end > cur {
                cur = prev_end;
            }
        }
        if cur < end {
            use std::ops::Bound::Excluded;
            for (&OrdF64(s), &e) in self.spans.range((Excluded(OrdF64(start)), Excluded(OrdF64(end)))) {
                if s > cur && s - cur > min_len {
                    out.push((cur, s));
                }
                if e > cur {
                    cur = e;
                    if cur >= end {
                        break;
                    }
                }
            }
            if cur < end && end - cur > min_len {
                out.push((cur, end));
            }
        }
        for &(s, e) in out.iter() {
            self.insert_disjoint(s, e);
        }
    }

    pub fn from_sorted(intervals: &[Interval]) -> Self {
        let mut spans = BTreeMap::new();
        for &(s, e) in intervals {
            spans.insert(OrdF64(s), e);
        }
        Self { spans }
    }

    pub fn into_vec(self) -> Vec<Interval> {
        self.spans.into_iter().map(|(OrdF64(s), e)| (s, e)).collect()
    }

    /// Inserts `[s, e)` known to be disjoint from existing interiors, merging with touching neighbors.
    fn insert_disjoint(&mut self, mut s: f64, mut e: f64) {
        if let Some((&OrdF64(ps), &pe)) = self.spans.range(..=OrdF64(s)).next_back() {
            if pe >= s {
                s = ps;
                e = e.max(pe);
            }
        }
        let mut remove_next = None;
        if let Some((&OrdF64(ns), &ne)) = self.spans.range(OrdF64(s)..).find(|(&OrdF64(k), _)| k > s) {
            if ns <= e {
                e = e.max(ne);
                remove_next = Some(OrdF64(ns));
            }
        }
        if let Some(k) = remove_next {
            self.spans.remove(&k);
        }
        self.spans.insert(OrdF64(s), e);
    }
}

fn local_date(t: f64) -> NaiveDate {
    Local
        .timestamp_opt(t as i64, 0)
        .earliest()
        .map(|d| d.date_naive())
        .unwrap_or_default()
}

fn add_by_day(map: &mut BTreeMap<NaiveDate, f64>, (start, end): Interval) {
    let mut s = start;
    while s < end {
        let d = local_date(s);
        let next = d
            .succ_opt()
            .and_then(|n| n.and_hms_opt(0, 0, 0))
            .and_then(|n| Local.from_local_datetime(&n).earliest())
            .map(|n| n.timestamp() as f64)
            .filter(|&n| n > s)
            .unwrap_or(s + 3600.0);
        let e = end.min(next);
        *map.entry(d).or_default() += e - s;
        s = e;
    }
}

fn hours(secs: f64) -> f64 {
    (secs / 3600.0 * 100.0).round() / 100.0
}

pub fn analyze(sessions: &[Session], opts: &Options, today: NaiveDate) -> Report {
    let mut human = Vec::new();
    let mut agent = Vec::new();
    let mut by_project: HashMap<&str, Vec<Interval>> = HashMap::new();
    let mut models: HashMap<&str, usize> = HashMap::new();
    let mut prompts_by_day: BTreeMap<NaiveDate, usize> = BTreeMap::new();
    let (mut prompts, mut interrupts, mut session_count) = (0, 0, 0);

    for s in sessions {
        interrupts += s.interrupts;
        if s.turns.is_empty() {
            continue;
        }
        session_count += 1;
        prompts += s.turns.len();
        let credits = human_credits(&s.turns, opts.think_secs);
        by_project.entry(&s.project).or_default().extend(&credits);
        human.extend(credits);
        for t in &s.turns {
            agent.push((t.start, t.end));
            if let Some(m) = &t.model {
                *models.entry(m).or_default() += 1;
            }
            *prompts_by_day.entry(local_date(t.start)).or_default() += 1;
        }
    }

    let human = union(human);
    let agent = union(agent);
    let (human_secs, agent_secs) = (total_secs(&human), total_secs(&agent));

    let mut human_days = BTreeMap::new();
    let mut agent_days = BTreeMap::new();
    human.iter().for_each(|&iv| add_by_day(&mut human_days, iv));
    agent.iter().for_each(|&iv| add_by_day(&mut agent_days, iv));
    let days = (0..opts.days as i64)
        .rev()
        .map(|back| today - Duration::days(back))
        .map(|d| DayRow {
            date: d.to_string(),
            human_hours: hours(human_days.get(&d).copied().unwrap_or(0.0)),
            agent_hours: hours(agent_days.get(&d).copied().unwrap_or(0.0)),
            prompts: prompts_by_day.get(&d).copied().unwrap_or(0),
        })
        .collect();

    let mut projects: Vec<(String, f64)> = by_project
        .into_iter()
        .map(|(p, iv)| (p.to_string(), total_secs(&union(iv))))
        .filter(|(_, s)| *s > 0.0)
        .collect();
    projects.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    projects.truncate(TOP_PROJECTS);

    let mut models: Vec<ModelRow> = models
        .into_iter()
        .map(|(m, turns)| ModelRow { model: m.to_string(), turns })
        .collect();
    models.sort_by(|a, b| b.turns.cmp(&a.turns).then_with(|| a.model.cmp(&b.model)));

    Report {
        totals: Totals {
            human_hours: hours(human_secs),
            agent_hours: hours(agent_secs),
            agent_to_human_ratio: if human_secs > 0.0 {
                (agent_secs / human_secs * 100.0).round() / 100.0
            } else {
                0.0
            },
            prompts,
            sessions: session_count,
            interrupts,
        },
        days,
        projects: projects
            .into_iter()
            .map(|(project, s)| ProjectRow { project, human_hours: hours(s) })
            .collect(),
        models,
    }
}
