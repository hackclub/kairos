mod common;

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use common::{query_of, Browser, Resp, TestApp};
use kairos_server::auth::oidc;
use kairos_server::hackatime_sync as sync;
use serde_json::{json, Value};

const D: f64 = 1_780_272_000.0;
// Time up to D + 12,800 has settled.
const NOW: f64 = D + 12_800.0 + sync::SETTLE as f64;
const CLIENT: &str = "__wEuIJz4ypHc2GlwtLJwuKHovRtIH3q4l89P-QXx5U";
const ACCESS: &str = "tok-access-9f3a";
const API_KEY: &str = "key-api-77c1";
const SERVER_KEY: &str = "a server key that is long enough to use here";

#[derive(Default)]
struct Fake {
    codes: Mutex<HashMap<String, String>>,
    token_forms: Mutex<Vec<HashMap<String, String>>>,
    beats: Mutex<Vec<Value>>,
    bulk_calls: AtomicUsize,
    key_calls: AtomicUsize,
    project_calls: AtomicUsize,
    /// 0 answers normally. 1 turns the first beat of each batch down. Anything else is sent back as the status.
    bulk: AtomicU16,
    revoked: AtomicU16,
    /// Whose Hackatime account signs in, "U0TEST" (the browser's own) when empty.
    slack: Mutex<String>,
    me_down: AtomicU16,
    reported: Mutex<Vec<(String, f64)>>,
}

type Shared = Arc<Fake>;

fn bearer(h: &HeaderMap) -> String {
    h.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")).unwrap_or("").to_string()
}

async fn token(State(f): State<Shared>, Form(form): Form<HashMap<String, String>>) -> Response {
    f.token_forms.lock().unwrap().push(form.clone());
    let get = |k: &str| form.get(k).map(String::as_str).unwrap_or("");
    let challenge = f.codes.lock().unwrap().get(get("code")).cloned();
    let ok = get("grant_type") == "authorization_code"
        && get("client_id") == CLIENT
        && !form.contains_key("client_secret")
        && get("redirect_uri").ends_with("/settings/hackatime/callback")
        && challenge.is_some_and(|c| c == oidc::challenge(get("code_verifier")));
    if !ok {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid_grant" }))).into_response();
    }
    Json(json!({ "access_token": ACCESS, "token_type": "Bearer", "scope": "profile read", "created_at": 1 })).into_response()
}

