//! Turns a day or a week into what the screens list.

use chrono::{DateTime, Days, Local, NaiveDate};
use slint::{Color, ModelRc, SharedString, VecModel};

use crate::api::{Signin, Status, NOT_RUNNING};
use crate::data::{duration, short, ByWork, Day, Project, Session, Work};
use crate::{draw, Column, KindRow, Part, ProjectRow, SessionRow};

const NO_PROJECT: &str = "Other";
/// Time under half a minute would show as 0m.
const SHOWN: f64 = 30.0;

pub fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

fn color(w: Work) -> Color {
    let [r, g, b] = w.color();
    Color::from_rgb_u8(r, g, b)
}

/// The last part of a project's id, or all of it when another one shown ends the same.
fn name(project: Option<&str>, all: &[Option<&str>]) -> SharedString {
    project.map_or_else(|| NO_PROJECT.into(), |p| project_name(p, all).into())
}

pub fn project_name<'a>(p: &'a str, all: &[Option<&str>]) -> &'a str {
    let twice = all.iter().flatten().filter(|o| **o != p).any(|o| short(o) == short(p));
    if twice { p } else { short(p) }
}

pub fn clock(t: f64) -> SharedString {
    DateTime::from_timestamp(t as i64, 0).map_or_else(String::new, |t| t.with_timezone(&Local).format("%H:%M").to_string()).into()
}

/// What keeps Kairos from tracking and sending as usual right now, in the tray menu's words.
pub fn trouble(status: Option<&Status>, now: f64) -> Option<String> {
    let Some(s) = status else { return Some(NOT_RUNNING.into()) };
    if let Signin::Waiting { code } = &s.signin {
        return Some(format!("Signing in… enter code {code}"));
    }
    if let Some(until) = s.paused_until.filter(|u| *u > now) {
        return Some(format!("Paused until {}", clock(until)));
    }
    s.signed_out().then(|| match &s.signin {
        // Next to a "Sign in" button, so the reason is enough.
        Signin::Failed { reason } => reason.chars().take(1).flat_map(char::to_uppercase).chain(reason.chars().skip(1)).collect(),
        _ => "Not signed in".into(),
    })
}

pub fn tracking(status: Option<&Status>, now: f64) -> bool {
    status.is_some_and(|s| s.paused_until.is_none_or(|u| u <= now))
}

pub fn kinds(work: &ByWork) -> ModelRc<KindRow> {
    let shown = |w: &Work| matches!(w, Work::Typing | Work::Reading | Work::Editing | Work::Testing) || work.get(w).is_some_and(|s| *s >= SHOWN);
    model(
        Work::ALL
            .into_iter()
            .filter(shown)
            .map(|w| KindRow { label: w.label().into(), time: duration(work.get(&w).copied().unwrap_or(0.0)).into(), color: color(w) })
            .collect(),
    )
}

fn parts(work: &ByWork) -> ModelRc<Part> {
    model(work.iter().filter(|(_, s)| **s >= SHOWN).map(|(w, s)| Part { share: *s as f32, color: color(*w) }).collect())
}

fn facts(s: &Session) -> String {
    let count = |n: usize, one: &str, many: &str| (n > 0).then(|| format!("{n} {}", if n == 1 { one } else { many }));
    [count(s.files, "file changed", "files changed"), count(s.commits, "commit", "commits")].into_iter().flatten().collect::<Vec<_>>().join(", ")
}

pub fn shown_sessions(day: &Day) -> Vec<&Session> {
    day.sessions.iter().filter(|s| s.secs >= SHOWN).collect()
}

pub fn sessions(day: &Day, scale: f32) -> ModelRc<SessionRow> {
    let step = draw::strip_step(&day.sessions);
    let names: Vec<Option<&str>> = day.projects.iter().map(|p| p.name.as_deref()).collect();
    let mut until: Option<f64> = None;
    let mut rows = Vec::new();
    for s in shown_sessions(day) {
        let gap = until.map(|u| s.start - u).filter(|g| *g >= 60.0).map_or_else(String::new, |g| format!("Break, {}", duration(g)));
        until = Some(until.map_or(s.end, |u| u.max(s.end)));
        let (strip, width) = draw::strip(day, s, step, scale);
        rows.push(SessionRow {
            gap: gap.into(),
            from: clock(s.start),
            to: if s.live { "now".into() } else { clock(s.end) },
            project: name(s.project.as_deref(), &names),
            tools: s.tools.join(", ").into(),
            facts: facts(s).into(),
            total: duration(s.secs).into(),
            live: s.live,
            strip,
            strip_width: width,
        });
    }
    model(rows)
}

pub fn panel_projects(day: &Day) -> ModelRc<ProjectRow> {
    let names: Vec<Option<&str>> = day.projects.iter().map(|p| p.name.as_deref()).collect();
    let most = day.projects.first().map_or(1.0, |p| p.secs);
    model(day.projects.iter().filter(|p| p.secs >= 60.0).take(3).map(|p| project(p, &names, most, Vec::new())).collect())
}

fn project(p: &Project, names: &[Option<&str>], most: f64, days: Vec<f32>) -> ProjectRow {
    ProjectRow {
        name: name(p.name.as_deref(), names),
        tools: p.tools.join(", ").into(),
        total: duration(p.secs).into(),
        share: (p.secs / most) as f32,
        parts: parts(&p.work),
        days: model(days),
    }
}

