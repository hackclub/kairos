//! Shaped like Hackatime's API so a program changes only its base URL.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use axum::extract::{Path, Query, Request, State};
use axum::http::{header, Extensions, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::middleware::{from_fn, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, Months, NaiveDate, NaiveDateTime, Utc};
use kairos_core::{total_secs, union, Interval};
use serde_json::{json, Value};

use crate::aliases::{self, canon_projects};
use crate::api::stats::{hidden_projects, languages, load_carved_groups, load_carved_totals};
use crate::auth::{User, USER_COLUMNS};
use crate::credit::MAX_SPAN;
use crate::hackatime::{self, Person, Status, MAX_PROJECTS};
use crate::leaderboard::{self, Period};
use crate::limits::{self, Bucket};
use crate::programs::{self, Key};
use crate::util::{bearer, err, now, urlenc, Res};
use crate::web::timelapse;
use crate::{accounts, streak, St};

const HEARTBEAT_TIMEOUT: f64 = 120.0;
const MAX_TIME: f64 = 253_402_300_799.0;
const DAY: f64 = 86_400.0;
// The order credit uses when it carves overlapping devices, so per-class seconds add up to the total.
const CLASS_ORDER: &[&str] = &["typing", "editing", "terminal", "testing", "making", "reading", "bridge", "trip", "remote"];

pub fn router() -> Router<St> {
    Router::new()
        .route("/api/v1/users/lookup_slack_uid/{id}", get(lookup_slack_uid))
        .route("/api/v1/users/lookup_email/{email}", get(lookup_email))
        .route("/api/v1/users/{username}/stats", get(stats))
        .route("/api/v1/users/{username}/projects", get(projects))
        .route("/api/v1/users/{username}/projects/details", get(projects_details))
        .route("/api/v1/users/{username}/project/{*name}", get(project))
        .route("/api/v1/users/{username}/frames/{*name}", get(frames))
        .route("/api/v1/users/{username}/heartbeats/spans", get(heartbeat_spans))
        .route("/api/v1/users/{username}/trust_factor", get(trust_factor))
        .route("/api/v1/leaderboard", get(daily_board))
        .route("/api/v1/leaderboard/daily", get(daily_board))
        .route("/api/v1/leaderboard/weekly", get(weekly_board))
        .layer(from_fn(cors))
}

async fn cors(req: Request, next: Next) -> Response {
    let preflight = req.method() == Method::OPTIONS;
    let requested = req.headers().get(header::ACCESS_CONTROL_REQUEST_HEADERS).cloned();
    let mut res = if preflight { StatusCode::NO_CONTENT.into_response() } else { next.run(req).await };
    let h = res.headers_mut();
    h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if preflight {
        h.insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("GET, OPTIONS"));
        h.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, requested.unwrap_or(HeaderValue::from_static("authorization, content-type")));
        h.insert(header::ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("86400"));
    }
    res
}

/// Query parameters the way Rails reads them: the last duplicate wins and blank means absent.
struct P(HashMap<String, String>);

impl P {
    fn raw(&self, k: &str) -> Option<&str> {
        self.0.get(k).map(String::as_str)
    }

    fn get(&self, k: &str) -> Option<&str> {
        self.raw(k).filter(|v| !v.trim().is_empty())
    }

    fn is_true(&self, k: &str) -> bool {
        self.raw(k) == Some("true")
    }
}

/// Ruby's `split(",")`: trailing empty pieces are dropped.
fn csv(s: &str) -> Vec<String> {
    let mut v: Vec<String> = s.split(',').map(String::from).collect();
    while v.last().is_some_and(String::is_empty) {
        v.pop();
    }
    v
}

fn unprocessable(msg: String) -> crate::util::AppError {
    err(StatusCode::UNPROCESSABLE_ENTITY, &msg)
}

pub enum Caller {
    Anonymous,
    User(i64),
    Program(Key),
}

async fn authenticate(st: &St, h: &HeaderMap, ext: &Extensions, p: &P) -> Res<Caller> {
    let key = bearer(h).or_else(|| p.get("api_key").map(String::from)).filter(|k| !k.is_empty());
    let caller = match key {
        None => Caller::Anonymous,
        Some(k) if k.starts_with(programs::KEY_PREFIX) => programs::key_by_token(st, &k).await?.map_or(Caller::Anonymous, Caller::Program),
        Some(k) => match accounts::editor_key_user(st, &k).await? {
            Some(uid) if !is_banned(st, uid).await? => Caller::User(uid),
            _ => Caller::Anonymous,
        },
    };
    match &caller {
        Caller::Program(k) => limits::check(st, Bucket::Program, &k.id.to_string())?,
        _ => limits::check(st, Bucket::Api, &limits::ip_key(limits::client_ip(ext, h, &st.config.trusted_proxies)))?,
    }
    Ok(caller)
}

// A banned user's own key stops working for the API, as a convicted Hackatime user's does.
async fn is_banned(st: &St, user_id: i64) -> Res<bool> {
    let c = st.pool.get().await?;
    Ok(c.query_opt("SELECT trust = 'banned' FROM users WHERE id = $1", &[&user_id]).await?.is_some_and(|r| r.get(0)))
}

struct Target {
    user: User,
    trust: String,
    slack: Option<String>,
}

/// Numeric id, then Slack id, then Hack Club Auth subject, then username (case-insensitive). A Slack id never falls back
/// to a username, or someone could take another person's Slack id as their username and answer reads for them.
async fn find(st: &St, ident: &str) -> Res<Option<Target>> {
    if ident.is_empty() || ident.len() > 200 {
        return Ok(None);
    }
    let numeric: Option<i64> = if ident.bytes().all(|b| b.is_ascii_digit()) { ident.parse().ok() } else { None };
    let c = st.pool.get().await?;
    let rows = c
        .query(
            &format!(
                "SELECT {USER_COLUMNS}, u.trust, u.slack_id, u.hca_sub FROM users u
                 WHERE u.id = $2 OR u.slack_id = $1 OR u.hca_sub = $1 OR u.username = lower($1) ORDER BY u.id"
            ),
            &[&ident, &numeric],
        )
        .await?;
    let lower = ident.to_lowercase();
    let pick = numeric
        .and_then(|n| rows.iter().find(|r| r.get::<_, i64>("id") == n))
        .or_else(|| rows.iter().find(|r| r.get::<_, Option<String>>("slack_id").as_deref() == Some(ident)))
        .or_else(|| rows.iter().find(|r| r.get::<_, String>("hca_sub") == ident))
        .or_else(|| rows.iter().find(|r| !hackatime::slack_like(ident) && r.get::<_, String>("username") == lower));
    Ok(pick.map(|r| Target { user: User::from_row(r), trust: r.get("trust"), slack: r.get("slack_id") }))
}

struct Access {
    owner: bool,
    program: bool,
}

impl Access {
    // Project hiding is a privacy setting for the public. The owner and every program with a key see everything.
    fn sees_hidden(&self) -> bool {
        self.owner || self.program
    }
}