async fn me(State(f): State<Shared>, h: HeaderMap) -> Response {
    if bearer(&h) != ACCESS {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if f.me_down.load(Ordering::SeqCst) != 0 {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let slack = f.slack.lock().unwrap().clone();
    let slack = if slack.is_empty() { "U0TEST".to_string() } else { slack };
    Json(json!({ "id": 4242, "emails": ["kid@example.com"], "slack_id": slack })).into_response()
}

async fn api_keys(State(f): State<Shared>, h: HeaderMap) -> Response {
    f.key_calls.fetch_add(1, Ordering::SeqCst);
    if bearer(&h) != ACCESS || f.revoked.load(Ordering::SeqCst) != 0 {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({ "token": API_KEY })).into_response()
}

async fn projects(State(f): State<Shared>, h: HeaderMap) -> Response {
    f.project_calls.fetch_add(1, Ordering::SeqCst);
    if bearer(&h) != ACCESS {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let list: Vec<Value> = f.reported.lock().unwrap().iter().map(|(n, s)| json!({ "name": n, "total_seconds": s, "archived": false })).collect();
    Json(json!({ "projects": list })).into_response()
}

async fn bulk(State(f): State<Shared>, h: HeaderMap, Json(body): Json<Value>) -> Response {
    f.bulk_calls.fetch_add(1, Ordering::SeqCst);
    if bearer(&h) != API_KEY {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mode = f.bulk.load(Ordering::SeqCst);
    if mode > 1 {
        return StatusCode::from_u16(mode).unwrap().into_response();
    }
    let list = body["heartbeats"].as_array().expect("heartbeats is a list").clone();
    assert!(!list.is_empty() && list.len() <= 100, "a batch is 1 to 100 beats, got {}", list.len());
    let responses: Vec<Value> = list.iter().enumerate().map(|(i, hb)| json!([hb, if mode == 1 && i == 0 { 422 } else { 201 }])).collect();
    f.beats.lock().unwrap().extend(list);
    (StatusCode::CREATED, Json(json!({ "responses": responses }))).into_response()
}

async fn fake() -> (Shared, String) {
    let f: Shared = Arc::default();
    let app = Router::new()
        .route("/oauth/token", post(token))
        .route("/api/v1/authenticated/me", get(me))
        .route("/api/v1/authenticated/api_keys", get(api_keys))
        .route("/api/v1/authenticated/projects", get(projects))
        .route("/api/hackatime/v1/users/current/heartbeats.bulk", post(bulk))
        .with_state(f.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (f, url)
}

async fn setup() -> (TestApp, Shared) {
    let (f, url) = fake().await;
    let app = TestApp::with(&[("KAIROS_HACKATIME_URL", url.as_str()), ("KAIROS_SERVER_KEY", SERVER_KEY)]).await;
    (app, f)
}

struct Me {
    uid: i64,
    dev: i64,
}

async fn signed_in(app: &TestApp) -> (Browser<'_>, Me) {
    let mut b = app.browser();
    b.sign_in("Sam Lee", "sam@example.com").await;
    let c = app.st.pool.get().await.unwrap();
    let uid: i64 = c.query_one("SELECT id FROM users", &[]).await.unwrap().get(0);
    c.execute("UPDATE users SET role = 'admin' WHERE id = $1", &[&uid]).await.unwrap();
    let dev: i64 = c
        .query_one("INSERT INTO devices (user_id, token_hash, name, os) VALUES ($1, 'tok-laptop', 'laptop', 'linux') RETURNING id", &[&uid])
        .await
        .unwrap()
        .get(0);
    (b, Me { uid, dev })
}

async fn username(app: &TestApp, uid: i64) -> String {
    app.st.pool.get().await.unwrap().query_one("SELECT username FROM users WHERE id = $1", &[&uid]).await.unwrap().get(0)
}

async fn project(app: &TestApp, uid: i64, id: &str) {
    app.st
        .pool
        .get()
        .await
        .unwrap()
        .execute("INSERT INTO projects (user_id, id, first_seen, last_seen) VALUES ($1, $2, $3, $3) ON CONFLICT DO NOTHING", &[&uid, &id, &D])
        .await
        .unwrap();
}

async fn span(app: &TestApp, m: &Me, class: &str, project: &str, start: f64, end: f64) {
    let c = app.st.pool.get().await.unwrap();
    c.execute(
        "INSERT INTO spans (device_id, user_id, start_ts, end_ts, project, class, rule) VALUES ($1, $2, $3, $4, $5, $6, 'credit_v5')",
        &[&m.dev, &m.uid, &(D + start), &(D + end), &project, &class],
    )
    .await
    .unwrap();
}

async fn link(app: &TestApp, uid: i64) {
    let key = app.st.hackatime_key.as_ref().unwrap();
    let sealed = sync::seal(key, uid, ACCESS).unwrap();
    app.st
        .pool
        .get()
        .await
        .unwrap()
        .execute("INSERT INTO hackatime_links (user_id, token_enc, hackatime_user_id) VALUES ($1, $2, $3)", &[&uid, &sealed, &(4242 + uid)])
        .await
        .unwrap();
}

async fn turn_on(app: &TestApp, uid: i64, project: &str) {
    app.st
        .pool
        .get()
        .await
        .unwrap()
        .execute(
            "INSERT INTO hackatime_sync (user_id, project, name, enabled, enabled_at) VALUES ($1, $2, $3, TRUE, now() + make_interval(secs => (SELECT count(*) FROM hackatime_sync)::float8))",
            &[&uid, &project, &sync::name_for(project)],
        )
        .await
        .unwrap();
}

async fn toggle(b: &mut Browser<'_>, csrf: &str, project: &str, on: &str) -> Resp {
    b.post("/settings/projects/hackatime", &[("csrf", csrf), ("project", project), ("on", on)]).await
}

fn times(f: &Fake) -> Vec<i64> {
    f.beats.lock().unwrap().iter().map(|b| b["time"].as_i64().unwrap()).collect()
}

fn offsets(list: &[i64]) -> Vec<i64> {
    list.iter().map(|t| t - D as i64).collect()
}

async fn sent_seconds(app: &TestApp, uid: i64) -> f64 {
    let c = app.st.pool.get().await.unwrap();
    sync::syncs(&c, uid).await.unwrap().iter().map(|s| s.sent).sum()
}

async fn row_count(app: &TestApp, sql: &str) -> i64 {
    app.st.pool.get().await.unwrap().query_one(sql, &[]).await.unwrap().get(0)
}

fn state_of(location: &str) -> String {
    query_of(location)["state"].clone()
}

#[tokio::test]
async fn connecting_signs_in_to_hackatime_and_seals_the_token() {
    let (app, f) = setup().await;
    let (mut b, me) = signed_in(&app).await;
    assert!(b.get("/settings").await.body.contains("Turn it on from a project's page."));

    let sign_ins = row_count(&app, "SELECT count(*) FROM auth_flows").await;
    let go = b.get("/settings/hackatime/connect").await;
    assert_eq!(go.status, StatusCode::SEE_OTHER, "{}", go.body);
    let url = go.location();
    assert!(url.starts_with(&format!("{}/oauth/authorize?", app.st.config.hackatime_url)), "{url}");
    let q = query_of(&url);
    assert_eq!(q["client_id"], CLIENT);
    assert_eq!(q["redirect_uri"], format!("{}/settings/hackatime/callback", app.url));
    assert_eq!(q["response_type"], "code");
    assert_eq!(q["scope"], "profile read");
    assert_eq!(q["code_challenge_method"], "S256");
    assert!(!q.contains_key("client_secret"));
    let verifier: String = app.st.pool.get().await.unwrap().query_one("SELECT verifier FROM hackatime_flows", &[]).await.unwrap().get(0);
    assert_eq!(q["code_challenge"], oidc::challenge(&verifier));
    assert_eq!(row_count(&app, "SELECT count(*) FROM auth_flows").await, sign_ins, "a Hackatime sign-in never lives where a Kairos sign-in does");
    f.codes.lock().unwrap().insert("code-1".into(), q["code_challenge"].clone());

    let back = b.get(&format!("/settings/hackatime/callback?code=code-1&state={}", q["state"])).await;
    assert_eq!((back.status, back.location().as_str()), (StatusCode::SEE_OTHER, "/settings?done=hackatime_connected#hackatime"), "{}", back.body);
    let forms = f.token_forms.lock().unwrap().clone();
    assert_eq!(forms.len(), 1);
    assert_eq!(forms[0]["code_verifier"], verifier);

    let c = app.st.pool.get().await.unwrap();
    let row = c.query_one("SELECT token_enc, hackatime_user_id, broken_at IS NULL FROM hackatime_links WHERE user_id = $1", &[&me.uid]).await.unwrap();
    let sealed: Vec<u8> = row.get(0);
    assert!(!sealed.windows(ACCESS.len()).any(|w| w == ACCESS.as_bytes()), "the token is not stored as it is");
    assert_eq!(sync::open(app.st.hackatime_key.as_ref().unwrap(), me.uid, &sealed).unwrap(), ACCESS);
    assert_eq!(row.get::<_, Option<i64>>(1), Some(4242));
    assert!(row.get::<_, bool>(2));
    assert_eq!(row_count(&app, "SELECT count(*) FROM hackatime_flows").await, 0);

    let page = b.get("/settings?done=hackatime_connected").await;
    assert!(page.body.contains("Hackatime connected.") && page.body.contains("Connected to Hackatime."), "{}", page.body);

    let again = b.get(&format!("/settings/hackatime/callback?code=code-1&state={}", q["state"])).await;
    assert_eq!(again.status, StatusCode::BAD_REQUEST);
    assert!(again.body.contains("expired"));
    app.finish().await;
}

#[tokio::test]
async fn another_persons_state_an_old_one_and_a_cancelled_one_connect_nothing() {
    let (app, f) = setup().await;
    let (mut ada, _) = signed_in(&app).await;
    let mut other = app.browser();
    other.sign_in("Grace Hopper", "grace@example.com").await;
    app.exec("UPDATE users SET role = 'admin'").await;
    let go = ada.get("/settings/hackatime/connect").await;
    let q = query_of(&go.location());
    f.codes.lock().unwrap().insert("code-1".into(), q["code_challenge"].clone());
    let callback = format!("/settings/hackatime/callback?code=code-1&state={}", q["state"]);

    let stolen = other.get(&callback).await;
    assert_eq!(stolen.status, StatusCode::BAD_REQUEST);
    assert!(stolen.body.contains("expired"));
    assert_eq!(row_count(&app, "SELECT count(*) FROM hackatime_links").await, 0);
    assert_eq!(row_count(&app, "SELECT count(*) FROM hackatime_flows").await, 1, "the owner's flow is still there");
    assert!(f.token_forms.lock().unwrap().is_empty());

    let signed_out = app.browser().get(&callback).await;
    assert_eq!(signed_out.status, StatusCode::SEE_OTHER);
    assert!(signed_out.location().starts_with("/auth/login"));

    app.exec("UPDATE hackatime_flows SET expires_at = now() - interval '1 minute'").await;
    let late = ada.get(&callback).await;
    assert_eq!(late.status, StatusCode::BAD_REQUEST);
    assert!(late.body.contains("expired"));
    assert_eq!(row_count(&app, "SELECT count(*) FROM hackatime_links").await, 0);

    let go = ada.get("/settings/hackatime/connect").await;
    let cancelled = ada.get(&format!("/settings/hackatime/callback?error=access_denied&state={}", state_of(&go.location()))).await;
    assert_eq!(cancelled.status, StatusCode::BAD_REQUEST);
    assert!(cancelled.body.contains("cancelled"));
    assert_eq!(row_count(&app, "SELECT count(*) FROM hackatime_links").await, 0);

    let go = ada.get("/settings/hackatime/connect").await;
    let wrong = ada.get(&format!("/settings/hackatime/callback?code=never-issued&state={}", state_of(&go.location()))).await;
    assert_eq!(wrong.status, StatusCode::BAD_GATEWAY);
    assert_eq!(row_count(&app, "SELECT count(*) FROM hackatime_links").await, 0);
    app.finish().await;
}

#[tokio::test]
async fn only_the_persons_own_hackatime_account_connects() {
    let (app, f) = setup().await;
    let (mut b, me) = signed_in(&app).await;
    let mut connect = async |code: &str| {
        let q = query_of(&b.get("/settings/hackatime/connect").await.location());
        f.codes.lock().unwrap().insert(code.into(), q["code_challenge"].clone());
        b.get(&format!("/settings/hackatime/callback?code={code}&state={}", q["state"])).await
    };

    *f.slack.lock().unwrap() = "U0FRIEND".into();
    let r = connect("friends").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.body.contains("That Hackatime account is on another Slack account."), "{}", r.body);
    f.slack.lock().unwrap().clear();

    f.me_down.store(1, Ordering::SeqCst);
    assert_eq!(connect("no-answer").await.status, StatusCode::BAD_GATEWAY, "whose account it is has to be known");
    f.me_down.store(0, Ordering::SeqCst);

    app.exec("UPDATE users SET slack_id = NULL").await;
    let r = connect("no-slack").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert!(r.body.contains("Join the Hack Club Slack"), "{}", r.body);
    app.exec("UPDATE users SET slack_id = 'U0TEST'").await;

    app.exec("INSERT INTO users (hca_sub, username) VALUES ('second', 'second')").await;
    app.exec("INSERT INTO hackatime_links (user_id, token_enc, hackatime_user_id) SELECT id, 'x', 4242 FROM users WHERE username = 'second'").await;
    assert_eq!(connect("taken").await.status, StatusCode::BAD_REQUEST, "one Hackatime account goes with one Kairos account");
    assert_eq!(row_count(&app, "SELECT count(*) FROM hackatime_links").await, 1);
    app.exec("DELETE FROM hackatime_links").await;

    assert_eq!(connect("own").await.status, StatusCode::SEE_OTHER);
    assert_eq!(row_count(&app, &format!("SELECT count(*) FROM hackatime_links WHERE user_id = {} AND hackatime_user_id = 4242", me.uid)).await, 1);
    app.finish().await;
}

/// Where the page Kairos hands over to sends the person.
fn handoff_to(body: &str) -> String {
    body.split('"').find(|s| s.starts_with("http") && s.contains("/oauth/authorize?")).expect("a link to Hackatime").replace("&#38;", "&").replace("&amp;", "&")
}

#[tokio::test]
async fn sending_a_project_signs_in_to_hackatime_first_when_needed() {
    let (app, f) = setup().await;
    let (mut b, me) = signed_in(&app).await;
    let name = username(&app, me.uid).await;
    project(&app, me.uid, "sam/game").await;
    let page_path = format!("/@{name}/p/sam/game");
    let csrf = b.csrf().await;
    for bad in ["", "nope/never"] {
        let r = toggle(&mut b, &csrf, bad, "1").await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
    }
    assert_eq!(row_count(&app, "SELECT count(*) FROM hackatime_flows").await, 0);

    let r = b.post("/settings/projects/hackatime", &[("csrf", &csrf), ("project", "sam/game"), ("on", "1"), ("next", &format!("{page_path}#hackatime"))]).await;
    assert_eq!(r.status, StatusCode::OK, "a page that moves on to Hackatime, not a redirect: {}", r.body);
    let url = handoff_to(&r.body);
    assert!(url.starts_with(&format!("{}/oauth/authorize?", app.st.config.hackatime_url)), "{url}");
    let q = query_of(&url);
    assert_eq!(row_count(&app, "SELECT count(*) FROM hackatime_sync").await, 0, "nothing is on before the sign-in is done");
    f.codes.lock().unwrap().insert("code-1".into(), q["code_challenge"].clone());
    let back = b.get(&format!("/settings/hackatime/callback?code=code-1&state={}", q["state"])).await;
    assert_eq!((back.status, back.location()), (StatusCode::SEE_OTHER, format!("{page_path}#hackatime")), "{}", back.body);
    let c = app.st.pool.get().await.unwrap();
    let row = c.query_one("SELECT project, name, enabled, enabled_at FROM hackatime_sync", &[]).await.unwrap();
    assert_eq!((row.get::<_, String>(0), row.get::<_, String>(1), row.get::<_, bool>(2)), ("sam/game".into(), "kairos - sam/game".into(), true));
    let at: std::time::SystemTime = row.get(3);
    assert_eq!(row_count(&app, "SELECT count(*) FROM hackatime_links WHERE broken_at IS NULL").await, 1);
    assert!(b.get(&page_path).await.body.contains("Stop sending"));

    let r = b.post("/settings/projects/hackatime", &[("csrf", &csrf), ("project", "sam/game"), ("on", "0"), ("next", &page_path)]).await;
    assert_eq!((r.status, r.location()), (StatusCode::SEE_OTHER, page_path.clone()));
    let page = b.get(&page_path).await;
    assert!(page.body.contains("Stopped. What's already sent stays on Hackatime."), "{}", page.body);
    assert!(page.body.contains("Send to Hackatime"));
    let r = toggle(&mut b, &csrf, "sam/game", "1").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "already signed in, so it just turns on");
    let rows = c.query("SELECT enabled, enabled_at FROM hackatime_sync", &[]).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].get::<_, bool>(0));
    assert_eq!(rows[0].get::<_, std::time::SystemTime>(1), at, "back on keeps the first time and the name");

    app.exec("UPDATE hackatime_links SET broken_at = now()").await;
    assert!(b.get(&page_path).await.body.contains("Hackatime needs you to sign in again."));
    let r = toggle(&mut b, &csrf, "sam/game", "0").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "turning off never needs a sign-in");
    let r = toggle(&mut b, &csrf, "sam/game", "1").await;
    assert_eq!(r.status, StatusCode::OK, "a broken sign-in signs in again first");
    let q = query_of(&handoff_to(&r.body));
    f.codes.lock().unwrap().insert("code-2".into(), q["code_challenge"].clone());
    let back = b.get(&format!("/settings/hackatime/callback?code=code-2&state={}", q["state"])).await;
    assert_eq!(back.status, StatusCode::SEE_OTHER);
    assert_eq!(row_count(&app, "SELECT count(*) FROM hackatime_links WHERE broken_at IS NULL").await, 1);
    assert_eq!(row_count(&app, "SELECT count(*) FROM hackatime_sync WHERE enabled").await, 1);
    app.finish().await;
}

