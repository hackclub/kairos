use chrono::{Datelike, Local, TimeZone};

use super::pause::Pause;
use crate::status::{Signin, Status};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    OpenDashboard,
    OpenFrames,
    SignIn,
    Pause(Pause),
    Resume,
    Quit,
}

#[cfg_attr(target_os = "linux", allow(dead_code))]
impl Action {
    pub fn id(self) -> &'static str {
        match self {
            Action::OpenDashboard => "dashboard",
            Action::OpenFrames => "frames",
            Action::SignIn => "signin",
            Action::Pause(Pause::HalfHour) => "pause-30m",
            Action::Pause(Pause::Hour) => "pause-1h",
            Action::Pause(Pause::Tomorrow) => "pause-tomorrow",
            Action::Resume => "resume",
            Action::Quit => "quit",
        }
    }

    pub fn from_id(id: &str) -> Option<Action> {
        Some(match id {
            "dashboard" => Action::OpenDashboard,
            "frames" => Action::OpenFrames,
            "signin" => Action::SignIn,
            "pause-30m" => Action::Pause(Pause::HalfHour),
            "pause-1h" => Action::Pause(Pause::Hour),
            "pause-tomorrow" => Action::Pause(Pause::Tomorrow),
            "resume" => Action::Resume,
            "quit" => Action::Quit,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    Label(String),
    Separator,
    Entry(Action, String),
}

pub fn menu_model(s: &Status, now: f64) -> Vec<Item> {
    model_in(s, now, &Local)
}

pub fn tooltip(s: &Status) -> String {
    format!("Kairos: {} today", duration(s.today_secs))
}

pub fn is_paused(s: &Status, now: f64) -> bool {
    s.paused_until.is_some_and(|u| u > now)
}

fn model_in<Tz: TimeZone>(s: &Status, now: f64, tz: &Tz) -> Vec<Item> {
    let paused = is_paused(s, now);
    let mut items = vec![Item::Label(format!("Today: {}", duration(s.today_secs))), Item::Label(status_line(s, now, tz))];
    items.extend(s.was_off.and_then(|off| was_off(off, tz)).map(Item::Label));
    items.push(Item::Separator);
    let projects = top_projects(&s.today_projects);
    if !projects.is_empty() {
        items.extend(projects.into_iter().map(Item::Label));
        items.push(Item::Separator);
    }
    items.push(Item::Entry(Action::OpenDashboard, "Open dashboard".into()));
    if s.frames {
        items.push(Item::Entry(Action::OpenFrames, "Your frames".into()));
    }
    if s.username.is_none() || s.token_rejected {
        items.push(Item::Entry(Action::SignIn, "Sign in…".into()));
    }
    items.push(Item::Separator);
    items.push(Item::Entry(Action::Pause(Pause::HalfHour), "Pause for 30 minutes".into()));
    items.push(Item::Entry(Action::Pause(Pause::Hour), "Pause for 1 hour".into()));
    items.push(Item::Entry(Action::Pause(Pause::Tomorrow), "Pause until tomorrow".into()));
    if paused {
        items.push(Item::Entry(Action::Resume, "Resume tracking".into()));
    }
    items.push(Item::Separator);
    items.push(Item::Entry(Action::Quit, "Quit Kairos".into()));
    items
}

fn was_off<Tz: TimeZone>((from, to): (f64, f64), tz: &Tz) -> Option<String> {
    let day = |t: f64| Some(tz.timestamp_opt(t as i64, 0).single()?.naive_local().format("%b %-d").to_string());
    Some(format!("Kairos was off from {} to {}", day(from)?, day(to)?))
}

const PROJECTS_SHOWN: usize = 3;
const NAME_MAX: usize = 32;

fn top_projects(today: &[(String, f64)]) -> Vec<String> {
    let short = |id: &str| id.rsplit('/').next().unwrap_or(id).to_string();
    let shown: Vec<&(String, f64)> = today.iter().filter(|(_, secs)| *secs >= 60.0).take(PROJECTS_SHOWN).collect();
    let line = |(id, secs): &(String, f64)| {
        let twice = shown.iter().filter(|(other, _)| short(other) == short(id)).count() > 1;
        let mut name = if twice { id.clone() } else { short(id) };
        if name.chars().count() > NAME_MAX {
            name = name.chars().take(NAME_MAX - 1).chain(['…']).collect();
        }
        format!("{name}: {}", duration(*secs))
    };
    shown.iter().map(|p| line(p)).collect()
}

fn status_line<Tz: TimeZone>(s: &Status, now: f64, tz: &Tz) -> String {
    if let Signin::Waiting { code } = &s.signin {
        return format!("Signing in… enter code {code}");
    }
    if let Some(until) = s.paused_until.filter(|u| *u > now) {
        return format!("Paused until {}", clock(until, now, tz));
    }
    if s.username.is_none() || s.token_rejected {
        return match &s.signin {
            Signin::Failed { reason } => format!("Can't sign in: {reason}"),
            _ if s.token_rejected => "Signed out, sign in to keep syncing".into(),
            _ => "Not signed in".into(),
        };
    }
    match &s.upload_error {
        Some(e) => format!("Can't upload: {}", short_reason(e)),
        None => "Tracking".into(),
    }
}

fn duration(secs: f64) -> String {
    let minutes = (secs.max(0.0) / 60.0).round() as u64;
    match minutes / 60 {
        0 => format!("{minutes} m"),
        h => format!("{h} h {} m", minutes % 60),
    }
}

fn clock<Tz: TimeZone>(at: f64, now: f64, tz: &Tz) -> String {
    let (Some(at), Some(now)) = (tz.timestamp_opt(at as i64, 0).single(), tz.timestamp_opt(now as i64, 0).single())
    else {
        return "later".into();
    };
    let (at, now) = (at.naive_local(), now.naive_local());
    let time = at.format("%H:%M");
    match (at.date() - now.date()).num_days() {
        0 => time.to_string(),
        1 => format!("tomorrow {time}"),
        _ => format!("{} {time}", at.weekday()),
    }
}

fn short_reason(e: &str) -> String {
    let lower = e.to_ascii_lowercase();
    if lower.contains("rejected the token") {
        "sign in again".into()
    } else if lower.starts_with("server answered") {
        e.split(':').next().unwrap_or(e).trim().to_string()
    } else if ["sending request", "connect", "timed out", "timeout", "dns"].iter().any(|w| lower.contains(w)) {
        "can't reach the server".into()
    } else {
        "unexpected error".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, Utc};

    const NOW: f64 = 1_748_782_800.0;

    fn signed_in() -> Status {
        Status { username: Some("ada".into()), today_secs: 2.0 * 3600.0 + 14.0 * 60.0, ..Status::default() }
    }

    fn model(s: &Status) -> Vec<Item> {
        model_in(s, NOW, &Utc)
    }

    fn labels(items: &[Item]) -> Vec<&str> {
        items
            .iter()
            .filter_map(|i| match i {
                Item::Label(t) | Item::Entry(_, t) => Some(t.as_str()),
                Item::Separator => None,
            })
            .collect()
    }

    fn has(items: &[Item], a: Action) -> bool {
        items.iter().any(|i| matches!(i, Item::Entry(x, _) if *x == a))
    }

    #[test]
    fn tracking() {
        let items = model(&signed_in());
        assert_eq!(
            labels(&items),
            [
                "Today: 2 h 14 m",
                "Tracking",
                "Open dashboard",
                "Pause for 30 minutes",
                "Pause for 1 hour",
                "Pause until tomorrow",
                "Quit Kairos",
            ]
        );
        assert!(matches!(items[0], Item::Label(_)));
        assert!(matches!(items[1], Item::Label(_)));
    }

    #[test]
    fn a_time_kairos_was_off_is_named_by_its_days() {
        let s = Status { was_off: Some((NOW - 28.0 * 86400.0, NOW)), ..signed_in() };
        let items = model(&s);
        assert_eq!(labels(&items)[..4], ["Today: 2 h 14 m", "Tracking", "Kairos was off from May 4 to Jun 1", "Open dashboard"]);
        assert!(matches!(items[2], Item::Label(_)));
    }

    #[test]
    fn projects_with_time_today_are_listed_most_first() {
        let today = [("hackclub/kairos", 4320.0), ("notes", 1800.0), ("ada/kairos", 600.0), ("tiny", 200.0)];
        let mut s = signed_in();
        s.today_projects = today.map(|(p, secs)| (p.to_string(), secs)).to_vec();
        assert_eq!(labels(&model(&s))[..6], ["Today: 2 h 14 m", "Tracking", "hackclub/kairos: 1 h 12 m", "notes: 30 m", "ada/kairos: 10 m", "Open dashboard"]);
        s.today_projects = vec![("hackclub/kairos".into(), 4320.0), ("x".repeat(50), 90.0), ("tiny".into(), 59.0)];
        assert_eq!(labels(&model(&s))[2..5], ["kairos: 1 h 12 m".to_string(), format!("{}…: 2 m", "x".repeat(31)), "Open dashboard".into()]);
    }

    #[test]
    fn frames_on_offers_the_frames_page() {
        assert!(!has(&model(&signed_in()), Action::OpenFrames));
        let items = model(&Status { frames: true, ..signed_in() });
        assert_eq!(labels(&items)[2..4], ["Open dashboard", "Your frames"]);
        assert_eq!(Action::from_id(Action::OpenFrames.id()), Some(Action::OpenFrames));
    }

    #[test]
    fn not_signed_in_offers_sign_in() {
        let items = model(&Status::default());
        assert_eq!(labels(&items)[..2], ["Today: 0 m", "Not signed in"]);
        assert!(has(&items, Action::SignIn));
        assert!(!has(&items, Action::Resume));
        assert!(!has(&model(&signed_in()), Action::SignIn));
    }

    #[test]
    fn a_rejected_token_offers_sign_in_again() {
        let s = Status { token_rejected: true, upload_error: Some("rejected".into()), ..signed_in() };
        let items = model(&s);
        assert_eq!(labels(&items)[1], "Signed out, sign in to keep syncing");
        assert!(has(&items, Action::SignIn));
        let failed = Status { signin: Signin::Failed { reason: "code expired".into() }, ..s };
        assert_eq!(labels(&model(&failed))[1], "Can't sign in: code expired");
    }

    #[test]
    fn signing_in_shows_the_code() {
        let s = Status { signin: Signin::Waiting { code: "ABCD-EFGH".into() }, ..Status::default() };
        assert_eq!(labels(&model(&s))[1], "Signing in… enter code ABCD-EFGH");
    }

    #[test]
    fn failed_sign_in_is_explained_until_signed_in() {
        let failed = Signin::Failed { reason: "code expired".into() };
        let s = Status { signin: failed.clone(), ..Status::default() };
        assert_eq!(labels(&model(&s))[1], "Can't sign in: code expired");
        let s = Status { signin: failed, ..signed_in() };
        assert_eq!(labels(&model(&s))[1], "Tracking");
    }

    #[test]
    fn paused_shows_the_end_and_offers_resume() {
        let s = Status { paused_until: Some(NOW + 2.0 * 3600.0 + 40.0 * 60.0), ..signed_in() };
        let items = model(&s);
        assert_eq!(labels(&items)[1], "Paused until 15:40");
        assert!(has(&items, Action::Resume));
        assert!(has(&items, Action::Pause(Pause::Hour)));
    }

    #[test]
    fn a_pause_that_has_ended_is_not_shown() {
        let s = Status { paused_until: Some(NOW - 1.0), ..signed_in() };
        let items = model(&s);
        assert_eq!(labels(&items)[1], "Tracking");
        assert!(!has(&items, Action::Resume));
    }

    #[test]
    fn pause_end_is_in_local_time_and_names_the_day_when_not_today() {
        let tz = FixedOffset::east_opt(2 * 3600).unwrap();
        let tomorrow = Status { paused_until: Some(NOW + 9.0 * 3600.0), ..signed_in() };
        assert_eq!(labels(&model_in(&tomorrow, NOW, &tz))[1], "Paused until tomorrow 00:00");
        let later = Status { paused_until: Some(NOW + 3.0 * 86400.0), ..signed_in() };
        assert_eq!(labels(&model_in(&later, NOW, &tz))[1], "Paused until Wed 15:00");
    }

    #[test]
    fn upload_problems_are_short() {
        let say = |e: &str| {
            let s = Status { upload_error: Some(e.into()), ..signed_in() };
            labels(&model(&s))[1].to_string()
        };
        assert_eq!(say("the server rejected the token, run kairos login again"), "Can't upload: sign in again");
        assert_eq!(say("server answered 503 Service Unavailable"), "Can't upload: server answered 503 Service Unavailable");
        assert_eq!(say("server answered 400 Bad Request: {\"error\":\"x\"}"), "Can't upload: server answered 400 Bad Request");
        assert_eq!(
            say("error sending request for url (https://kairos.hackclub.com/api/v1/events)"),
            "Can't upload: can't reach the server"
        );
        assert_eq!(say("saving upload.json: disk full"), "Can't upload: unexpected error");
    }

    #[test]
    fn paused_wins_over_upload_problems() {
        let s = Status { paused_until: Some(NOW + 60.0), upload_error: Some("x".into()), ..signed_in() };
        assert!(labels(&model(&s))[1].starts_with("Paused"));
    }

    #[test]
    fn durations_and_tooltip() {
        assert_eq!(duration(0.0), "0 m");
        assert_eq!(duration(29.0), "0 m");
        assert_eq!(duration(31.0), "1 m");
        assert_eq!(duration(59.0 * 60.0), "59 m");
        assert_eq!(duration(3600.0), "1 h 0 m");
        assert_eq!(duration(-5.0), "0 m");
        assert_eq!(tooltip(&signed_in()), "Kairos: 2 h 14 m today");
    }

    #[test]
    fn action_ids_round_trip() {
        let mut items = model(&Status { paused_until: Some(NOW + 60.0), ..Status::default() });
        items.extend(model(&signed_in()));
        let actions: Vec<_> = items.iter().filter_map(|i| if let Item::Entry(a, _) = i { Some(*a) } else { None }).collect();
        assert_eq!(actions.len(), 12);
        for a in actions {
            assert_eq!(Action::from_id(a.id()), Some(a));
        }
        assert_eq!(Action::from_id("nope"), None);
    }
}