async fn open(st: &St, caller: &Caller, ident: &str, endpoint: &str) -> Res<(Target, Access)> {
    let found = match (ident, caller) {
        ("my", Caller::User(id)) => find(st, &id.to_string()).await?,
        ("my", _) => None,
        _ => find(st, ident).await?,
    };
    let t = found.ok_or_else(|| err(StatusCode::NOT_FOUND, "User not found"))?;
    let access = match caller {
        Caller::Program(k) => {
            programs::audit_read(st, k, t.user.id, endpoint).await?;
            Access { owner: false, program: true }
        }
        Caller::User(id) if *id == t.user.id => Access { owner: true, program: false },
        _ if t.user.is_public => Access { owner: false, program: false },
        _ => return Err(err(StatusCode::FORBIDDEN, "user has disabled public stats")),
    };
    Ok((t, access))
}

enum Opened {
    Kairos(Target, Access),
    Hackatime(Response),
}

/// `open`, except that a program asking about someone with no Kairos account, by Slack id, gets Hackatime's own answer.
async fn open_any(st: &St, h: &HeaderMap, uri: &Uri, p: &P, caller: &Caller, ident: &str, endpoint: &str) -> Res<Opened> {
    match open(st, caller, ident, endpoint).await {
        Ok((t, a)) => Ok(Opened::Kairos(t, a)),
        Err(e) if e.status == StatusCode::NOT_FOUND && matches!(caller, Caller::Program(_)) && hackatime::slack_like(ident) => {
            Ok(Opened::Hackatime(pass(st, h, uri, p, ident).await?))
        }
        Err(e) => Err(e),
    }
}

async fn pass(st: &St, h: &HeaderMap, uri: &Uri, p: &P, slack: &str) -> Res<Response> {
    let token = match hackatime::person(st, h, slack).await? {
        Ok(person) => person.token,
        Err(_) => return Ok(err(StatusCode::BAD_GATEWAY, "couldn't reach Hackatime").into_response()),
    };
    let mut pairs: Vec<(&String, &String)> = p.0.iter().filter(|(k, _)| k.as_str() != "api_key").collect();
    pairs.sort();
    let query: Vec<String> = pairs.iter().map(|(k, v)| format!("{}={}", urlenc(k), urlenc(v))).collect();
    let path = if query.is_empty() { uri.path().to_string() } else { format!("{}?{}", uri.path(), query.join("&")) };
    Ok(hackatime::forward(st, token.as_deref(), &path).await)
}

/// The Hackatime side of a program's read: None for everyone else, whose answers stay Kairos's alone.
type Ht = Option<Result<Person, Status>>;

async fn hackatime_side(st: &St, h: &HeaderMap, caller: &Caller, t: &Target) -> Res<Ht> {
    if !matches!(caller, Caller::Program(_)) {
        return Ok(None);
    }
    let Some(slack) = t.slack.as_deref() else { return Ok(Some(Err(Status::NoSlackId))) };
    Ok(Some(hackatime::person(st, h, slack).await?))
}

fn skip(ht: Ht, why: Status) -> Ht {
    ht.map(|_| Err(why))
}

/// Adds the Hackatime time from where Kairos wasn't to `iv`: Some((seconds added, status)) on a program's read.
async fn add_unseen(st: &St, user_id: i64, ht: &Ht, win: (f64, f64), projects: Option<&[String]>, iv: &mut Vec<Interval>) -> Res<Option<(i64, Status)>> {
    let p = match ht {
        None => return Ok(None),
        Some(Err(why)) => return Ok(Some((0, *why))),
        Some(Ok(p)) => p,
    };
    match hackatime::unseen(st, user_id, p, win, projects).await? {
        Ok(extra) => {
            let secs = total_secs(&extra).round() as i64;
            *iv = union(std::mem::take(iv).into_iter().chain(extra).collect());
            Ok(Some((secs, Status::Ok)))
        }
        Err(why) => Ok(Some((0, why))),
    }
}

fn split_json(extra: Option<(i64, Status)>) -> Option<Value> {
    extra.map(|(secs, status)| json!({ "hackatime_seconds": secs, "hackatime": status.as_str() }))
}

/// Hackatime's projects in `win`, most time first, at most MAX_PROJECTS: the named ones, or else every one.
async fn hackatime_projects(st: &St, p: &Person, win: (f64, f64), only: Option<&[String]>) -> Result<Vec<Value>, Status> {
    let mut rows = hackatime::project_rows(st, p, win, only).await?;
    rows.sort_by_key(|r| std::cmp::Reverse(r["total_seconds"].as_i64().unwrap_or(0)));
    rows.truncate(MAX_PROJECTS);
    Ok(rows)
}

/// The names of the rows that have time. Hackatime counts a project's time and its spans alike, so one with 0 seconds has no
/// span to ask for.
fn timed_names(rows: &[Value]) -> Vec<String> {
    rows.iter().filter(|r| r["total_seconds"].as_f64() != Some(0.0)).filter_map(|r| r["name"].as_str()).map(String::from).collect()
}

async fn hidden_for(st: &St, t: &Target, a: &Access) -> Res<HashSet<String>> {
    if a.sees_hidden() {
        Ok(HashSet::new())
    } else {
        hidden_projects(st, t.user.id).await
    }
}

fn trust_level(trust: &str) -> (&'static str, i64) {
    match trust {
        "trusted" => ("green", 2),
        "banned" => ("red", 1),
        _ => ("blue", 0),
    }
}

fn trust_json(trust: &str) -> Value {
    let (level, value) = trust_level(trust);
    json!({ "trust_level": level, "trust_value": value })
}

pub fn category(class: &str) -> &'static str {
    match class {
        // Bridging time and trips sit almost all between prompts and replies.
        "typing" | "reading" | "bridge" | "trip" | "remote" => "ai coding",
        "terminal" | "editing" => "coding",
        "testing" => "running tests",
        "making" => "designing",
        _ => "coding",
    }
}

// `researching` stays for Hackatime clients that filter by it, though no class maps to it. `designing` (making time)
// only shows for people who have some.
const CATEGORIES: &[&str] = &["ai coding", "coding", "running tests", "researching"];

/// Ruby's `Time.zone.parse` for UTC, limited to ISO 8601 dates and times (offsets and `Z` honoured).
pub(crate) fn parse_time(s: &str) -> Option<f64> {
    let s = s.trim();
    let at = |t: DateTime<Utc>| t.timestamp() as f64 + f64::from(t.timestamp_subsec_nanos()) / 1e9;
    if let Ok(d) = DateTime::parse_from_rfc3339(s) {
        return Some(at(d.with_timezone(&Utc)));
    }
    for f in ["%Y-%m-%d %H:%M:%S%.f %z", "%Y-%m-%d %H:%M:%S%.f%z", "%Y-%m-%dT%H:%M:%S%.f%z", "%Y-%m-%d %H:%M%z", "%Y-%m-%dT%H:%M%z"] {
        if let Ok(d) = DateTime::parse_from_str(s, f) {
            return Some(at(d.with_timezone(&Utc)));
        }
    }
    for f in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M"] {
        if let Ok(d) = NaiveDateTime::parse_from_str(s, f) {
            return Some(at(d.and_utc()));
        }
    }
    NaiveDate::parse_from_str(s, "%Y-%m-%d").ok().and_then(|d| d.and_hms_opt(0, 0, 0)).map(|d| at(d.and_utc()))
}