#[tokio::test]
async fn the_project_page_says_how_much_is_on_hackatime_and_what_comes_next() {
    let (app, _f) = setup().await;
    let (mut b, me) = signed_in(&app).await;
    let name = username(&app, me.uid).await;
    project(&app, me.uid, "sam/game").await;
    let page_path = format!("/@{name}/p/sam/game");
    assert!(b.get(&page_path).await.body.contains("Send your focus time on this project to Hackatime as \"kairos - sam/game\"."));
    link(&app, me.uid).await;
    turn_on(&app, me.uid, "sam/game").await;
    span(&app, &me, "editing", "sam/game", 0.0, 1200.0).await;
    assert!(b.get(&page_path).await.body.contains("Sending your past time to Hackatime. This takes a few minutes."));

    sync::run(&app.st, NOW).await.unwrap();
    let page = b.get(&page_path).await.body;
    assert!(page.contains("On Hackatime as \"kairos - sam/game\": 18m."), "1200 s less the first two minutes: {page}");
    assert!(!page.contains("more goes there"));

    // Half an hour of work that ended half an hour ago hasn't settled yet. It comes after earlier beats, so all of it counts.
    let ago = kairos_server::util::now() - D;
    // Never over midnight, where a minute goes to the gap between the days.
    let from = if (ago - 3600.0).rem_euclid(86_400.0) > 84_600.0 { ago - 5400.0 } else { ago - 3600.0 };
    span(&app, &me, "editing", "sam/game", from, from + 1800.0).await;
    let page = b.get(&page_path).await.body;
    let hint = page.split("id=\"hackatime\"").nth(1).unwrap_or(&page);
    assert!(hint.contains("30m more goes there around "), "{hint}");
    app.finish().await;
}

