//! Hackatime, read for programs so one Kairos read also counts time on devices and days Kairos never saw. A program
//! may pass the person's Hackatime token: it is used for that read only, never stored or logged, sent nowhere else.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::DateTime;
use futures_util::future::join_all;
use kairos_core::credit::{HEARTBEAT_LAG_SECS, PAUSE_MAX_SECS};
use kairos_core::{union, Interval};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::api::stats::load_carved;
use crate::credit::MAX_SPAN;
use crate::util::{err, urlenc, Res};
use crate::St;

pub const TOKEN_HEADER: &str = "hackatime-token";
const TTL: Duration = Duration::from_secs(300);
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CACHED: usize = 4096;
const MAX_CACHED_BYTES: usize = 32 << 20;
const ME: &str = "/api/v1/authenticated/me";
// Hackatime counts at most two minutes after a heartbeat, so a heartbeat Kairos has accounts for that long.
const HEARTBEAT_REACH: f64 = 120.0;
const PRESENT_SECS: f64 = 60.0;
/// Per-project Hackatime reads one answer may make.
pub const MAX_PROJECTS: usize = 25;

pub struct Answer {
    pub status: StatusCode,
    pub body: Value,
}

#[derive(Default)]
pub struct Cache(Mutex<Kept>);

/// Answers as the text that came, so `bytes` is what they really take.
#[derive(Default)]
struct Kept {
    answers: HashMap<String, (Instant, u16, Bytes)>,
    bytes: usize,
}

impl Kept {
    fn put(&mut self, key: String, status: u16, body: Bytes) {
        if let Some((_, _, old)) = self.answers.remove(&key) {
            self.bytes -= key.len() + old.len();
        }
        let size = key.len() + body.len();
        if size > MAX_CACHED_BYTES {
            return;
        }
        if self.answers.len() >= MAX_CACHED || self.bytes + size > MAX_CACHED_BYTES {
            self.answers.retain(|_, (at, ..)| at.elapsed() < TTL);
            self.bytes = self.answers.iter().map(|(k, a)| k.len() + a.2.len()).sum();
            if self.answers.len() >= MAX_CACHED || self.bytes + size > MAX_CACHED_BYTES {
                self.answers.clear();
                self.bytes = 0;
            }
        }
        self.bytes += size;
        self.answers.insert(key, (Instant::now(), status, body));
    }
}

/// Hackatime's answer to a GET, or None when it couldn't be reached, was busy or failed.
async fn get(st: &St, token: Option<&str>, path: &str) -> Option<Answer> {
    let key = format!("{}\0{path}", token.map_or_else(String::new, |t| blake3::hash(t.as_bytes()).to_hex().to_string()));
    let kept = st.hackatime.0.lock().await.answers.get(&key).filter(|a| a.0.elapsed() < TTL).map(|a| (a.1, a.2.clone()));
    if let Some((status, body)) = kept {
        return Some(Answer { status: StatusCode::from_u16(status).ok()?, body: serde_json::from_slice(&body).ok()? });
    }
    let mut req = st.http.get(format!("{}{path}", st.config.hackatime_url)).timeout(TIMEOUT).header(header::ACCEPT, "application/json");
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let res = req.send().await.ok()?;
    let status = res.status();
    if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
        return None;
    }
    let mut raw = res.bytes().await.ok()?;
    let mut body: Value = serde_json::from_slice(&raw).ok()?;
    if path == ME {
        // Who the token belongs to is all Kairos needs; the rest of the profile (emails) is never kept.
        body = json!({ "slack_id": body.get("slack_id") });
        raw = body.to_string().into();
    }
    st.hackatime.0.lock().await.put(key, status.as_u16(), raw);
    Some(Answer { status, body })
}

/// Why a program read has no Hackatime time, or "ok".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Ok,
    Private,
    NotFound,
    Unreachable,
    NoSlackId,
    CategoryFilter,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Private => "private",
            Status::NotFound => "not_found",
            Status::Unreachable => "unreachable",
            Status::NoSlackId => "no_slack_id",
            Status::CategoryFilter => "category_filter",
        }
    }

    fn of(status: StatusCode) -> Status {
        match status {
            StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED => Status::Private,
            StatusCode::NOT_FOUND => Status::NotFound,
            _ => Status::Unreachable,
        }
    }
}

/// The person a read is about, on Hackatime, and the token to read them with.
pub struct Person {
    pub slack: String,
    pub token: Option<String>,
}