fn years_ago(n: u32) -> f64 {
    Utc::now().checked_sub_months(Months::new(12 * n)).map_or(0.0, |t| t.timestamp() as f64)
}

fn next_midnight() -> f64 {
    (now() / DAY).floor() * DAY + DAY
}

/// 422 `Invalid <name>` if it doesn't parse; absent or blank gives None.
fn strict(p: &P, key: &str) -> Res<Option<f64>> {
    match p.get(key) {
        None => Ok(None),
        Some(s) => parse_time(s).map(Some).ok_or_else(|| unprocessable(format!("Invalid {key}"))),
    }
}

fn lenient(p: &P, keys: &[&str], default: f64) -> f64 {
    keys.iter().filter_map(|k| p.get(k)).find_map(parse_time).unwrap_or(default)
}

fn simple(s: i64) -> String {
    let (h, m) = (s / 3600, (s % 3600) / 60);
    match (h, m) {
        (0, 0) => "0m".into(),
        (h, 0) => format!("{h}h"),
        (0, m) => format!("{m}m"),
        (h, m) => format!("{h}h {m}m"),
    }
}

fn detailed(s: i64) -> String {
    let (h, m, sec) = (s / 3600, (s % 3600) / 60, s % 60);
    [(h, 'h'), (m, 'm'), (sec, 's')].iter().filter(|(n, _)| *n > 0).map(|(n, u)| format!("{n}{u}")).collect::<Vec<_>>().join(" ")
}