#[tokio::test]
async fn the_hackatime_name_does_not_follow_a_rename() {
    let (app, f) = setup().await;
    let (mut b, me) = signed_in(&app).await;
    let name = username(&app, me.uid).await;
    link(&app, me.uid).await;
    project(&app, me.uid, "sam/game").await;
    span(&app, &me, "editing", "sam/game", 0.0, 600.0).await;
    let csrf = b.csrf().await;
    b.post("/settings/projects/hackatime", &[("csrf", &csrf), ("project", "sam/game"), ("on", "1")]).await;

    app.exec(&format!("INSERT INTO project_aliases (user_id, alias, canonical) VALUES ({}, 'sam/game', 'sam/renamed')", me.uid)).await;
    project(&app, me.uid, "sam/renamed").await;
    let page = b.get(&format!("/@{name}/p/sam/renamed")).await;
    assert!(page.body.contains("Stop sending"), "the renamed project shows the state it had");

    b.post("/settings/projects/hackatime", &[("csrf", &csrf), ("project", "sam/renamed"), ("on", "0")]).await;
    b.post("/settings/projects/hackatime", &[("csrf", &csrf), ("project", "sam/renamed"), ("on", "1")]).await;
    let c = app.st.pool.get().await.unwrap();
    let rows = c.query("SELECT project, name, enabled FROM hackatime_sync", &[]).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].get::<_, String>(0), rows[0].get::<_, String>(1), rows[0].get::<_, bool>(2)), ("sam/game".into(), "kairos - sam/game".into(), true));

    assert!(sync::run(&app.st, NOW).await.unwrap() > 0);
    let beats = f.beats.lock().unwrap().clone();
    assert!(beats.iter().all(|b| b["project"] == "kairos - sam/game"));
    assert!(beats.iter().all(|b| b["entity"] == format!("{}/@{name}/p/sam/renamed", app.url)), "{:?}", beats[0]);
    app.finish().await;
}

#[tokio::test]
async fn the_sender_puts_beats_on_credited_time_only() {
    let (app, f) = setup().await;
    let (_b, me) = signed_in(&app).await;
    let name = username(&app, me.uid).await;
    link(&app, me.uid).await;
    turn_on(&app, me.uid, "sam/game").await;
    span(&app, &me, "editing", "sam/game", 0.0, 3600.0).await;
    span(&app, &me, "reading", "sam/game", 3600.0, 4200.0).await;
    span(&app, &me, "editing", "sam/other", 5000.0, 6000.0).await;
    app.exec(&format!("INSERT INTO agent_spans (device_id, user_id, start_ts, end_ts, project) VALUES ({}, {}, {}, {}, 'sam/game')", me.dev, me.uid, D + 9000.0, D + 11000.0)).await;

    let n = sync::run(&app.st, NOW).await.unwrap();
    let expected: Vec<i64> = (0..=68).map(|i| if i == 68 { 4200 } else { 120 + i * 60 }).collect();
    assert_eq!(n, expected.len());
    assert_eq!(offsets(&times(&f)), expected, "two minutes in, then every minute, ending where the time does; the other project and the agent are left out");
    let first = f.beats.lock().unwrap()[0].clone();
    let mut keys: Vec<&String> = first.as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["category", "entity", "is_write", "project", "time", "type", "user_agent"]);
    assert_eq!(first["project"], "kairos - sam/game");
    assert_eq!(first["entity"], format!("{}/@{name}/p/sam/game", app.url));
    assert_eq!((first["type"].as_str(), first["category"].as_str(), first["is_write"].as_bool()), (Some("app"), Some("kairos"), Some(false)));
    assert_eq!(first["user_agent"], format!("wakatime/kairos (kairos) kairos/{0} kairos/{0}", env!("CARGO_PKG_VERSION")));
    assert_eq!(row_count(&app, "SELECT count(*) FROM hackatime_beats").await, 69);
    assert_eq!(sent_seconds(&app, me.uid).await, 4200.0 - 120.0);
    assert!(f.bulk_calls.load(Ordering::SeqCst) == 1);

    assert_eq!(sync::run(&app.st, NOW).await.unwrap(), 0, "nothing is sent twice");
    assert_eq!(f.bulk_calls.load(Ordering::SeqCst), 1);

    // Newer time has not settled yet, so time only goes as far as the cutoff.
    span(&app, &me, "editing", "sam/game", 12_000.0, 13_000.0).await;
    sync::run(&app.st, NOW).await.unwrap();
    let all = offsets(&times(&f));
    assert_eq!(&all[69..], [12_120, 12_180, 12_240, 12_300, 12_360, 12_420, 12_480, 12_540, 12_600, 12_660, 12_720, 12_780, 12_800]);
    assert_eq!(sync::run(&app.st, NOW).await.unwrap(), 0);
    sync::run(&app.st, NOW + 600.0).await.unwrap();
    let all = offsets(&times(&f));
    assert_eq!(&all[82..], [12_860, 12_920, 12_980, 13_000], "it goes on from the last beat");

    // A span that reached the server late, still inside the window, fills in.
    span(&app, &me, "editing", "sam/game", 8000.0, 8300.0).await;
    sync::run(&app.st, NOW + 600.0).await.unwrap();
    let all = offsets(&times(&f));
    assert_eq!(&all[86..], [8120, 8180, 8240, 8300]);
    assert_eq!(all.iter().collect::<BTreeSet<_>>().len(), all.len(), "no beat time was sent twice");
    let kairos_total = 4200.0 + 300.0 + 1000.0;
    assert_eq!(sent_seconds(&app, me.uid).await, kairos_total - 120.0, "never more than Kairos has: only the first two minutes ever are not sent");
    app.finish().await;
}