/// Slack ids are the only names Kairos and Hackatime share: numeric ids and usernames differ between the two.
pub fn slack_like(s: &str) -> bool {
    (9..=20).contains(&s.len()) && s.starts_with(['U', 'W']) && s.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// The Hackatime token in the request, checked to belong to `slack`. Err(Unreachable) when Hackatime can't say whose
/// it is, so it isn't used.
pub async fn person(st: &St, h: &HeaderMap, slack: &str) -> Res<Result<Person, Status>> {
    let Some(raw) = h.get(TOKEN_HEADER) else { return Ok(Ok(Person { slack: slack.to_string(), token: None })) };
    let token = raw.to_str().map(str::trim).unwrap_or_default();
    if token.is_empty() {
        return Ok(Ok(Person { slack: slack.to_string(), token: None }));
    }
    if token.len() > 512 || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(err(StatusCode::BAD_REQUEST, "Hackatime-Token is not a token"));
    }
    let Some(me) = get(st, Some(token), ME).await else { return Ok(Err(Status::Unreachable)) };
    if matches!(me.status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return Err(err(StatusCode::UNAUTHORIZED, "Hackatime refused the token"));
    }
    if !me.status.is_success() {
        return Ok(Err(Status::Unreachable));
    }
    if me.body.get("slack_id").and_then(Value::as_str) != Some(slack) {
        return Err(err(StatusCode::FORBIDDEN, "the Hackatime token belongs to someone else"));
    }
    Ok(Ok(Person { slack: slack.to_string(), token: Some(token.to_string()) }))
}

/// Hackatime's own answer, for someone with no Kairos account.
pub async fn forward(st: &St, token: Option<&str>, path: &str) -> Response {
    match get(st, token, path).await {
        Some(a) => (a.status, Json(a.body)).into_response(),
        None => err(StatusCode::BAD_GATEWAY, "couldn't reach Hackatime").into_response(),
    }
}