pub struct Week {
    pub secs: f64,
    pub work: ByWork,
    pub columns: ModelRc<Column>,
    pub projects: ModelRc<ProjectRow>,
}

/// Cells a column of the week's chart has room for.
const COLUMN_CELLS: f64 = 19.0;

pub fn week(days: &[Day], today: NaiveDate) -> Week {
    let mut work = ByWork::new();
    let mut projects: Vec<Project> = Vec::new();
    for d in days {
        for (w, s) in &d.work {
            *work.entry(*w).or_default() += s;
        }
        for p in &d.projects {
            let i = projects.iter().position(|o| o.name == p.name).unwrap_or_else(|| {
                projects.push(Project { name: p.name.clone(), secs: 0.0, work: ByWork::new(), tools: Vec::new() });
                projects.len() - 1
            });
            let all = &mut projects[i];
            all.secs += p.secs;
            for (w, s) in &p.work {
                *all.work.entry(*w).or_default() += s;
            }
            for t in &p.tools {
                if !all.tools.contains(t) {
                    all.tools.push(t.clone());
                }
            }
        }
    }
    projects.retain(|p| p.secs >= SHOWN);
    projects.sort_by(|a, b| b.secs.total_cmp(&a.secs));
    let names: Vec<Option<&str>> = projects.iter().map(|p| p.name.as_deref()).collect();
    let on = |d: &Day, p: &Project| d.projects.iter().find(|o| o.name == p.name).map_or(0.0, |o| o.secs);
    let most = projects.iter().flat_map(|p| days.iter().map(|d| on(d, p))).fold(1.0, f64::max);
    let rows = projects.iter().map(|p| project(p, &names, 1.0, days.iter().map(|d| (on(d, p) / most) as f32).collect())).collect();
    let longest = days.iter().map(|d| d.secs).fold(0.0, f64::max);
    let cell = ((longest / COLUMN_CELLS / 300.0).ceil() * 300.0).max(900.0);
    let columns = days
        .iter()
        .map(|d| Column { label: d.date.format("%a").to_string().into(), now: d.date == today, cells: model(cells(&d.work, cell)) })
        .collect();
    Week { secs: work.values().sum(), work, columns: model(columns), projects: model(rows) }
}

/// From the top of the column down. Rounds as it adds up, so the column is as tall as the day was long.
fn cells(work: &ByWork, cell: f64) -> Vec<Color> {
    let (mut sum, mut out) = (0.0, Vec::new());
    for (w, s) in work {
        sum += s;
        while (out.len() as f64) < (sum / cell).round() {
            out.push(color(*w));
        }
    }
    out.reverse();
    out
}

pub fn day_title(d: NaiveDate) -> SharedString {
    d.format("%A, %B %-d").to_string().into()
}

pub fn week_days(last: NaiveDate) -> Vec<NaiveDate> {
    (0..7).rev().filter_map(|n| last.checked_sub_days(Days::new(n))).collect()
}

pub fn week_title(last: NaiveDate) -> SharedString {
    let first = last.checked_sub_days(Days::new(6)).unwrap_or(last);
    let same = first.format("%B").to_string() == last.format("%B").to_string();
    format!("{} to {}", first.format("%B %-d"), last.format(if same { "%-d" } else { "%B %-d" })).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_are_as_tall_as_the_day() {
        let work: ByWork = [(Work::Typing, 400.0), (Work::Reading, 400.0), (Work::Editing, 400.0), (Work::Testing, 600.0)].into();
        assert_eq!(cells(&work, 900.0).len(), 2);
        assert!(cells(&ByWork::new(), 900.0).is_empty());
    }

    #[test]
    fn what_keeps_kairos_from_tracking_comes_first() {
        let read = |json: &str| trouble(Some(&serde_json::from_str(json).unwrap()), 100.0);
        assert_eq!(trouble(None, 100.0).as_deref(), Some("Kairos isn't running"));
        assert_eq!(read(r#"{"username":"ada","paused_until":90,"signin":"idle"}"#), None);
        assert!(read(r#"{"username":"ada","paused_until":160,"signin":"idle"}"#).unwrap().starts_with("Paused until "));
        assert_eq!(read(r#"{"username":null,"paused_until":null,"signin":{"waiting":{"code":"AB-12"}}}"#).as_deref(), Some("Signing in… enter code AB-12"));
        assert_eq!(read(r#"{"username":null,"paused_until":null,"signin":{"failed":{"reason":"code expired"}}}"#).as_deref(), Some("Code expired"));
        assert_eq!(read(r#"{"username":"ada","paused_until":null,"token_rejected":true,"signin":"idle"}"#).as_deref(), Some("Not signed in"));
    }

    #[test]
    fn projects_that_end_the_same_show_their_owner() {
        let all = [Some("a/game"), Some("b/game"), Some("a/site"), None];
        assert_eq!([0, 2, 3].map(|i| name(all[i], &all).to_string()), ["a/game", "site", "Other"]);
    }

    #[test]
    fn a_week_across_two_months_names_both() {
        let d = |m, d| NaiveDate::from_ymd_opt(2026, m, d).unwrap();
        assert_eq!(week_title(d(12, 26)), "December 20 to 26");
        assert_eq!(week_title(d(12, 3)), "November 27 to December 3");
    }
}