#[tokio::test]
async fn time_older_than_a_week_that_arrives_late_is_not_sent() {
    let (app, f) = setup().await;
    let (_b, me) = signed_in(&app).await;
    link(&app, me.uid).await;
    turn_on(&app, me.uid, "sam/game").await;
    span(&app, &me, "editing", "sam/game", 0.0, 600.0).await;
    sync::run(&app.st, NOW).await.unwrap();
    let before = f.beats.lock().unwrap().len();
    let ten_days = 10.0 * 86_400.0;
    span(&app, &me, "editing", "sam/game", 3000.0, 3600.0).await;
    sync::run(&app.st, NOW + ten_days).await.unwrap();
    assert_eq!(f.beats.lock().unwrap().len(), before, "the late span is older than the window");
    span(&app, &me, "editing", "sam/game", ten_days + 1000.0, ten_days + 1600.0).await;
    sync::run(&app.st, NOW + ten_days).await.unwrap();
    assert!(f.beats.lock().unwrap().len() > before);
    app.finish().await;
}

#[tokio::test]
async fn only_the_beats_hackatime_took_are_recorded_and_the_rest_never_stall_sending() {
    let (app, f) = setup().await;
    let (_b, me) = signed_in(&app).await;
    link(&app, me.uid).await;
    turn_on(&app, me.uid, "sam/game").await;
    span(&app, &me, "editing", "sam/game", 0.0, 1200.0).await;

    f.bulk.store(500, Ordering::SeqCst);
    assert_eq!(sync::run(&app.st, NOW).await.unwrap(), 0);
    assert_eq!(row_count(&app, "SELECT count(*) FROM hackatime_beats").await, 0);
    assert_eq!(row_count(&app, "SELECT count(*) FROM hackatime_links WHERE broken_at IS NULL").await, 1, "a server error is not a broken sign-in");

    f.bulk.store(1, Ordering::SeqCst);
    let n = sync::run(&app.st, NOW).await.unwrap();
    assert_eq!(n, 19);
    assert_eq!(row_count(&app, "SELECT count(*) FROM hackatime_beats").await, 18, "the one beat turned down is left out");
    assert_eq!(row_count(&app, &format!("SELECT count(*) FROM hackatime_beats WHERE ts = {}", D as i64 + 120)).await, 0);

    f.bulk.store(0, Ordering::SeqCst);
    assert_eq!(sync::run(&app.st, NOW).await.unwrap(), 0, "the gap it left is too short to fill, so nothing goes again");
    assert!(sent_seconds(&app, me.uid).await <= 1200.0);
    app.finish().await;
}

#[tokio::test]
async fn a_refused_sign_in_marks_the_link_broken_and_stops() {
    let (app, f) = setup().await;
    let (mut b, me) = signed_in(&app).await;
    link(&app, me.uid).await;
    turn_on(&app, me.uid, "sam/game").await;
    span(&app, &me, "editing", "sam/game", 0.0, 1200.0).await;

    f.revoked.store(1, Ordering::SeqCst);
    assert_eq!(sync::run(&app.st, NOW).await.unwrap(), 0);
    let c = app.st.pool.get().await.unwrap();
    let row = c.query_one("SELECT broken_at IS NOT NULL, last_error FROM hackatime_links", &[]).await.unwrap();
    assert!(row.get::<_, bool>(0));
    assert_eq!(row.get::<_, Option<String>>(1).as_deref(), Some("Hackatime answered 401"));
    let calls = f.key_calls.load(Ordering::SeqCst);
    sync::run(&app.st, NOW).await.unwrap();
    assert_eq!(f.key_calls.load(Ordering::SeqCst), calls, "a broken link is left alone");
    let page = b.get("/settings").await;
    assert!(page.body.contains("Hackatime needs you to sign in again.") && page.body.contains("Sign in again"), "{}", page.body);

    app.exec("UPDATE hackatime_links SET broken_at = NULL, last_error = NULL").await;
    f.revoked.store(0, Ordering::SeqCst);
    f.bulk.store(403, Ordering::SeqCst);
    sync::run(&app.st, NOW).await.unwrap();
    assert_eq!(row_count(&app, "SELECT count(*) FROM hackatime_links WHERE broken_at IS NOT NULL").await, 1, "a refused key counts too");

    let go = b.get("/settings/hackatime/connect").await;
    let q = query_of(&go.location());
    f.codes.lock().unwrap().insert("code-2".into(), q["code_challenge"].clone());
    b.get(&format!("/settings/hackatime/callback?code=code-2&state={}", q["state"])).await;
    assert_eq!(row_count(&app, "SELECT count(*) FROM hackatime_links WHERE broken_at IS NULL AND last_error IS NULL").await, 1, "signing in again repairs it");
    app.finish().await;
}

#[tokio::test]
async fn hackatime_being_busy_or_down_stops_the_whole_pass() {
    let (app, f) = setup().await;
    let (_b, me) = signed_in(&app).await;
    let mut other = app.browser();
    other.sign_in("Grace Hopper", "grace@example.com").await;
    app.exec("UPDATE users SET role = 'admin'").await;
    let grace: i64 = app.st.pool.get().await.unwrap().query_one("SELECT id FROM users WHERE id <> $1", &[&me.uid]).await.unwrap().get(0);
    let dev: i64 = app
        .st
        .pool
        .get()
        .await
        .unwrap()
        .query_one("INSERT INTO devices (user_id, token_hash, name, os) VALUES ($1, 'tok-grace', 'laptop', 'linux') RETURNING id", &[&grace])
        .await
        .unwrap()
        .get(0);
    let her = Me { uid: grace, dev };
    for m in [&me, &her] {
        link(&app, m.uid).await;
        turn_on(&app, m.uid, "p/one").await;
        span(&app, m, "editing", "p/one", 0.0, 1200.0).await;
    }
    for (status, calls) in [(429, 1), (503, 2)] {
        f.bulk.store(status, Ordering::SeqCst);
        assert_eq!(sync::run(&app.st, NOW).await.unwrap(), 0);
        assert_eq!(f.bulk_calls.load(Ordering::SeqCst), calls, "after {status} the second person was not tried");
    }
    assert_eq!(row_count(&app, "SELECT count(*) FROM hackatime_links WHERE broken_at IS NOT NULL").await, 0);
    f.bulk.store(0, Ordering::SeqCst);
    assert!(sync::run(&app.st, NOW).await.unwrap() > 0);
    assert_eq!(row_count(&app, "SELECT count(DISTINCT user_id) FROM hackatime_beats").await, 2);
    app.finish().await;
}