fn iso(t: f64) -> String {
    DateTime::from_timestamp(t as i64, 0).map_or_else(String::new, |d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

// Windows that end "now" would make every read a new address, so Hackatime is asked about a slightly wider one, on
// five-minute marks, and its answer is clipped back here.
fn outward((start, end): (f64, f64)) -> (f64, f64) {
    ((start / 300.0).floor() * 300.0, (end / 300.0).ceil() * 300.0)
}

fn names_param(key: &str, names: &[String]) -> String {
    format!("&{key}={}", urlenc(&names.join(",")))
}

async fn read(st: &St, p: &Person, path: String) -> Result<Value, Status> {
    let a = get(st, p.token.as_deref(), &path).await.ok_or(Status::Unreachable)?;
    if a.status.is_success() {
        Ok(a.body)
    } else {
        Err(Status::of(a.status))
    }
}

/// Hackatime's time in `win` as runs, on `projects` (all when None), clipped to the window.
pub async fn spans(st: &St, p: &Person, win: (f64, f64), projects: Option<&[String]>) -> Result<Vec<Interval>, Status> {
    if projects.is_some_and(<[String]>::is_empty) {
        return Ok(Vec::new());
    }
    let (lo, hi) = outward(win);
    let mut path = format!("/api/v1/users/{}/heartbeats/spans?start_date={}&end_date={}", urlenc(&p.slack), urlenc(&iso(lo)), urlenc(&iso(hi)));
    if let Some(list) = projects {
        path += &names_param("filter_by_project", list);
    }
    let body = read(st, p, path).await?;
    let list = body.get("spans").and_then(Value::as_array).ok_or(Status::Unreachable)?;
    Ok(union(
        list.iter()
            .filter_map(|s| Some((s.get("start_time")?.as_f64()?.max(win.0), s.get("end_time")?.as_f64()?.min(win.1))))
            .filter(|(s, e)| e > s)
            .collect(),
    ))
}

/// Names of the projects with Hackatime activity in `win`.
pub async fn project_names(st: &St, p: &Person, win: (f64, f64)) -> Result<Vec<String>, Status> {
    let (lo, hi) = outward(win);
    let path = format!("/api/v1/users/{}/projects?since={}&until={}", urlenc(&p.slack), urlenc(&iso(lo)), urlenc(&iso(hi)));
    let body = read(st, p, path).await?;
    let list = body.get("projects").and_then(Value::as_array).ok_or(Status::Unreachable)?;
    Ok(list.iter().filter_map(Value::as_str).filter(|n| !copied(n)).map(String::from).collect())
}

/// Hackatime's project rows in `win`: the named ones, or else every project with activity.
pub async fn project_rows(st: &St, p: &Person, win: (f64, f64), names: Option<&[String]>) -> Result<Vec<Value>, Status> {
    let (lo, hi) = outward(win);
    let mut path = format!("/api/v1/users/{}/projects/details?start_date={}&end_date={}", urlenc(&p.slack), urlenc(&iso(lo)), urlenc(&iso(hi)));
    if let Some(list) = names {
        if list.is_empty() {
            return Ok(Vec::new());
        }
        path += &names_param("projects", list);
    }
    let body = read(st, p, path).await?;
    let list = body.get("projects").and_then(Value::as_array).ok_or(Status::Unreachable)?;
    Ok(list.iter().filter(|r| !r["name"].as_str().is_some_and(copied)).cloned().collect())
}

/// Projects Kairos itself sent to Hackatime: their time is already Kairos's own.
fn copied(name: &str) -> bool {
    name.starts_with(crate::hackatime_sync::PREFIX)
}

/// When Kairos was there for this person: credited time, editor heartbeats it relayed, minutes someone was at one of
/// their devices, pauses, and agent time (agent runs and their "ai coding" heartbeats). Hackatime time in any of these
/// is already Kairos's to judge.
pub async fn seen_by_kairos(st: &St, user_id: i64, (start, end): (f64, f64)) -> Res<Vec<Interval>> {
    let mut phases = crate::util::Phases::new();
    let mut seen: Vec<Interval> = load_carved(st, user_id, start, end).await?.into_iter().map(|s| (s.start, s.end)).collect();
    phases.mark("spans");
    let c = st.pool.get().await?;
    let beats = c
        .query("SELECT time FROM heartbeats WHERE user_id = $1 AND time >= $2 AND time <= $3", &[&user_id, &(start - HEARTBEAT_REACH), &end])
        .await?;
    seen.extend(beats.iter().map(|r| r.get::<_, f64>(0)).map(|t| (t, t + HEARTBEAT_REACH)));
    let sent = c
        .query(
            "SELECT ts::float8 FROM hackatime_beats WHERE user_id = $1 AND ts >= $2 AND ts <= $3",
            &[&user_id, &((start - HEARTBEAT_REACH).floor() as i64), &((end + HEARTBEAT_REACH).ceil() as i64)],
        )
        .await?;
    phases.mark("heartbeats");
    // Hackatime runs a span on up to two minutes past each beat Kairos sent there.
    seen.extend(sent.iter().map(|r| r.get::<_, f64>(0)).map(|t| (t - HEARTBEAT_REACH, t + HEARTBEAT_REACH)));
    let agents = c
        .query(
            "SELECT start_ts, end_ts FROM agent_spans WHERE user_id = $1 AND start_ts >= $2 AND start_ts < $3 AND end_ts > $4",
            &[&user_id, &(start - MAX_SPAN), &end, &start],
        )
        .await?;
    seen.extend(agents.iter().map(|r| (r.get::<_, f64>(0), r.get::<_, f64>(1))));
    phases.mark("sent_beats_agent_spans");
    let devices: Vec<i64> = c.query("SELECT id FROM devices WHERE user_id = $1", &[&user_id]).await?.iter().map(|r| r.get(0)).collect();
    // No upper bound on ts: wakatime-cli's offline queue and a fresh install's backfill reach the relay long after `at`.
    // The CASE is the one events_ai_heartbeat_at indexes, so a window reads only its own heartbeats.
    let ai = c
        .query(
            "SELECT at FROM (SELECT CASE WHEN jsonb_typeof(body->'at') = 'number' THEN (body->>'at')::float8 END AS at FROM events
             WHERE device_id = ANY($1) AND kind = 'ai_heartbeat' AND ts >= $2) e WHERE at >= $3 AND at <= $4",
            &[&devices, &(start - HEARTBEAT_REACH - HEARTBEAT_LAG_SECS), &(start - HEARTBEAT_REACH), &end],
        )
        .await?;
    seen.extend(ai.iter().map(|r| r.get::<_, f64>(0)).map(|t| (t, t + HEARTBEAT_REACH)));
    phases.mark("ai_heartbeats");
    let rows = c
        .query(
            "SELECT device_id, ts, kind, (body->>'until')::float8 FROM events
             WHERE device_id = ANY($1) AND kind IN ('present', 'pause', 'resume') AND ts >= $2 AND ts <= $3 ORDER BY device_id, ts, seq",
            &[&devices, &(start - PAUSE_MAX_SECS), &(end + PRESENT_SECS)],
        )
        .await?;
    for (i, r) in rows.iter().enumerate() {
        let (device, ts, kind): (i64, f64, &str) = (r.get(0), r.get(1), r.get(2));
        match kind {
            "present" => seen.push((ts - PRESENT_SECS, ts)),
            "pause" => {
                if let Some(until) = r.get::<_, Option<f64>>(3) {
                    let resumed = rows[i + 1..]
                        .iter()
                        .take_while(|n| n.get::<_, i64>(0) == device)
                        .find(|n| n.get::<_, &str>(2) == "resume")
                        .map_or(f64::MAX, |n| n.get(1));
                    seen.push((ts, until.min(resumed).min(ts + PAUSE_MAX_SECS)));
                }
            }
            _ => {}
        }
    }
    phases.mark("present_pauses");
    let out = union(seen.into_iter().filter(|(s, e)| e > s).collect());
    if let Some(ms) = phases.slow() {
        tracing::warn!(user_id, window_secs = (end - start).round(), ai_heartbeats = ai.len(), presents = rows.len(), ms = %format!("{ms:.1}"), steps = %phases, "slow hackatime merge read");
    }
    Ok(out)
}

/// Sorted, disjoint `list` less sorted, disjoint `holes`.
pub fn minus(list: &[Interval], holes: &[Interval]) -> Vec<Interval> {
    let mut out = Vec::new();
    let mut i = 0;
    for &(lo, hi) in list {
        while i < holes.len() && holes[i].1 <= lo {
            i += 1;
        }
        let mut at = lo;
        let mut j = i;
        while j < holes.len() && holes[j].0 < hi {
            if holes[j].0 > at {
                out.push((at, holes[j].0));
            }
            at = at.max(holes[j].1);
            j += 1;
        }
        if at < hi {
            out.push((at, hi));
        }
    }
    out
}

fn hull(lists: &[&[Interval]]) -> Option<(f64, f64)> {
    let lo = lists.iter().filter_map(|l| l.first()).map(|i| i.0).fold(f64::INFINITY, f64::min);
    let hi = lists.iter().filter_map(|l| l.last()).map(|i| i.1).fold(f64::NEG_INFINITY, f64::max);
    (lo < hi).then_some((lo, hi))
}

/// Hackatime time in `win` on `projects` (all when None) from where Kairos wasn't.
pub async fn unseen(st: &St, user_id: i64, p: &Person, win: (f64, f64), projects: Option<&[String]>) -> Res<Result<Vec<Interval>, Status>> {
    let theirs = match spans(st, p, win, projects).await {
        Ok(s) => s,
        Err(s) => return Ok(Err(s)),
    };
    let Some(span) = hull(&[theirs.as_slice()]) else { return Ok(Ok(Vec::new())) };
    Ok(Ok(minus(&theirs, &seen_by_kairos(st, user_id, span).await?)))
}

/// `unseen` for each name on its own.
pub async fn unseen_by_project(st: &St, user_id: i64, p: &Person, win: (f64, f64), names: &[String]) -> Res<Result<Vec<(String, Vec<Interval>)>, Status>> {
    let names = &names[..names.len().min(MAX_PROJECTS)];
    let mut theirs = Vec::new();
    for (name, got) in names.iter().zip(join_all(names.iter().map(|n| spans(st, p, win, Some(std::slice::from_ref(n))))).await) {
        match got {
            Ok(s) => theirs.push((name.clone(), s)),
            Err(s) => return Ok(Err(s)),
        }
    }
    let lists: Vec<&[Interval]> = theirs.iter().map(|(_, s)| s.as_slice()).collect();
    let Some(span) = hull(&lists) else { return Ok(Ok(theirs)) };
    let seen = seen_by_kairos(st, user_id, span).await?;
    Ok(Ok(theirs.into_iter().map(|(n, s)| (n, minus(&s, &seen))).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cache_stays_within_its_bytes() {
        let mut kept = Kept::default();
        let body = Bytes::from(vec![b'1'; MAX_CACHED_BYTES / 8]);
        for i in 0..100 {
            kept.put(format!("path {i}"), 200, body.clone());
            assert!(kept.answers.values().map(|a| a.2.len()).sum::<usize>() <= MAX_CACHED_BYTES);
            assert!(kept.answers.contains_key(&format!("path {i}")), "the newest answer is kept");
        }
        kept.put("path 99".into(), 200, Bytes::from_static(b"{}"));
        assert_eq!(kept.bytes, kept.answers.iter().map(|(k, a)| k.len() + a.2.len()).sum::<usize>());
        kept.put("huge".into(), 200, Bytes::from(vec![b'1'; MAX_CACHED_BYTES + 1]));
        assert!(!kept.answers.contains_key("huge"));
    }

    #[test]
    fn minus_cuts_holes_out() {
        let list = [(0.0, 10.0), (20.0, 30.0)];
        assert_eq!(minus(&list, &[]), list.to_vec());
        assert_eq!(minus(&list, &[(2.0, 4.0), (8.0, 22.0), (25.0, 26.0)]), vec![(0.0, 2.0), (4.0, 8.0), (22.0, 25.0), (26.0, 30.0)]);
        assert_eq!(minus(&list, &[(-5.0, 40.0)]), Vec::<Interval>::new());
        assert_eq!(minus(&list, &[(10.0, 20.0)]), list.to_vec());
    }

    #[test]
    fn only_slack_ids_pass_through() {
        assert!(slack_like("U0ASP2H0ZDX"));
        assert!(slack_like("W012ABCDEF"));
        assert!(!slack_like("42"));
        assert!(!slack_like("olive"));
        assert!(!slack_like("u0asp2h0zdx"));
        assert!(!slack_like("U0A"));
    }
}
