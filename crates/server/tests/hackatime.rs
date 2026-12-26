mod common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use common::{Resp, TestApp};
use kairos_server::programs;
use serde_json::{json, Value};

const D: f64 = 1_780_272_000.0;
const WINDOW: &str = "start_date=2026-06-01&end_date=2026-06-03";
const SAM: &str = "USAM00001";
const LEE: &str = "ULEE00001";
const MAYA: &str = "UMAYA0001";
const ALEX: &str = "UALEX0001";
const KIM: &str = "UKIM00001";

#[derive(Default)]
struct Fake {
    spans_hits: AtomicUsize,
    me_hits: AtomicUsize,
    down: AtomicBool,
    details_down: AtomicBool,
    project_spans_down: AtomicBool,
    queries: Mutex<Vec<String>>,
}

type Shared = Arc<Fake>;

fn fixtures(slack: &str) -> Vec<(&'static str, f64, f64)> {
    match slack {
        SAM => vec![
            ("game", 0.0, 3600.0),     // the laptop, credited by Kairos
            ("game", 3600.0, 5400.0),  // the laptop while the agent worked and Sam watched
            ("game", 7200.0, 9000.0),  // a school PC with no Kairos
            ("old", 10800.0, 11400.0), // an old project, school PC
            ("opened", 12000.0, 12000.0), // one heartbeat there, no time
            ("game", 20000.0, 21000.0), // the laptop while Kairos was paused
            ("kairos - sam/game", 120.0, 3600.0), // Kairos's own copy of the laptop's hour
        ],
        LEE => vec![("site", 30000.0, 30600.0)],
        ALEX => vec![
            ("app", 0.0, 1800.0),    // the laptop while an agent ran
            ("app", 3600.0, 3840.0), // the agent's "ai coding" heartbeats Kairos relayed
            ("app", 5000.0, 5120.0), // one that reached the server an hour late
            ("app", 7200.0, 7800.0), // a school PC with no Kairos
        ],
        KIM => vec![("kairos - kim/app", 120.0, 720.0)], // Kairos's own beats, and the two minutes Hackatime runs on past the last
        _ => vec![],
    }
}

fn token_owner(h: &HeaderMap) -> Option<&'static str> {
    match h.get(header::AUTHORIZATION)?.to_str().ok()? {
        "Bearer tok-sam" => Some(SAM),
        "Bearer tok-lee" => Some(LEE),
        _ => None,
    }
}

fn iso(s: &str) -> f64 {
    chrono::DateTime::parse_from_rfc3339(s).unwrap().timestamp() as f64
}

fn gate(f: &Fake, h: &HeaderMap, slack: &str, q: &HashMap<String, String>) -> Option<Response> {
    let mut pairs: Vec<String> = q.iter().map(|(k, v)| format!("{k}={v}")).collect();
    pairs.sort();
    f.queries.lock().unwrap().push(format!("{slack}?{}", pairs.join("&")));
    if f.down.load(Ordering::SeqCst) {
        return Some(StatusCode::SERVICE_UNAVAILABLE.into_response());
    }
    if ![SAM, LEE, MAYA, ALEX, KIM].contains(&slack) {
        return Some((StatusCode::NOT_FOUND, Json(json!({ "error": "User not found" }))).into_response());
    }
    if slack == LEE && token_owner(h) != Some(LEE) {
        return Some((StatusCode::FORBIDDEN, Json(json!({ "error": "user has disabled public stats" }))).into_response());
    }
    None
}