#[tokio::test]
async fn disconnecting_stops_sending_and_keeps_what_was_sent() {
    let (app, f) = setup().await;
    let (mut b, me) = signed_in(&app).await;
    link(&app, me.uid).await;
    turn_on(&app, me.uid, "sam/game").await;
    span(&app, &me, "editing", "sam/game", 0.0, 1200.0).await;
    sync::run(&app.st, NOW).await.unwrap();
    let sent = f.beats.lock().unwrap().len();
    assert!(sent > 0);

    let csrf = b.csrf().await;
    let r = b.post("/settings/hackatime/disconnect", &[("csrf", &csrf)]).await;
    assert_eq!((r.status, r.location().as_str()), (StatusCode::SEE_OTHER, "/settings?done=hackatime_disconnected#hackatime"));
    assert_eq!(row_count(&app, "SELECT count(*) FROM hackatime_links").await, 0);
    assert_eq!(row_count(&app, "SELECT count(*) FROM hackatime_sync").await, 1);
    assert_eq!(row_count(&app, "SELECT count(*) FROM hackatime_beats").await as usize, sent);

    span(&app, &me, "editing", "sam/game", 3000.0, 4000.0).await;
    assert_eq!(sync::run(&app.st, NOW).await.unwrap(), 0);
    assert_eq!(f.beats.lock().unwrap().len(), sent);
    app.finish().await;
}

#[tokio::test]
async fn two_names_for_one_project_send_it_once() {
    let (app, f) = setup().await;
    let (_b, me) = signed_in(&app).await;
    link(&app, me.uid).await;
    turn_on(&app, me.uid, "sam/old").await;
    turn_on(&app, me.uid, "sam/game").await;
    span(&app, &me, "editing", "sam/old", 0.0, 600.0).await;
    span(&app, &me, "editing", "sam/game", 1000.0, 1600.0).await;
    sync::run(&app.st, NOW).await.unwrap();
    let projects: BTreeSet<String> = f.beats.lock().unwrap().iter().map(|b| b["project"].as_str().unwrap().to_string()).collect();
    assert_eq!(projects, BTreeSet::from(["kairos - sam/old".to_string(), "kairos - sam/game".to_string()]));
    let sent = f.beats.lock().unwrap().len();

    app.exec(&format!("INSERT INTO project_aliases (user_id, alias, canonical) VALUES ({}, 'sam/game', 'sam/old')", me.uid)).await;
    assert_eq!(sync::run(&app.st, NOW).await.unwrap(), 0, "the time the other name already sent is not sent again under this one");
    span(&app, &me, "editing", "sam/game", 3000.0, 3600.0).await;
    sync::run(&app.st, NOW).await.unwrap();
    let fresh: Vec<Value> = f.beats.lock().unwrap()[sent..].to_vec();
    assert!(!fresh.is_empty());
    assert!(fresh.iter().all(|b| b["project"] == "kairos - sam/old"), "only the one that turned on first sends: {fresh:?}");
    app.finish().await;
}

#[tokio::test]
async fn time_a_merged_project_sent_is_not_sent_again_after_an_unmerge() {
    let (app, f) = setup().await;
    let (_b, me) = signed_in(&app).await;
    link(&app, me.uid).await;
    app.exec(&format!("INSERT INTO project_aliases (user_id, alias, canonical) VALUES ({}, 'sam/b', 'sam/a')", me.uid)).await;
    turn_on(&app, me.uid, "sam/a").await;
    span(&app, &me, "editing", "sam/a", 0.0, 600.0).await;
    span(&app, &me, "editing", "sam/b", 1000.0, 1600.0).await;
    sync::run(&app.st, NOW).await.unwrap();
    assert!(offsets(&times(&f)).contains(&1600), "sam/b's time went out under sam/a");

    app.exec("DELETE FROM project_aliases").await;
    turn_on(&app, me.uid, "sam/b").await;
    assert_eq!(sync::run(&app.st, NOW).await.unwrap(), 0, "kairos - sam/a already has it");
    app.finish().await;
}

#[tokio::test]
async fn a_long_history_is_sent_in_full_over_several_passes() {
    let (app, f) = setup().await;
    let (_b, me) = signed_in(&app).await;
    link(&app, me.uid).await;
    turn_on(&app, me.uid, "sam/game").await;
    let hours = 42.0 * 3600.0;
    let mut start = 0.0;
    while start < hours {
        span(&app, &me, "editing", "sam/game", start, start + 6.0 * 3600.0).await;
        start += 6.0 * 3600.0;
    }
    let now = D + hours + sync::SETTLE as f64;
    assert_eq!(sync::run(&app.st, now).await.unwrap(), 2000, "one pass sends at most 2,000 beats");
    let week_later = now + 8.0 * 86_400.0;
    assert!(sync::run(&app.st, week_later).await.unwrap() > 0, "the rest still goes, though it is now older than a week");
    assert_eq!(sync::run(&app.st, week_later).await.unwrap(), 0);
    assert_eq!(sent_seconds(&app, me.uid).await, hours - 120.0 - 1.0, "all but the first two minutes ever and the last second before midnight");
    assert_eq!(times(&f).len(), times(&f).iter().collect::<BTreeSet<_>>().len());
    app.finish().await;
}

#[tokio::test]
async fn bits_of_focus_time_go_out_together_once_the_day_is_over() {
    let (app, f) = setup().await;
    let (_b, me) = signed_in(&app).await;
    link(&app, me.uid).await;
    turn_on(&app, me.uid, "sam/game").await;
    for i in 0..60 {
        let start = 1000.0 + i as f64 * 60.0;
        span(&app, &me, "typing", "sam/game", start, start + 6.0).await;
    }
    sync::run(&app.st, NOW).await.unwrap();
    let today = sent_seconds(&app, me.uid).await;
    assert!(today < 360.0 - 120.0, "the last bits wait for the day to end: {today}");
    sync::run(&app.st, D + 86_400.0 + sync::SETTLE as f64).await.unwrap();
    assert_eq!(sent_seconds(&app, me.uid).await, 360.0 - 120.0, "six minutes in all, less the first two minutes ever");
    let all = offsets(&times(&f));
    assert!(all.iter().all(|t| (1000..=1000 + 59 * 60 + 6).contains(t)), "it stays where the work was: {all:?}");
    app.finish().await;
}