fn digital(s: i64) -> String {
    format!("{:02}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
}

fn iso(t: f64) -> String {
    DateTime::from_timestamp(t.floor() as i64, 0).map_or_else(String::new, |d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

fn language_color(name: &str) -> &'static str {
    match name {
        "Rust" => "#dea584",
        "Python" => "#3572A5",
        "JavaScript" => "#f1e05a",
        "TypeScript" => "#3178c6",
        "Ruby" => "#701516",
        "Go" => "#00ADD8",
        "Java" => "#b07219",
        "Kotlin" => "#A97BFF",
        "Swift" => "#F05138",
        "C" => "#555555",
        "C++" => "#f34b7d",
        "C#" => "#178600",
        "HTML" => "#e34c26",
        "CSS" => "#563d7c",
        "SCSS" => "#c6538c",
        "Svelte" => "#ff3e00",
        "Vue" => "#41b883",
        "PHP" => "#4F5D95",
        "Shell" => "#89e051",
        "Bash" => "#89e051",
        "Lua" => "#000080",
        "Dart" => "#00B4AB",
        "Elixir" => "#6e4a7e",
        "Haskell" => "#5e5086",
        "Zig" => "#ec915c",
        "Markdown" => "#083fa1",
        "JSON" => "#292929",
        "YAML" => "#cb171e",
        "TOML" => "#9c4221",
        "SQL" => "#e38c00",
        "Dockerfile" => "#384d54",
        _ => "#888888",
    }
}

fn entry(name: &str, secs: i64, total: i64, color: bool) -> Value {
    let percent = if total > 0 { (100.0 * secs as f64 / total as f64 * 100.0).round() / 100.0 } else { 0.0 };
    let name = if name.is_empty() { "Other" } else { name };
    let mut v = json!({
        "name": name,
        "total_seconds": secs,
        "text": simple(secs),
        "hours": secs / 3600,
        "minutes": (secs % 3600) / 60,
        "percent": percent,
        "digital": digital(secs),
    });
    if color {
        v["color"] = json!(language_color(name));
    }
    v
}

fn chunk(items: &[(String, f64)], total: i64, limit: usize, color: bool) -> Vec<Value> {
    let mut rows: Vec<(&str, i64)> = items.iter().map(|(n, s)| (n.as_str(), s.round() as i64)).collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    if limit > 0 {
        rows.truncate(limit);
    }
    rows.into_iter().map(|(n, s)| entry(n, s, total, color)).collect()
}

/// Ruby's `to_i` on a string: leading digits, anything else is 0.
fn to_i(s: &str) -> i64 {
    let s = s.trim_start();
    let (neg, s) = s.strip_prefix('-').map_or((false, s.strip_prefix('+').unwrap_or(s)), |r| (true, r));
    let n: i64 = s.chars().take_while(char::is_ascii_digit).collect::<String>().parse().unwrap_or(0);
    if neg {
        -n
    } else {
        n
    }
}

async fn canonical_filter(st: &St, user_id: i64, list: Option<Vec<String>>) -> Res<Option<Vec<String>>> {
    match list {
        None => Ok(None),
        Some(l) => Ok(Some(aliases::canonical_list(&st.pool.get().await?, user_id, &l).await?)),
    }
}

pub(crate) fn counts(project: Option<&str>, projects: Option<&[String]>, hidden: &HashSet<String>) -> bool {
    project.is_some_and(|p| !hidden.contains(p) && projects.is_none_or(|l| l.iter().any(|x| x == p)))
}

async fn agent_seconds(st: &St, user_id: i64, (start, end): (f64, f64), projects: Option<&[String]>, hidden: &HashSet<String>) -> Res<f64> {
    let c = st.pool.get().await?;
    let (aliases, rows) = tokio::try_join!(
        async { aliases::map(&c, user_id).await },
        async {
            c.query(
                "SELECT start_ts, end_ts, project FROM agent_spans
                 WHERE user_id = $1 AND start_ts >= $2 AND start_ts < $3 AND end_ts > $4",
                &[&user_id, &(start - MAX_SPAN), &end, &start],
            )
            .await
            .map_err(anyhow::Error::from)
        }
    )?;
    let iv = rows
        .iter()
        .filter(|r| {
            let p: Option<&str> = r.get(2);
            let canon = p.map(|s| aliases.get(s).map(String::as_str).unwrap_or(s));
            counts(canon, projects, hidden)
        })
        .map(|r| (r.get::<_, f64>(0).max(start), r.get::<_, f64>(1).min(end)))
        .filter(|(s, e)| e > s)
        .collect();
    Ok(total_secs(&union(iv)))
}

/// Only gaps of at most two minutes between coding heartbeats count; a longer one contributes nothing.
async fn unique_seconds(st: &St, user_id: i64, (start, end): (f64, f64), projects: &[String], hidden: &HashSet<String>) -> Res<i64> {
    let names: Vec<String> = projects.iter().filter(|p| !hidden.contains(*p)).cloned().collect();
    let c = st.pool.get().await?;
    let rows = c
        .query(
            "SELECT h.time FROM heartbeats h LEFT JOIN project_aliases a ON a.user_id = h.user_id AND a.alias = h.project
             WHERE h.user_id = $1 AND COALESCE(a.canonical, h.project) = ANY($2) AND COALESCE(h.category, 'coding') = 'coding'
             AND h.time >= $3 AND h.time <= $4 AND h.time >= 0 AND h.time <= $5 ORDER BY h.time",
            &[&user_id, &names, &start, &end, &MAX_TIME],
        )
        .await?;
    let times: Vec<f64> = rows.iter().map(|r| r.get(0)).collect();
    let secs: f64 = times.windows(2).map(|w| w[1] - w[0]).filter(|g| *g > 0.0 && *g <= HEARTBEAT_TIMEOUT).sum();
    Ok(secs.floor() as i64)
}

async fn stats(
    State(st): State<St>,
    h: HeaderMap,
    ext: Extensions,
    uri: Uri,
    Path(ident): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Res<Response> {
    let p = P(q);
    let caller = authenticate(&st, &h, &ext, &p).await?;
    let (t, access) = match open_any(&st, &h, &uri, &p, &caller, &ident, "stats").await? {
        Opened::Kairos(t, a) => (t, a),
        Opened::Hackatime(r) => return Ok(r),
    };
    let u = &t.user;

    let start = strict(&p, "start_date")?;
    let end = strict(&p, "end_date")?;
    let named: Option<Vec<String>> = p.get("filter_by_project").map(csv);
    let projects = canonical_filter(&st, u.id, named.clone()).await?;
    let features = p.raw("features").map_or_else(|| vec!["languages".to_string()], csv);
    let limit = p.raw("limit").map_or(0, to_i).max(0) as usize;
    let no_ai = p.is_true("no_ai_coding");
    let test = p.is_true("test_param");
    let hidden = hidden_for(&st, &t, &access).await?;
    let not_ai = |class: &str| !no_ai || category(class) != "ai coding";
    let ht = hackatime_side(&st, &h, &caller, &t).await?;

    if p.is_true("total_seconds") {
        // Only this branch reads filter_by_category, and not in strict (test_param) mode. Kairos credit is
        // already clipped to the window, so boundary_aware has nothing left to change.
        let cats = if test { None } else { p.get("filter_by_category").map(csv) };
        let win = if test {
            (start.unwrap_or_else(|| years_ago(10)).floor(), end.map_or(next_midnight() - 1.0, f64::floor))
        } else {
            (start.unwrap_or_else(|| years_ago(10)), end.unwrap_or_else(next_midnight))
        };
        let keep_cls = |class: &str| not_ai(class) && cats.as_ref().is_none_or(|c| c.iter().any(|x| x == category(class)));
        // Hackatime's spans carry no category, so a category filter leaves its time out.
        let ht = if cats.is_some() || no_ai { skip(ht, Status::CategoryFilter) } else { ht };
        if !matches!(ht, Some(Ok(_))) {
            if let Some(totals) = load_carved_totals(&st, u.id, win.0, win.1).await? {
                let secs: f64 = totals
                    .iter()
                    .filter(|g| keep_cls(&g.class) && counts(g.project.as_deref(), projects.as_deref(), &hidden))
                    .map(|g| g.seconds)
                    .sum();
                let extra = match &ht {
                    Some(Err(why)) => Some((0, *why)),
                    _ => None,
                };
                let mut body = json!({ "total_seconds": secs.round() as i64 });
                if let Some(split) = split_json(extra) {
                    body["kairos"] = split;
                }
                return Ok(Json(body).into_response());
            }
        }
        let carved = load_carved_groups(&st, u.id, win.0, win.1).await?;
        let keep: Vec<bool> = carved
            .groups
            .iter()
            .map(|g| keep_cls(&g.class) && counts(g.project.as_deref(), projects.as_deref(), &hidden))
            .collect();
        let mut iv = carved.merged_intervals(&keep);
        let extra = add_unseen(&st, u.id, &ht, win, named.as_deref(), &mut iv).await?;
        let mut body = json!({ "total_seconds": total_secs(&iv).round() as i64 });
        if let Some(split) = split_json(extra) {
            body["kairos"] = split;
        }
        return Ok(Json(body).into_response());
    }

    let win = (start.unwrap_or_else(|| years_ago(10)).floor(), end.map_or(next_midnight() - 1.0, f64::floor));
    let ht = if no_ai { skip(ht, Status::CategoryFilter) } else { ht };
    let want_langs = features.iter().any(|f| f == "languages");
    let has_lang_beats = if want_langs && !matches!(ht, Some(Ok(_))) {
        let c = st.pool.get().await?;
        c.query_one(
            "SELECT EXISTS (SELECT 1 FROM heartbeats WHERE user_id = $1 AND time >= $2 AND time < $3 AND language IS NOT NULL)",
            &[&u.id, &(win.0 - HEARTBEAT_TIMEOUT), &win.1],
        )
        .await?
        .get::<_, bool>(0)
    } else {
        want_langs
    };
    let fast_totals = if !matches!(ht, Some(Ok(_))) && !has_lang_beats {
        load_carved_totals(&st, u.id, win.0, win.1).await?
    } else {
        None
    };

    let (credit, extra, total, by_project_base, by_class_list) = if let Some(totals) = fast_totals {
        let mut secs_total = 0.0;
        let mut by_project: BTreeMap<String, f64> = BTreeMap::new();
        let mut by_class: HashMap<String, f64> = HashMap::new();
        let mut classes: Vec<String> = CLASS_ORDER.iter().map(|s| (*s).to_string()).collect();
        for g in &totals {
            if !not_ai(&g.class) || !counts(g.project.as_deref(), projects.as_deref(), &hidden) {
                continue;
            }
            if !classes.iter().any(|c| c == &g.class) {
                classes.push(g.class.clone());
            }
            if g.seconds > 0.0 {
                secs_total += g.seconds;
                *by_project.entry(g.project.clone().unwrap_or_default()).or_default() += g.seconds;
                *by_class.entry(g.class.clone()).or_default() += g.seconds;
            }
        }
        let carved: Vec<(String, f64)> = classes.into_iter().filter_map(|c| by_class.remove(&c).map(|s| (c, s))).collect();
        let extra = match &ht {
            Some(Err(why)) => Some((0, *why)),
            _ => None,
        };
        (Vec::new(), extra, secs_total.round() as i64, by_project, carved)
    } else {
        let carved_groups = load_carved_groups(&st, u.id, win.0, win.1).await?;
        let keep: Vec<bool> = carved_groups
            .groups
            .iter()
            .map(|g| not_ai(&g.class) && counts(g.project.as_deref(), projects.as_deref(), &hidden))
            .collect();
        let credit = carved_groups.merged_intervals(&keep);
        let group_secs = carved_groups.group_seconds(&keep);
        let mut all = credit.clone();
        let extra = add_unseen(&st, u.id, &ht, win, named.as_deref(), &mut all).await?;
        let total = total_secs(&all).round() as i64;
        let mut by_project: BTreeMap<String, f64> = BTreeMap::new();
        let mut by_class: HashMap<&str, f64> = HashMap::new();
        for (g, &s) in carved_groups.groups.iter().zip(&group_secs) {
            if s > 0.0 {
                *by_project.entry(g.project.clone().unwrap_or_default()).or_default() += s;
                *by_class.entry(g.class.as_str()).or_default() += s;
            }
        }
        let mut classes: Vec<&str> = CLASS_ORDER.to_vec();
        for g in &carved_groups.groups {
            if !classes.contains(&g.class.as_str()) {
                classes.push(&g.class);
            }
        }
        let carved: Vec<(String, f64)> = classes.into_iter().filter_map(|c| by_class.get(c).map(|&s| (c.to_string(), s))).collect();
        (credit, extra, total, by_project, carved)
    };

    let (start_i, end_i) = (win.0 as i64, win.1 as i64);
    // Whole days only, and an integer average, as Hackatime computes them.
    let days = (end_i - start_i).div_euclid(86_400);
    let average = if days == 0 { 0 } else { total / days };
    let mut data = json!({
        "username": u.display_name.as_deref().unwrap_or(&u.username),
        "user_id": u.id.to_string(),
        "is_coding_activity_visible": true,
        "is_other_usage_visible": true,
        "status": "ok",
        "start": iso(win.0),
        "end": iso(win.1),
        "range": "all_time",
        "human_readable_range": "All Time",
        "total_seconds": total,
        "daily_average": average,
        "human_readable_total": detailed(total),
        "human_readable_daily_average": detailed(average),
    });
    let want_unique = projects.as_deref().filter(|_| p.raw("features").is_some_and(|f| f.contains("projects")));
    let today = Utc::now().with_timezone(&u.tz()).date_naive();
    let (langs, unique_secs, streak, agent_secs) = tokio::try_join!(
        async {
            if want_langs && has_lang_beats {
                Ok(Some(languages(&st, u.id, &credit, win.0, win.1).await?))
            } else if want_langs {
                Ok(Some(Vec::new()))
            } else {
                Ok(None)
            }
        },
        async {
            if let Some(list) = want_unique {
                Ok(Some(unique_seconds(&st, u.id, win, list, &hidden).await?))
            } else {
                Ok(None)
            }
        },
        async {
            let c = st.pool.get().await?;
            Ok(streak::current(&c, u.id, today).await?)
        },
        agent_seconds(&st, u.id, win, projects.as_deref(), &hidden),
    )?;
    if let Some(langs) = langs {
        data["languages"] = json!(chunk(&langs, total, limit, true));
    }
    let mut projects_hackatime: Option<Status> = None;
    if features.iter().any(|f| f == "projects") {
        let mut by_project = by_project_base;
        if let (Some(Ok(person)), Some((_, Status::Ok))) = (&ht, extra) {
            let names = match &named {
                Some(list) => Ok(list.clone()),
                None => hackatime_projects(&st, person, win, None).await.map(|rows| timed_names(&rows)),
            };
            match names {
                Ok(names) => match hackatime::unseen_by_project(&st, u.id, person, win, &names).await? {
                    Ok(list) => {
                        for (name, iv) in list {
                            let secs = total_secs(&iv);
                            if secs > 0.0 {
                                *by_project.entry(name).or_default() += secs;
                            }
                        }
                    }
                    Err(why) => projects_hackatime = Some(why),
                },
                Err(why) => projects_hackatime = Some(why),
            }
        }
        data["projects"] = json!(chunk(&by_project.into_iter().collect::<Vec<_>>(), total, limit, false));
    }
    if let Some(u_secs) = unique_secs {
        data["unique_total_seconds"] = json!(u_secs);
    }
    data["streak"] = json!(streak);

    let carved = by_class_list;
    let mut cats: BTreeMap<&str, f64> = CATEGORIES.iter().map(|c| (*c, 0.0)).collect();
    for (class, secs) in &carved {
        *cats.entry(category(class)).or_default() += secs;
    }
    let mut kairos = json!({
        "focus_seconds": carved.iter().map(|(c, s)| (c.clone(), s.round() as i64)).collect::<BTreeMap<_, _>>(),
        "categories": cats.into_iter().map(|(c, s)| (c, s.round() as i64)).collect::<BTreeMap<_, _>>(),
        "agent_seconds": agent_secs.round() as i64,
    });
    if let Some((secs, status)) = extra {
        kairos["hackatime_seconds"] = json!(secs);
        kairos["hackatime"] = json!(status.as_str());
    }
    if let Some(status) = projects_hackatime {
        kairos["hackatime_projects"] = json!(status.as_str());
    }
    data["kairos"] = kairos;
    Ok(Json(json!({ "data": data, "trust_factor": trust_json(&t.trust) })).into_response())
}

async fn heartbeat_projects(st: &St, user_id: i64, (start, end): (f64, f64)) -> Res<BTreeSet<String>> {
    let c = st.pool.get().await?;
    let (aliases, rows) = tokio::try_join!(
        async { aliases::map(&c, user_id).await },
        async {
            c.query(
                "SELECT DISTINCT project FROM heartbeats
                 WHERE user_id = $1 AND project IS NOT NULL AND project <> ''
                 AND time >= $2 AND time <= $3 AND time >= 0 AND time <= $4",
                &[&user_id, &start, &end, &MAX_TIME],
            )
            .await
            .map_err(anyhow::Error::from)
        }
    )?;
    Ok(rows
        .iter()
        .map(|r| {
            let p: String = r.get(0);
            aliases.get(&p).cloned().unwrap_or(p)
        })
        .collect())
}

async fn projects(
    State(st): State<St>,
    h: HeaderMap,
    ext: Extensions,
    uri: Uri,
    Path(ident): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Res<Response> {
    let p = P(q);
    let caller = authenticate(&st, &h, &ext, &p).await?;
    let (t, access) = match open_any(&st, &h, &uri, &p, &caller, &ident, "projects").await? {
        Opened::Kairos(t, a) => (t, a),
        Opened::Hackatime(r) => return Ok(r),
    };
    let hidden = hidden_for(&st, &t, &access).await?;
    let since = lenient(&p, &["since", "start", "start_date"], ((now() - 30.0 * DAY) / DAY).floor() * DAY);
    let until = lenient(&p, &["until", "until_date", "end", "end_date"], now());
    let (mut names, carved) = tokio::try_join!(
        heartbeat_projects(&st, t.user.id, (since, until)),
        load_carved_groups(&st, t.user.id, since, until),
    )?;
    let keep = vec![true; carved.groups.len()];
    let secs = carved.group_seconds(&keep);
    for (g, &s) in carved.groups.iter().zip(&secs) {
        if s > 0.0 {
            if let Some(p) = &g.project {
                names.insert(p.clone());
            }
        }
    }
    names.retain(|n| !hidden.contains(n));
    let mut body = json!({});
    if let Some(ht) = hackatime_side(&st, &h, &caller, &t).await? {
        let status = match ht {
            Ok(person) => match hackatime::project_names(&st, &person, (since, until)).await {
                Ok(theirs) => {
                    names.extend(theirs);
                    Status::Ok
                }
                Err(why) => why,
            },
            Err(why) => why,
        };
        body["kairos"] = json!({ "hackatime": status.as_str() });
    }
    body["projects"] = json!(names);
    Ok(Json(body).into_response())
}

async fn project_rows(st: &St, t: &Target, hidden: &HashSet<String>, win: (f64, f64), only: Option<&[String]>) -> Res<Vec<Value>> {
    let only = canonical_filter(st, t.user.id, only.map(<[String]>::to_vec)).await?;
    let only = only.as_deref();
    let (fast_totals, (aliases, beat_rows, repo_rows)) = tokio::try_join!(
        load_carved_totals(st, t.user.id, win.0, win.1),
        async {
            let c = st.pool.get().await?;
            let (aliases, beats, repos) = tokio::try_join!(
                async { aliases::map(&c, t.user.id).await },
                async {
                    c.query(
                        "SELECT project, count(*), min(time), max(time),
                                array_agg(DISTINCT language ORDER BY language) FILTER (WHERE language IS NOT NULL AND language <> '')
                         FROM heartbeats
                         WHERE user_id = $1 AND project IS NOT NULL AND project <> ''
                           AND time >= $2 AND time <= $3 AND time >= 0 AND time <= $4
                         GROUP BY 1",
                        &[&t.user.id, &win.0, &win.1, &MAX_TIME],
                    )
                    .await
                    .map_err(anyhow::Error::from)
                },
                async {
                    c.query(&format!("SELECT id, repo_url FROM {} p", canon_projects!()), &[&t.user.id])
                        .await
                        .map_err(anyhow::Error::from)
                },
            )?;
            Ok::<_, crate::util::AppError>((aliases, beats, repos))
        }
    )?;

    let mut seconds: HashMap<String, f64> = HashMap::new();
    let mut seen: HashMap<String, (f64, f64)> = HashMap::new();
    if let Some(totals) = fast_totals {
        for g in totals {
            if !counts(g.project.as_deref(), only, hidden) || g.seconds <= 0.0 {
                continue;
            }
            let name = g.project.unwrap_or_default();
            *seconds.entry(name.clone()).or_default() += g.seconds;
            seen.entry(name)
                .and_modify(|e| {
                    e.0 = e.0.min(g.first);
                    e.1 = e.1.max(g.last);
                })
                .or_insert((g.first, g.last));
        }
    } else {
        let carved = load_carved_groups(st, t.user.id, win.0, win.1).await?;
        let keep: Vec<bool> = carved.groups.iter().map(|g| counts(g.project.as_deref(), only, hidden)).collect();
        let mut g_secs = vec![0.0f64; carved.groups.len()];
        let mut g_first = vec![f64::INFINITY; carved.groups.len()];
        let mut g_last = vec![f64::NEG_INFINITY; carved.groups.len()];
        for &(s, e, g) in &carved.spans {
            if keep[g] && e > s {
                g_secs[g] += e - s;
                if s < g_first[g] {
                    g_first[g] = s;
                }
                if e > g_last[g] {
                    g_last[g] = e;
                }
            }
        }
        for (idx, g) in carved.groups.iter().enumerate() {
            if g_secs[idx] > 0.0 {
                let name = g.project.clone().unwrap_or_default();
                *seconds.entry(name.clone()).or_default() += g_secs[idx];
                seen.entry(name)
                    .and_modify(|e| {
                        e.0 = e.0.min(g_first[idx]);
                        e.1 = e.1.max(g_last[idx]);
                    })
                    .or_insert((g_first[idx], g_last[idx]));
            }
        }
    }

    let repos: HashMap<String, Option<String>> = repo_rows.iter().map(|r| (r.get(0), r.get(1))).collect();

    struct Beats {
        count: i64,
        first: f64,
        last: f64,
        languages: BTreeSet<String>,
    }
    let mut beats: HashMap<String, Beats> = HashMap::new();
    for r in &beat_rows {
        let raw: String = r.get(0);
        let canon = aliases.get(&raw).cloned().unwrap_or(raw);
        if only.is_some_and(|l| !l.iter().any(|x| x == &canon)) {
            continue;
        }
        let count: i64 = r.get(1);
        let first: f64 = r.get(2);
        let last: f64 = r.get(3);
        let langs: Vec<String> = r.get::<_, Option<Vec<String>>>(4).unwrap_or_default();
        beats
            .entry(canon)
            .and_modify(|b| {
                b.count += count;
                b.first = b.first.min(first);
                b.last = b.last.max(last);
                b.languages.extend(langs.iter().cloned());
            })
            .or_insert_with(|| Beats { count, first, last, languages: langs.into_iter().collect() });
    }

    let names: BTreeSet<&String> = seconds.keys().chain(beats.keys()).filter(|n| !hidden.contains(*n)).collect();
    let mut rows: Vec<(i64, Value)> = names
        .into_iter()
        .map(|name| {
            let b = beats.get(name);
            let s = seen.get(name);
            let first = [b.map(|b| b.first), s.map(|s| s.0)].into_iter().flatten().fold(f64::INFINITY, f64::min);
            let last = [b.map(|b| b.last), s.map(|s| s.1)].into_iter().flatten().fold(f64::NEG_INFINITY, f64::max);
            let total = seconds.get(name).map_or(0, |s| s.round() as i64);
            let langs: Vec<&String> = b.map(|b| b.languages.iter().collect()).unwrap_or_default();
            let row = json!({
                "name": name,
                "total_seconds": total,
                "languages": langs,
                "repo_url": repos.get(name).cloned().flatten(),
                "total_heartbeats": b.map_or(0, |b| b.count),
                "first_heartbeat": iso(first),
                "last_heartbeat": iso(last),
                "most_recent_heartbeat": iso(last),
                "archived": false,
            });
            (total, row)
        })
        .collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    Ok(rows.into_iter().map(|r| r.1).collect())
}

/// Adds each Hackatime project's time from where Kairos wasn't: to the row of the same name, or as a row of its own.
async fn add_hackatime_rows(st: &St, user_id: i64, ht: &Ht, win: (f64, f64), only: Option<&[String]>, rows: &mut Vec<Value>) -> Res<Option<Status>> {
    let p = match ht {
        None => return Ok(None),
        Some(Err(why)) => return Ok(Some(*why)),
        Some(Ok(p)) => p,
    };
    let theirs = match hackatime_projects(st, p, win, only).await {
        Ok(r) => r,
        Err(why) => return Ok(Some(why)),
    };
    let timed = timed_names(&theirs);
    let mut unseen = match hackatime::unseen_by_project(st, user_id, p, win, &timed).await? {
        Ok(u) => u,
        Err(why) => return Ok(Some(why)),
    };
    unseen.extend(theirs.iter().filter_map(|r| r["name"].as_str()).filter(|n| !timed.iter().any(|t| t == n)).map(|n| (n.to_string(), Vec::new())));
    for row in rows.iter_mut() {
        row["hackatime_seconds"] = json!(0);
    }
    for (name, iv) in unseen {
        let secs = total_secs(&iv).round() as i64;
        if let Some(row) = rows.iter_mut().find(|r| r["name"] == name.as_str()) {
            row["total_seconds"] = json!(row["total_seconds"].as_i64().unwrap_or(0) + secs);
            row["hackatime_seconds"] = json!(secs);
        } else if let Some(mut row) = theirs.iter().find(|r| r["name"] == name.as_str()).cloned() {
            row["total_seconds"] = json!(secs);
            row["hackatime_seconds"] = json!(secs);
            rows.push(row);
        }
    }
    rows.sort_by_key(|r| std::cmp::Reverse(r["total_seconds"].as_i64().unwrap_or(0)));
    Ok(Some(Status::Ok))
}

fn details_window(p: &P) -> (f64, f64) {
    (lenient(p, &["start", "start_date"], years_ago(1)), lenient(p, &["end", "end_date"], now()))
}

async fn project(
    State(st): State<St>,
    h: HeaderMap,
    ext: Extensions,
    uri: Uri,
    Path((ident, name)): Path<(String, String)>,
    Query(q): Query<HashMap<String, String>>,
) -> Res<Response> {
    let p = P(q);
    let caller = authenticate(&st, &h, &ext, &p).await?;
    let (t, access) = match open_any(&st, &h, &uri, &p, &caller, &ident, "project").await? {
        Opened::Kairos(t, a) => (t, a),
        Opened::Hackatime(r) => return Ok(r),
    };
    if name.trim().is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "whats the name?"));
    }
    let hidden = hidden_for(&st, &t, &access).await?;
    let win = details_window(&p);
    let only = [name];
    let mut rows = project_rows(&st, &t, &hidden, win, Some(only.as_slice())).await?;
    let ht = hackatime_side(&st, &h, &caller, &t).await?;
    add_hackatime_rows(&st, t.user.id, &ht, win, Some(only.as_slice()), &mut rows).await?;
    if access.sees_hidden() {
        add_frames(&st, t.user.id, &mut rows).await?;
    }
    rows.into_iter().next().map(|r| Json(r).into_response()).ok_or_else(|| err(StatusCode::NOT_FOUND, "found nuthin"))
}

async fn projects_details(
    State(st): State<St>,
    h: HeaderMap,
    ext: Extensions,
    uri: Uri,
    Path(ident): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Res<Response> {
    let p = P(q);
    let caller = authenticate(&st, &h, &ext, &p).await?;
    let (t, access) = match open_any(&st, &h, &uri, &p, &caller, &ident, "projects_details").await? {
        Opened::Kairos(t, a) => (t, a),
        Opened::Hackatime(r) => return Ok(r),
    };
    let hidden = hidden_for(&st, &t, &access).await?;
    let names: Vec<String> = p.get("projects").map(csv).unwrap_or_default().into_iter().map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).collect();
    let only = (!names.is_empty()).then_some(names.as_slice());
    let win = details_window(&p);
    let mut rows = project_rows(&st, &t, &hidden, win, only).await?;
    let ht = hackatime_side(&st, &h, &caller, &t).await?;
    let status = add_hackatime_rows(&st, t.user.id, &ht, win, only, &mut rows).await?;
    if access.sees_hidden() {
        add_frames(&st, t.user.id, &mut rows).await?;
    }
    let mut body = json!({ "projects": rows });
    if let Some(status) = status {
        body["kairos"] = json!({ "hackatime": status.as_str() });
    }
    Ok(Json(body).into_response())
}

/// The frames a person shared of each project and the timelapse link to them. Only the owner and programs see these.
async fn add_frames(st: &St, user_id: i64, rows: &mut [Value]) -> Res<()> {
    let counts = timelapse::counts(&st.pool.get().await?, user_id).await?;
    for row in rows.iter_mut() {
        let Some(name) = row["name"].as_str().map(String::from) else { continue };
        if let Some(n) = counts.get(&name) {
            row["frames"] = json!({ "shared": n, "timelapse": timelapse::url(st, user_id, &name) });
        }
    }
    Ok(())
}

const FRAMES_PAGE: i64 = 500;

/// A project's shared frames, oldest first, FRAMES_PAGE at a time: pass `next_after` back as `after` for the next ones.
async fn frames(
    State(st): State<St>,
    h: HeaderMap,
    ext: Extensions,
    Path((ident, name)): Path<(String, String)>,
    Query(q): Query<HashMap<String, String>>,
) -> Res<Response> {
    let p = P(q);
    let caller = authenticate(&st, &h, &ext, &p).await?;
    let (t, access) = open(&st, &caller, &ident, "frames").await?;
    if !access.sees_hidden() {
        return Err(err(StatusCode::FORBIDDEN, "frames are only for the person and their programs"));
    }
    if name.trim().is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "whats the name?"));
    }
    let after = match p.get("after") {
        None => f64::NEG_INFINITY,
        Some(s) => s.trim().parse::<f64>().ok().filter(|t| t.is_finite()).ok_or_else(|| unprocessable("Invalid after".into()))?,
    };
    let c = st.pool.get().await?;
    let project = aliases::canonical_list(&c, t.user.id, &[name]).await?.pop().unwrap_or_default();
    let shown = timelapse::shown(&c, t.user.id, &project, after, FRAMES_PAGE).await?;
    let link = timelapse::url(&st, t.user.id, &project);
    let next = shown.last().filter(|_| shown.len() as i64 >= FRAMES_PAGE).map(|f| f.ts);
    let frames: Vec<Value> = shown
        .iter()
        .map(|f| json!({ "time": iso(f.ts), "app": f.app, "picture": link.as_ref().map(|l| format!("{l}?pic={}", f.picture)) }))
        .collect();
    Ok(Json(json!({ "project": project, "timelapse": link, "frames": frames, "next_after": next })).into_response())
}