async fn me(State(f): State<Shared>, h: HeaderMap) -> Response {
    f.me_hits.fetch_add(1, Ordering::SeqCst);
    if f.down.load(Ordering::SeqCst) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    match token_owner(&h) {
        Some(slack) => Json(json!({ "id": 7, "emails": ["kid@example.com"], "slack_id": slack })).into_response(),
        None => (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" }))).into_response(),
    }
}

async fn spans(State(f): State<Shared>, h: HeaderMap, Path(slack): Path<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    f.spans_hits.fetch_add(1, Ordering::SeqCst);
    if let Some(r) = gate(&f, &h, &slack, &q) {
        return r;
    }
    let (lo, hi) = (iso(&q["start_date"]), iso(&q["end_date"]));
    let only: Option<Vec<String>> = q.get("filter_by_project").map(|s| s.split(',').map(String::from).collect());
    if only.is_some() && f.project_spans_down.load(Ordering::SeqCst) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let list: Vec<Value> = fixtures(&slack)
        .into_iter()
        .filter(|(p, ..)| only.as_ref().is_none_or(|o| o.iter().any(|x| x == p)))
        .map(|(_, s, e)| (D + s, D + e))
        .filter(|(s, e)| *e > lo && *s < hi)
        .map(|(s, e)| json!({ "start_time": s, "end_time": e, "duration": (e - s) as i64 }))
        .collect();
    Json(json!({ "spans": list })).into_response()
}

async fn projects(State(f): State<Shared>, h: HeaderMap, Path(slack): Path<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    if let Some(r) = gate(&f, &h, &slack, &q) {
        return r;
    }
    let mut names: Vec<&str> = fixtures(&slack).into_iter().map(|(p, ..)| p).collect();
    names.sort();
    names.dedup();
    Json(json!({ "projects": names })).into_response()
}

async fn details(State(f): State<Shared>, h: HeaderMap, Path(slack): Path<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    if let Some(r) = gate(&f, &h, &slack, &q) {
        return r;
    }
    if f.details_down.load(Ordering::SeqCst) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let only: Option<Vec<String>> = q.get("projects").map(|s| s.split(',').map(String::from).collect());
    let mut totals: HashMap<&str, f64> = HashMap::new();
    for (p, s, e) in fixtures(&slack) {
        *totals.entry(p).or_default() += e - s;
    }
    let rows: Vec<Value> = totals
        .into_iter()
        .filter(|(p, _)| only.as_ref().is_none_or(|o| o.iter().any(|x| x == p)))
        .map(|(p, secs)| json!({ "name": p, "total_seconds": secs as i64, "languages": ["Rust"], "repo_url": null, "total_heartbeats": 9, "archived": false }))
        .collect();
    Json(json!({ "projects": rows })).into_response()
}

async fn stats(State(f): State<Shared>, h: HeaderMap, Path(slack): Path<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    if let Some(r) = gate(&f, &h, &slack, &q) {
        return r;
    }
    Json(json!({ "data": { "username": "maya", "total_seconds": 4242 } })).into_response()
}

async fn trust(State(f): State<Shared>, h: HeaderMap, Path(slack): Path<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    if let Some(r) = gate(&f, &h, &slack, &q) {
        return r;
    }
    Json(json!({ "trust_level": "green", "trust_value": 2 })).into_response()
}

async fn fake_hackatime() -> (Shared, String) {
    let f: Shared = Arc::default();
    let app = Router::new()
        .route("/api/v1/authenticated/me", get(me))
        .route("/api/v1/users/{slack}/heartbeats/spans", get(spans))
        .route("/api/v1/users/{slack}/projects", get(projects))
        .route("/api/v1/users/{slack}/projects/details", get(details))
        .route("/api/v1/users/{slack}/stats", get(stats))
        .route("/api/v1/users/{slack}/trust_factor", get(trust))
        .with_state(f.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (f, url)
}

async fn setup() -> (TestApp, Shared, String) {
    let (fake, url) = fake_hackatime().await;
    let app = TestApp::with(&[("KAIROS_HACKATIME_URL", url.as_str())]).await;
    programs::create(&app.st.pool, None, "terra", "Terra", "test").await.unwrap();
    let key = programs::new_key(&app.st.pool, None, "terra", Some("site"), "test").await.unwrap().0;
    (app, fake, key)
}

async fn user(app: &TestApp, name: &str, slack: Option<&str>) -> (i64, i64) {
    let c = app.st.pool.get().await.unwrap();
    let uid: i64 = c
        .query_one("INSERT INTO users (hca_sub, username, slack_id, is_public) VALUES ($1, $1, $2, true) RETURNING id", &[&name, &slack])
        .await
        .unwrap()
        .get(0);
    let dev: i64 = c
        .query_one("INSERT INTO devices (user_id, token_hash, name, os) VALUES ($1, $2, 'laptop', 'linux') RETURNING id", &[&uid, &format!("{uid}-laptop")])
        .await
        .unwrap()
        .get(0);
    (uid, dev)
}

async fn span(app: &TestApp, uid: i64, dev: i64, start: f64, secs: f64, project: &str) {
    let c = app.st.pool.get().await.unwrap();
    c.execute(
        "INSERT INTO spans (device_id, user_id, start_ts, end_ts, project, class, rule) VALUES ($1, $2, $3, $4, $5, 'editing', 'credit_v5')",
        &[&dev, &uid, &(D + start), &(D + start + secs), &project],
    )
    .await
    .unwrap();
}

async fn event(app: &TestApp, dev: i64, seq: i64, at: f64, kind: &str, body: Value) {
    let c = app.st.pool.get().await.unwrap();
    c.execute("INSERT INTO events (device_id, seq, ts, kind, body) VALUES ($1, $2, $3, $4, $5)", &[&dev, &seq, &(D + at), &kind, &body]).await.unwrap();
}

/// Sam: Kairos on the laptop (an hour of editing, then 30 minutes watching the agent, then a pause a shorter one took
/// over from), Hackatime also on a school PC.
async fn sam(app: &TestApp) -> i64 {
    let (uid, dev) = user(app, "sam", Some(SAM)).await;
    span(app, uid, dev, 0.0, 3600.0, "sam/game").await;
    let c = app.st.pool.get().await.unwrap();
    c.execute(
        "INSERT INTO heartbeats (user_id, time, entity_hash, project, editor) VALUES ($1, $2, 'e', 'sam/game', 'vscode')",
        &[&uid, &(D + 100.0)],
    )
    .await
    .unwrap();
    let mut seq = 1;
    let mut at = 3660.0;
    while at <= 5400.0 {
        event(app, dev, seq, at, "present", json!({})).await;
        seq += 1;
        at += 60.0;
    }
    // The resume written with the shorter pause has its time, so only seq says which came first.
    event(app, dev, seq, 19800.0, "pause", json!({ "until": D + 23000.0 })).await;
    event(app, dev, seq + 2, 19900.0, "pause", json!({ "until": D + 21500.0 })).await;
    event(app, dev, seq + 1, 19900.0, "resume", json!({})).await;
    uid
}

async fn read(app: &TestApp, path: &str, key: Option<&str>, hackatime_token: Option<&str>) -> Resp {
    let mut b = Request::builder().method(Method::GET).uri(path);
    if let Some(k) = key {
        b = b.header(header::AUTHORIZATION, format!("Bearer {k}"));
    }
    if let Some(t) = hackatime_token {
        b = b.header("Hackatime-Token", t);
    }
    app.send(b.body(Body::empty()).unwrap()).await
}

async fn total(app: &TestApp, query: &str, key: Option<&str>, hackatime_token: Option<&str>) -> Value {
    let r = read(app, &format!("/api/v1/users/{SAM}/stats?{WINDOW}&total_seconds=true{query}"), key, hackatime_token).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    r.json()
}

#[tokio::test]
async fn people_without_kairos_get_hackatimes_answer() {
    let (app, fake, key) = setup().await;
    let r = read(&app, &format!("/api/v1/users/{MAYA}/stats?{WINDOW}&api_key={key}"), None, None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.json()["data"]["total_seconds"], 4242);
    let seen = fake.queries.lock().unwrap().clone();
    assert!(seen.iter().all(|q| !q.contains("api_key")), "the program key never goes to Hackatime: {seen:?}");

    let r = read(&app, &format!("/api/v1/users/{MAYA}/trust_factor"), Some(&key), None).await;
    assert_eq!(r.json(), json!({ "trust_level": "green", "trust_value": 2 }));
    let r = read(&app, "/api/v1/users/UNOBODY01/stats", Some(&key), None).await;
    assert_eq!((r.status, r.json()), (StatusCode::NOT_FOUND, json!({ "error": "User not found" })));

    // Only programs go through, and only by Slack id.
    let r = read(&app, &format!("/api/v1/users/{MAYA}/stats"), None, None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let before = fake.queries.lock().unwrap().len();
    let r = read(&app, "/api/v1/users/maya/stats", Some(&key), None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(fake.queries.lock().unwrap().len(), before);
    app.finish().await;
}

#[tokio::test]
async fn programs_get_hackatime_time_from_where_kairos_was_not() {
    let (app, fake, key) = setup().await;
    let uid = sam(&app).await;

    // The school PC (30m) and the old project (10m) are added. The laptop's hour is Kairos's, and the agent
    // watching and the paused stretch Hackatime counted stay out.
    let all = total(&app, "", Some(&key), None).await;
    assert_eq!(all, json!({ "total_seconds": 3600 + 1800 + 600, "kairos": { "hackatime_seconds": 2400, "hackatime": "ok" } }));
    let both = total(&app, "&filter_by_project=sam/game,game", Some(&key), None).await;
    assert_eq!(both["total_seconds"], 3600 + 1800);
    let theirs = total(&app, "&filter_by_project=game", Some(&key), None).await;
    assert_eq!(theirs["total_seconds"], 1800);

    // Everyone else still reads Kairos alone.
    assert_eq!(total(&app, "", None, None).await, json!({ "total_seconds": 3600 }));
    let editor_key = kairos_server::accounts::new_editor_key(&app.st, uid).await.unwrap();
    assert_eq!(total(&app, "", Some(&editor_key), None).await, json!({ "total_seconds": 3600 }));

    let r = read(&app, &format!("/api/v1/users/{SAM}/stats?{WINDOW}&features=projects"), Some(&key), None).await;
    let data = &r.json()["data"];
    assert_eq!(data["total_seconds"], 6000);
    assert_eq!((data["kairos"]["hackatime_seconds"].clone(), data["kairos"]["hackatime"].clone()), (json!(2400), json!("ok")));
    assert!(data["kairos"].get("hackatime_projects").is_none());
    let rows: HashMap<String, i64> =
        data["projects"].as_array().unwrap().iter().map(|p| (p["name"].as_str().unwrap().to_string(), p["total_seconds"].as_i64().unwrap())).collect();
    assert_eq!(rows, HashMap::from([("sam/game".to_string(), 3600), ("game".to_string(), 1800), ("old".to_string(), 600)]));
    let asked_for_opened = || fake.queries.lock().unwrap().iter().any(|q| q.contains("filter_by_project=opened"));
    assert!(!asked_for_opened(), "a project with no time has no spans to read");

    let r = read(&app, &format!("/api/v1/users/{SAM}/projects?since=2026-06-01&until=2026-06-03"), Some(&key), None).await;
    assert_eq!(r.json(), json!({ "projects": ["game", "old", "opened", "sam/game"], "kairos": { "hackatime": "ok" } }));

    let r = read(&app, &format!("/api/v1/users/{SAM}/projects/details?{WINDOW}"), Some(&key), None).await;
    let body = r.json();
    let rows: Vec<(String, i64, i64)> = body["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["name"].as_str().unwrap().to_string(), p["total_seconds"].as_i64().unwrap(), p["hackatime_seconds"].as_i64().unwrap()))
        .collect();
    assert_eq!(rows, vec![("sam/game".into(), 3600, 0), ("game".into(), 1800, 1800), ("old".into(), 600, 600), ("opened".into(), 0, 0)]);
    assert!(!asked_for_opened());
    assert_eq!(body["kairos"]["hackatime"], "ok");

    let r = read(&app, &format!("/api/v1/users/{SAM}/project/old?{WINDOW}"), Some(&key), None).await;
    assert_eq!((r.json()["total_seconds"].clone(), r.json()["languages"].clone()), (json!(600), json!(["Rust"])));
    let r = read(&app, &format!("/api/v1/users/{SAM}/project/nothing?{WINDOW}"), Some(&key), None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    let r = read(&app, &format!("/api/v1/users/{SAM}/heartbeats/spans?{WINDOW}&filter_by_project=sam/game,game"), Some(&key), None).await;
    let spans: Vec<(f64, f64)> = r.json()["spans"].as_array().unwrap().iter().map(|s| (s["start_time"].as_f64().unwrap() - D, s["end_time"].as_f64().unwrap() - D)).collect();
    assert_eq!(spans, vec![(0.0, 3600.0), (7200.0, 9000.0)]);
    app.finish().await;
}

#[tokio::test]
async fn agent_time_brings_no_hackatime_time() {
    let (app, _fake, key) = setup().await;
    let (uid, dev) = user(&app, "alex", Some(ALEX)).await;
    app.st.pool.get().await.unwrap().execute(
        "INSERT INTO agent_spans (device_id, user_id, start_ts, end_ts, project) VALUES ($1, $2, $3, $4, 'alex/app')",
        &[&dev, &uid, &D, &(D + 1800.0)],
    )
    .await
    .unwrap();
    event(&app, dev, 1, 3605.0, "ai_heartbeat", json!({ "at": D + 3600.0, "sent": true })).await;
    event(&app, dev, 2, 3725.0, "ai_heartbeat", json!({ "at": D + 3720.0 })).await;
    event(&app, dev, 3, 8600.0, "ai_heartbeat", json!({ "at": D + 5000.0, "sent": true })).await;

    // Only the school PC's 10 minutes are added.
    let r = read(&app, &format!("/api/v1/users/{ALEX}/stats?{WINDOW}&total_seconds=true"), Some(&key), None).await;
    assert_eq!(r.json(), json!({ "total_seconds": 600, "kairos": { "hackatime_seconds": 600, "hackatime": "ok" } }));
    let r = read(&app, &format!("/api/v1/users/{ALEX}/stats?{WINDOW}&features=projects"), Some(&key), None).await;
    let rows: HashMap<String, i64> =
        r.json()["data"]["projects"].as_array().unwrap().iter().map(|p| (p["name"].as_str().unwrap().to_string(), p["total_seconds"].as_i64().unwrap())).collect();
    assert_eq!(rows, HashMap::from([("app".to_string(), 600)]));
    let r = read(&app, &format!("/api/v1/users/{ALEX}/projects/details?{WINDOW}"), Some(&key), None).await;
    let p = &r.json()["projects"][0];
    assert_eq!((p["name"].clone(), p["total_seconds"].clone(), p["hackatime_seconds"].clone()), (json!("app"), json!(600), json!(600)));
    app.finish().await;
}

#[tokio::test]
async fn an_ai_heartbeat_without_a_numeric_time_is_skipped() {
    let app = TestApp::new().await;
    let (uid, dev) = user(&app, "pat", None).await;
    event(&app, dev, 1, 100.0, "ai_heartbeat", json!({ "at": "soon" })).await;
    event(&app, dev, 2, 110.0, "ai_heartbeat", json!({ "at": null })).await;
    event(&app, dev, 3, 120.0, "ai_heartbeat", json!({})).await;
    event(&app, dev, 4, 130.0, "ai_heartbeat", json!({ "at": D + 125.0 })).await;
    let seen = kairos_server::hackatime::seen_by_kairos(&app.st, uid, (D, D + 600.0)).await.unwrap();
    assert_eq!(seen, vec![(D + 125.0, D + 245.0)]);
    app.finish().await;
}

#[tokio::test]
async fn time_kairos_sent_to_hackatime_is_not_added_back() {
    let (app, _fake, key) = setup().await;
    let (uid, dev) = user(&app, "kim", Some(KIM)).await;
    span(&app, uid, dev, 0.0, 600.0, "kim/app").await;
    let beats: Vec<i64> = (2..=10).map(|m| D as i64 + m * 60).collect();
    app.st
        .pool
        .get()
        .await
        .unwrap()
        .execute("INSERT INTO hackatime_beats (user_id, project, ts) SELECT $1, 'kim/app', unnest($2::bigint[])", &[&uid, &beats])
        .await
        .unwrap();
    let r = read(&app, &format!("/api/v1/users/{KIM}/stats?{WINDOW}&total_seconds=true"), Some(&key), None).await;
    assert_eq!(r.json(), json!({ "total_seconds": 600, "kairos": { "hackatime_seconds": 0, "hackatime": "ok" } }));
    app.finish().await;
}

#[tokio::test]
async fn hackatime_tokens_must_belong_to_the_person() {
    let (app, _fake, key) = setup().await;
    let (uid, dev) = user(&app, "lee", Some(LEE)).await;
    span(&app, uid, dev, 40000.0, 1200.0, "lee/site").await;
    let lee = |token: Option<&'static str>| {
        let (app, key) = (&app, key.clone());
        async move { read(app, &format!("/api/v1/users/{LEE}/stats?{WINDOW}&total_seconds=true"), Some(&key), token).await }
    };

    let r = lee(None).await;
    assert_eq!(r.json(), json!({ "total_seconds": 1200, "kairos": { "hackatime_seconds": 0, "hackatime": "private" } }));
    let r = lee(Some("tok-lee")).await;
    assert_eq!(r.json(), json!({ "total_seconds": 1800, "kairos": { "hackatime_seconds": 600, "hackatime": "ok" } }));
    let r = lee(Some("tok-sam")).await;
    assert_eq!((r.status, r.json()), (StatusCode::FORBIDDEN, json!({ "error": "the Hackatime token belongs to someone else" })));
    let r = lee(Some("tok-bad")).await;
    assert_eq!((r.status, r.json()), (StatusCode::UNAUTHORIZED, json!({ "error": "Hackatime refused the token" })));
    let r = lee(Some("two words")).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    // For someone without Kairos the token is checked the same way before it goes to Hackatime.
    let r = read(&app, &format!("/api/v1/users/{MAYA}/stats"), Some(&key), Some("tok-lee")).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    app.finish().await;
}

#[tokio::test]
async fn reads_are_cached_and_survive_hackatime_being_down() {
    let (app, fake, key) = setup().await;
    sam(&app).await;
    total(&app, "", Some(&key), Some("tok-sam")).await;
    let (spans_hits, me_hits) = (fake.spans_hits.load(Ordering::SeqCst), fake.me_hits.load(Ordering::SeqCst));
    total(&app, "", Some(&key), Some("tok-sam")).await;
    assert_eq!((fake.spans_hits.load(Ordering::SeqCst), fake.me_hits.load(Ordering::SeqCst)), (spans_hits, me_hits));

    fake.down.store(true, Ordering::SeqCst);
    let r = total(&app, "&start_date=2026-06-02", Some(&key), None).await;
    assert_eq!(r, json!({ "total_seconds": 0, "kairos": { "hackatime_seconds": 0, "hackatime": "unreachable" } }));
    let r = read(&app, &format!("/api/v1/users/{MAYA}/projects"), Some(&key), None).await;
    assert_eq!((r.status, r.json()), (StatusCode::BAD_GATEWAY, json!({ "error": "couldn't reach Hackatime" })));
    app.finish().await;
}

#[tokio::test]
async fn category_filters_and_missing_slack_ids_leave_hackatime_out() {
    let (app, _fake, key) = setup().await;
    sam(&app).await;
    let r = total(&app, "&no_ai_coding=true", Some(&key), None).await;
    assert_eq!(r, json!({ "total_seconds": 3600, "kairos": { "hackatime_seconds": 0, "hackatime": "category_filter" } }));
    let r = total(&app, "&filter_by_category=coding", Some(&key), None).await;
    assert_eq!(r["kairos"]["hackatime"], "category_filter");

    let (uid, dev) = user(&app, "nobody", None).await;
    span(&app, uid, dev, 0.0, 600.0, "n/p").await;
    let r = read(&app, &format!("/api/v1/users/{uid}/stats?{WINDOW}&total_seconds=true"), Some(&key), None).await;
    assert_eq!(r.json(), json!({ "total_seconds": 600, "kairos": { "hackatime_seconds": 0, "hackatime": "no_slack_id" } }));
    app.finish().await;
}

#[tokio::test]
async fn stats_says_when_a_projects_hackatime_part_failed() {
    let (app, fake, key) = setup().await;
    sam(&app).await;

    fake.details_down.store(true, Ordering::SeqCst);
    let r = read(&app, &format!("/api/v1/users/{SAM}/stats?{WINDOW}&features=projects"), Some(&key), None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let data = &r.json()["data"];
    assert_eq!(data["total_seconds"], 6000);
    assert_eq!(data["kairos"]["hackatime"], "ok");
    assert_eq!(data["kairos"]["hackatime_seconds"], 2400);
    assert_eq!(data["kairos"]["hackatime_projects"], "unreachable");

    fake.details_down.store(false, Ordering::SeqCst);
    fake.project_spans_down.store(true, Ordering::SeqCst);
    let r = read(&app, &format!("/api/v1/users/{SAM}/stats?{WINDOW}&features=projects"), Some(&key), None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let data = &r.json()["data"];
    assert_eq!(data["total_seconds"], 6000);
    assert_eq!(data["kairos"]["hackatime"], "ok");
    assert_eq!(data["kairos"]["hackatime_projects"], "unreachable");
    app.finish().await;
}