#[tokio::test]
async fn what_hackatime_reports_is_read_once_an_hour() {
    let (app, f) = setup().await;
    let (_b, me) = signed_in(&app).await;
    link(&app, me.uid).await;
    turn_on(&app, me.uid, "sam/game").await;
    span(&app, &me, "editing", "sam/game", 0.0, 1200.0).await;
    *f.reported.lock().unwrap() = vec![("kairos - sam/game".into(), 1080.5), ("other".into(), 9.0)];
    sync::run(&app.st, NOW).await.unwrap();
    assert_eq!(f.project_calls.load(Ordering::SeqCst), 1);
    let c = app.st.pool.get().await.unwrap();
    let row = c.query_one("SELECT reported_seconds, reported_at IS NOT NULL FROM hackatime_sync", &[]).await.unwrap();
    assert_eq!((row.get::<_, Option<f64>>(0), row.get::<_, bool>(1)), (Some(1080.5), true));
    sync::run(&app.st, NOW).await.unwrap();
    assert_eq!(f.project_calls.load(Ordering::SeqCst), 1);
    app.exec("UPDATE hackatime_links SET checked_at = now() - interval '2 hours'").await;
    *f.reported.lock().unwrap() = vec![("kairos - sam/game".into(), 1200.0)];
    sync::run(&app.st, NOW).await.unwrap();
    assert_eq!(f.project_calls.load(Ordering::SeqCst), 2);
    let again = c.query_one("SELECT reported_seconds FROM hackatime_sync", &[]).await.unwrap();
    assert_eq!(again.get::<_, Option<f64>>(0), Some(1200.0));
    app.finish().await;
}