async fn heartbeat_spans(
    State(st): State<St>,
    h: HeaderMap,
    ext: Extensions,
    uri: Uri,
    Path(ident): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Res<Response> {
    let p = P(q);
    let caller = authenticate(&st, &h, &ext, &p).await?;
    let (t, access) = match open_any(&st, &h, &uri, &p, &caller, &ident, "heartbeats_spans").await? {
        Opened::Kairos(t, a) => (t, a),
        Opened::Hackatime(r) => return Ok(r),
    };
    // When someone was at work, to the second, is not for strangers, public profile or not.
    if !(access.owner || access.program) {
        return Err(err(StatusCode::FORBIDDEN, "spans are only shown to their owner and to programs"));
    }
    let start = strict(&p, "start_date")?.unwrap_or_else(|| years_ago(10));
    let end = strict(&p, "end_date")?.unwrap_or_else(next_midnight);
    let named = p.get("project").map(|s| vec![s.to_string()]).or_else(|| p.get("filter_by_project").map(csv));
    let projects = canonical_filter(&st, t.user.id, named.clone()).await?;
    let hidden = hidden_for(&st, &t, &access).await?;
    let carved = load_carved_groups(&st, t.user.id, start, end).await?;
    let keep: Vec<bool> = carved.groups.iter().map(|g| counts(g.project.as_deref(), projects.as_deref(), &hidden)).collect();
    let mut iv = carved.merged_intervals(&keep);
    let ht = hackatime_side(&st, &h, &caller, &t).await?;
    let extra = add_unseen(&st, t.user.id, &ht, (start, end), named.as_deref(), &mut iv).await?;
    let mut buf = Vec::with_capacity(iv.len().saturating_mul(64) + 64);
    buf.extend_from_slice(b"{\"spans\":[");
    let mut first = true;
    for (s, e) in iv {
        let d = (e - s).round() as i64;
        if d <= 0 {
            continue;
        }
        if !first {
            buf.push(b',');
        }
        first = false;
        buf.extend_from_slice(b"{\"start_time\":");
        let _ = serde_json::to_writer(&mut buf, &s);
        buf.extend_from_slice(b",\"end_time\":");
        let _ = serde_json::to_writer(&mut buf, &e);
        buf.extend_from_slice(b",\"duration\":");
        let _ = serde_json::to_writer(&mut buf, &d);
        buf.push(b'}');
    }
    buf.push(b']');
    if let Some(split) = split_json(extra) {
        buf.extend_from_slice(b",\"kairos\":");
        let _ = serde_json::to_writer(&mut buf, &split);
    }
    buf.push(b'}');
    Ok(([(header::CONTENT_TYPE, "application/json")], buf).into_response())
}

/// Public to everyone, private profiles included, like Hackatime's.
async fn trust_factor(
    State(st): State<St>,
    h: HeaderMap,
    ext: Extensions,
    uri: Uri,
    Path(ident): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Res<Response> {
    let p = P(q);
    let caller = authenticate(&st, &h, &ext, &p).await?;
    match find(&st, &ident).await? {
        Some(t) => Ok(Json(trust_json(&t.trust)).into_response()),
        None if matches!(caller, Caller::Program(_)) && hackatime::slack_like(&ident) => pass(&st, &h, &uri, &p, &ident).await,
        None => Err(err(StatusCode::NOT_FOUND, "User not found")),
    }
}

async fn board(st: St, h: HeaderMap, ext: Extensions, q: HashMap<String, String>, period: Period) -> Res<Json<Value>> {
    let p = P(q);
    authenticate(&st, &h, &ext, &p).await?;
    let limit = p.get("limit").map_or(1000, to_i).clamp(1, 5000);
    let c = st.pool.get().await?;
    let entries = leaderboard::top(&c, period, limit).await?;
    let today = Utc::now().date_naive();
    let (name, range) = match period {
        Period::Today => ("daily", "Today".to_string()),
        Period::Week => {
            let from = today.checked_sub_days(chrono::Days::new(6)).unwrap_or(today);
            ("last_7_days", format!("{} - {}", from.format("%b %-d"), today.format("%b %-d, %Y")))
        }
    };
    let rows: Vec<Value> = entries
        .iter()
        .map(|e| {
            json!({
                "rank": e.rank,
                "user": {
                    "id": e.user_id,
                    "username": e.display_name.as_deref().unwrap_or(&e.username),
                    "handle": e.username,
                    "avatar_url": e.avatar_url,
                },
                "total_seconds": e.seconds.round() as i64,
            })
        })
        .collect();
    Ok(Json(json!({
        "period": name,
        "start_date": today.format("%Y-%m-%d").to_string(),
        "date_range": range,
        "generated_at": iso(now()),
        "entries": rows,
    })))
}

async fn daily_board(State(st): State<St>, h: HeaderMap, ext: Extensions, Query(q): Query<HashMap<String, String>>) -> Res<Json<Value>> {
    board(st, h, ext, q, Period::Today).await
}

async fn weekly_board(State(st): State<St>, h: HeaderMap, ext: Extensions, Query(q): Query<HashMap<String, String>>) -> Res<Json<Value>> {
    board(st, h, ext, q, Period::Week).await
}

async fn lookup(st: &St, h: &HeaderMap, ext: &Extensions, q: HashMap<String, String>, column: &str, endpoint: &str, value: &str) -> Res<Response> {
    let caller = authenticate(st, h, ext, &P(q)).await?;
    let Caller::Program(key) = caller else {
        return Err(err(StatusCode::UNAUTHORIZED, "Unauthorized"));
    };
    let sql = if column == "email" {
        "SELECT id FROM users WHERE lower(email) = lower($1) ORDER BY id LIMIT 1"
    } else {
        "SELECT id FROM users WHERE slack_id = $1 ORDER BY id LIMIT 1"
    };
    let field = if column == "email" { "email" } else { "slack_uid" };
    let found = st.pool.get().await?.query_opt(sql, &[&value]).await?;
    let Some(r) = found else {
        let mut body = json!({ "error": "User not found" });
        body[field] = json!(value);
        return Ok((StatusCode::NOT_FOUND, Json(body)).into_response());
    };
    let id: i64 = r.get(0);
    programs::audit_read(st, &key, id, endpoint).await?;
    let mut body = json!({ "user_id": id });
    body[field] = json!(value);
    Ok(Json(body).into_response())
}

async fn lookup_slack_uid(
    State(st): State<St>,
    h: HeaderMap,
    ext: Extensions,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Res<Response> {
    lookup(&st, &h, &ext, q, "slack_id", "lookup_slack_uid", &id).await
}

async fn lookup_email(
    State(st): State<St>,
    h: HeaderMap,
    ext: Extensions,
    Path(email): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Res<Response> {
    lookup(&st, &h, &ext, q, "email", "lookup_email", &email).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_parse_like_rails_in_utc() {
        assert_eq!(parse_time("2026-06-01"), Some(1_780_272_000.0));
        assert_eq!(parse_time("2026-06-01T00:00:00Z"), Some(1_780_272_000.0));
        assert_eq!(parse_time("2026-06-01 00:00:00"), Some(1_780_272_000.0));
        assert_eq!(parse_time("2026-06-01T02:00:00+02:00"), Some(1_780_272_000.0));
        assert_eq!(parse_time("2026-06-01T00:00:00.5Z"), Some(1_780_272_000.5));
        assert_eq!(parse_time("2026-06-01T00:00"), Some(1_780_272_000.0));
        assert_eq!(parse_time("yesterday"), None);
        assert_eq!(parse_time("2026-13-01"), None);
    }

    #[test]
    fn durations_read_like_hackatime() {
        assert_eq!(detailed(0), "");
        assert_eq!(detailed(3600), "1h");
        assert_eq!(detailed(18_610), "5h 10m 10s");
        assert_eq!(simple(0), "0m");
        assert_eq!(simple(14_820), "4h 7m");
        assert_eq!(digital(9000), "02:30:00");
    }

    #[test]
    fn ruby_style_parsing() {
        assert_eq!(to_i("5x"), 5);
        assert_eq!(to_i("abc"), 0);
        assert_eq!(to_i("-3"), -3);
        assert_eq!(csv("a,b,,"), vec!["a", "b"]);
        assert!(csv(",").is_empty());
    }

    #[test]
    fn classes_map_to_categories() {
        for (c, cat) in [("typing", "ai coding"), ("reading", "ai coding"), ("editing", "coding"), ("terminal", "coding"), ("testing", "running tests"), ("making", "designing"), ("bridge", "ai coding"), ("trip", "ai coding"), ("remote", "ai coding")] {
            assert_eq!(category(c), cat);
        }
    }
}