#[tokio::test]
async fn without_a_server_key_the_feature_is_off() {
    let (f, url) = fake().await;
    let app = TestApp::with(&[("KAIROS_HACKATIME_URL", url.as_str())]).await;
    assert!(app.st.hackatime_key.is_none());
    let (mut b, me) = signed_in(&app).await;
    project(&app, me.uid, "sam/game").await;
    span(&app, &me, "editing", "sam/game", 0.0, 1200.0).await;
    let page = b.get("/settings").await;
    assert!(!page.body.contains(r#"id="hackatime""#), "{}", page.body);
    let name = username(&app, me.uid).await;
    assert!(!b.get(&format!("/@{name}/p/sam/game")).await.body.contains("Hackatime"));
    assert_eq!(b.get("/settings/hackatime/connect").await.status, StatusCode::NOT_FOUND);
    let csrf = b.csrf().await;
    let r = b.post("/settings/projects/hackatime", &[("csrf", &csrf), ("project", "sam/game"), ("on", "1")]).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    app.exec(&format!("INSERT INTO hackatime_links (user_id, token_enc) VALUES ({}, '\\x00')", me.uid)).await;
    turn_on(&app, me.uid, "sam/game").await;
    assert_eq!(sync::run(&app.st, NOW).await.unwrap(), 0);
    assert_eq!(f.bulk_calls.load(Ordering::SeqCst) + f.key_calls.load(Ordering::SeqCst), 0);
    app.finish().await;
}

#[tokio::test]
async fn the_export_has_what_was_sent_and_never_the_token() {
    let (app, _f) = setup().await;
    let (mut b, me) = signed_in(&app).await;
    link(&app, me.uid).await;
    turn_on(&app, me.uid, "sam/game").await;
    app.exec(&format!("INSERT INTO hackatime_beats (user_id, project, ts) VALUES ({}, 'sam/game', 1780272000)", me.uid)).await;
    let export = b.get("/settings/export").await;
    assert_eq!(export.status, StatusCode::OK);
    assert!(!export.body.contains(ACCESS) && !export.body.contains("token_enc"), "the export is the person's data, never a secret");
    let data = export.json();
    assert_eq!(data["hackatime_link"][0]["hackatime_user_id"], 4242 + me.uid);
    assert_eq!((&data["hackatime_sync"][0]["project"], &data["hackatime_sync"][0]["enabled"]), (&json!("sam/game"), &json!(true)));
    assert_eq!((&data["hackatime_beats"][0]["project"], &data["hackatime_beats"][0]["time"]), (&json!("sam/game"), &json!(1_780_272_000)));
    app.finish().await;
}

#[tokio::test]
async fn deleting_the_account_removes_everything_about_sync() {
    let (app, _f) = setup().await;
    let (_b, me) = signed_in(&app).await;
    link(&app, me.uid).await;
    turn_on(&app, me.uid, "sam/game").await;
    app.exec(&format!("INSERT INTO hackatime_beats (user_id, project, ts) VALUES ({}, 'sam/game', 1780272000)", me.uid)).await;
    app.exec(&format!("INSERT INTO hackatime_flows (state_hash, user_id, verifier, expires_at) VALUES ('h', {}, 'v', now())", me.uid)).await;
    kairos_server::accounts::delete(&app.st.pool, me.uid).await.unwrap();
    for table in ["hackatime_links", "hackatime_sync", "hackatime_beats", "hackatime_flows"] {
        assert_eq!(row_count(&app, &format!("SELECT count(*) FROM {table}")).await, 0, "{table}");
    }
    app.finish().await;
}

#[tokio::test]
async fn only_admins_get_it_for_now() {
    let (app, _f) = setup().await;
    let (mut b, me) = signed_in(&app).await;
    project(&app, me.uid, "sam/game").await;
    app.exec("UPDATE users SET role = 'user'").await;
    let page = b.get("/settings").await;
    assert!(!page.body.contains("id=\"hackatime\""), "{}", page.body);
    let name = username(&app, me.uid).await;
    assert!(!b.get(&format!("/@{name}/p/sam/game")).await.body.contains("Send to Hackatime"));
    assert_eq!(b.get("/settings/hackatime/connect").await.status, StatusCode::NOT_FOUND);
    assert_eq!(b.get("/settings/hackatime/callback?code=x&state=y").await.status, StatusCode::NOT_FOUND);
    let csrf = b.csrf().await;
    assert_eq!(toggle(&mut b, &csrf, "sam/game", "1").await.status, StatusCode::NOT_FOUND);
    app.finish().await;
}

async fn set_flag(app: &TestApp, audience: &str) {
    app.exec(&format!(
        "INSERT INTO flags (name, audience) VALUES ('hackatime_sync', '{audience}') ON CONFLICT (name) DO UPDATE SET audience = EXCLUDED.audience"
    ))
    .await;
}

#[tokio::test]
async fn the_flag_decides_who_gets_the_controls() {
    let (app, _f) = setup().await;
    let (mut b, me) = signed_in(&app).await;
    project(&app, me.uid, "sam/game").await;
    let name = username(&app, me.uid).await;
    let project_page = format!("/@{name}/p/sam/game");
    let has = |body: &str| body.contains("id=\"hackatime\"");

    assert!(has(&b.get("/settings").await.body), "an admin has it with no flag row");
    assert!(b.get(&project_page).await.body.contains("Send to Hackatime"));
    app.exec("UPDATE users SET role = 'user'").await;
    assert!(!has(&b.get("/settings").await.body), "a plain user does not, by default");
    assert_eq!(b.get("/settings/hackatime/connect").await.status, StatusCode::NOT_FOUND);

    set_flag(&app, "everyone").await;
    assert!(has(&b.get("/settings").await.body));
    assert!(b.get(&project_page).await.body.contains("Send to Hackatime"));
    assert_eq!(b.get("/settings/hackatime/connect").await.status, StatusCode::SEE_OTHER);

    set_flag(&app, "off").await;
    app.exec("UPDATE users SET role = 'admin'").await;
    assert!(!has(&b.get("/settings").await.body), "off is off for admins too");
    assert!(!b.get(&project_page).await.body.contains("Send to Hackatime"));
    assert_eq!(b.get("/settings/hackatime/connect").await.status, StatusCode::NOT_FOUND);
    let csrf = b.csrf().await;
    assert_eq!(toggle(&mut b, &csrf, "sam/game", "1").await.status, StatusCode::NOT_FOUND);

    set_flag(&app, "admins").await;
    app.exec("UPDATE users SET role = 'superadmin'").await;
    assert!(has(&b.get("/settings").await.body), "superadmins count as admins");
    app.finish().await;
}

#[tokio::test]
async fn the_sender_holds_time_while_the_flag_keeps_someone_out() {
    let (app, f) = setup().await;
    let (_b, me) = signed_in(&app).await;
    link(&app, me.uid).await;
    turn_on(&app, me.uid, "sam/game").await;
    span(&app, &me, "editing", "sam/game", 0.0, 3600.0).await;

    set_flag(&app, "off").await;
    assert_eq!(sync::run(&app.st, NOW).await.unwrap(), 0);
    assert_eq!(f.bulk_calls.load(Ordering::SeqCst), 0);
    assert_eq!(row_count(&app, "SELECT count(*) FROM hackatime_beats").await, 0);

    set_flag(&app, "admins").await;
    app.exec("UPDATE users SET role = 'user'").await;
    assert_eq!(sync::run(&app.st, NOW).await.unwrap(), 0, "a plain user waits while only admins are in");
    assert_eq!(f.bulk_calls.load(Ordering::SeqCst), 0);

    app.exec("UPDATE users SET role = 'superadmin'").await;
    let n = sync::run(&app.st, NOW).await.unwrap();
    assert_eq!(n, 59, "what was held goes out once the flag allows it");
    assert_eq!(times(&f).len(), 59);

    span(&app, &me, "editing", "sam/game", 5000.0, 5600.0).await;
    app.exec("UPDATE users SET role = 'user'").await;
    set_flag(&app, "everyone").await;
    assert!(sync::run(&app.st, NOW).await.unwrap() > 0, "everyone means everyone");
    app.finish().await;
}

struct LogBuf(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogBuf {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn run_logged(st: &kairos_server::St, now: f64) -> (usize, String) {
    use tracing::instrument::WithSubscriber;
    let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let writer = buf.clone();
    let sub = tracing_subscriber::fmt().with_ansi(false).without_time().with_writer(move || LogBuf(writer.clone())).finish();
    let sent = sync::run(st, now).with_subscriber(sub).await.unwrap();
    let logs = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
    (sent, logs)
}

#[tokio::test]
async fn a_failing_person_waits_longer_and_warns_once_per_streak() {
    let (app, f) = setup().await;
    let (_b, me) = signed_in(&app).await;
    link(&app, me.uid).await;
    turn_on(&app, me.uid, "sam/game").await;
    span(&app, &me, "editing", "sam/game", 0.0, 1200.0).await;

    f.bulk.store(400, Ordering::SeqCst);
    let mut now = NOW;
    let (sent, logs) = run_logged(&app.st, now).await;
    assert_eq!((sent, f.bulk_calls.load(Ordering::SeqCst)), (0, 1));
    assert_eq!(logs.matches("hackatime sync failed").count(), 1);

    let waits = [600.0, 1200.0, 2400.0, 4800.0, 9600.0, 14_400.0];
    for (i, wait) in waits.iter().enumerate() {
        let before = f.bulk_calls.load(Ordering::SeqCst);
        let (_, early) = run_logged(&app.st, now + wait - 1.0).await;
        assert_eq!(f.bulk_calls.load(Ordering::SeqCst), before, "step {i}: skipped before {wait}s");
        assert_eq!(early.matches("hackatime sync failed").count(), 0);
        now += wait;
        let (_, retry) = run_logged(&app.st, now).await;
        assert_eq!(f.bulk_calls.load(Ordering::SeqCst), before + 1, "step {i}: retried at {wait}s");
        assert_eq!(retry.matches("hackatime sync failed").count(), 0, "step {i}: still one warning for the streak");
    }

    let before = f.bulk_calls.load(Ordering::SeqCst);
    run_logged(&app.st, now + 14_399.0).await;
    assert_eq!(f.bulk_calls.load(Ordering::SeqCst), before, "wait caps at 4 hours");
    f.bulk.store(0, Ordering::SeqCst);
    now += 14_400.0;
    let (sent, _) = run_logged(&app.st, now).await;
    assert_eq!(sent, 19);
    assert_eq!(sent_seconds(&app, me.uid).await, 1200.0 - 120.0, "no beats lost once sync works again");

    span(&app, &me, "editing", "sam/game", 2000.0, 2600.0).await;
    f.bulk.store(400, Ordering::SeqCst);
    let (_, again) = run_logged(&app.st, now + 300.0).await;
    assert_eq!(again.matches("hackatime sync failed").count(), 1, "a new streak warns again");

    app.st.hackatime_backoff.clear(me.uid);
    app.exec(&format!("UPDATE hackatime_links SET token_enc = '\\x00' WHERE user_id = {}", me.uid)).await;
    let (_, bad_tok) = run_logged(&app.st, now + 600.0).await;
    assert_eq!(bad_tok.matches("a stored hackatime token did not open").count(), 1);
    let (_, quiet) = run_logged(&app.st, now + 900.0).await;
    assert_eq!(quiet.matches("a stored hackatime token did not open").count(), 0);
    let (_, still_quiet) = run_logged(&app.st, now + 1200.0).await;
    assert_eq!(still_quiet.matches("a stored hackatime token did not open").count(), 0);
    app.finish().await;
}
