mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::routing::put;
use axum::Router;
use common::{day_seconds, upload, user_id, Chain, TestApp};
use kairos_core::event::{Class, Kind};
use kairos_server::programs;
use kairos_server::r2::R2;
use serde_json::{json, Value};

async fn want(app: &TestApp, token: &str) -> Value {
    app.api(Method::GET, "/api/v1/frames", None, Some(token)).await.json()["want"].clone()
}

type Bucket = Arc<Mutex<HashMap<String, Vec<u8>>>>;

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64()
}

/// An S3 bucket that keeps what it's given, for requests that look signed.
async fn storage() -> (R2, Bucket) {
    let bucket: Bucket = Arc::default();
    async fn put_one(State(b): State<Bucket>, Path((name, key)): Path<(String, String)>, h: HeaderMap, body: Bytes) -> StatusCode {
        let signed = h.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).is_some_and(|v| v.starts_with("AWS4-HMAC-SHA256 Credential=id/"));
        if name != "frames-bucket" || !signed || h.get(header::CONTENT_TYPE).is_none_or(|v| v != "image/jpeg") {
            return StatusCode::FORBIDDEN;
        }
        b.lock().unwrap().insert(key, body.to_vec());
        StatusCode::OK
    }
    async fn delete_one(State(b): State<Bucket>, Path((_, key)): Path<(String, String)>) -> StatusCode {
        b.lock().unwrap().remove(&key);
        StatusCode::NO_CONTENT
    }
    async fn get_one(State(b): State<Bucket>, Path((_, key)): Path<(String, String)>) -> Result<Vec<u8>, StatusCode> {
        b.lock().unwrap().get(&key).cloned().ok_or(StatusCode::NOT_FOUND)
    }
    let app = Router::new().route("/{bucket}/{*key}", put(put_one).delete(delete_one).get(get_one)).with_state(bucket.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (R2::new(&host, "frames-bucket", "id", "secret").unwrap(), bucket)
}

fn jpg(n: u8) -> (Vec<u8>, String) {
    let body = vec![0xff, 0xd8, 0xff, 0xe0, n, n, n];
    let picture = blake3::hash(&body).to_hex().to_string();
    (body, picture)
}

async fn send_picture(app: &TestApp, token: &str, picture: &str, body: Vec<u8>) -> StatusCode {
    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/v1/frames/{picture}"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "image/jpeg")
        .body(Body::from(body))
        .unwrap();
    app.send(req).await.status
}

#[tokio::test]
async fn shared_frames_are_stored_and_stay_when_sharing_stops() {
    let (r2, bucket) = storage().await;
    let app = TestApp::with_storage(&[], Some(r2)).await;
    let mut b = app.browser();
    b.sign_in("Ada Lovelace", "ada@example.com").await;
    let uid = user_id(&app, "ada").await;
    app.exec("UPDATE users SET role = 'admin'").await;
    let laptop = b.pair("laptop").await;
    let csrf = b.csrf().await;
    b.post("/settings/frames", &[("csrf", &csrf), ("on", "1")]).await;
    let key = |p: &str| format!("frames/{uid}/{p}.jpg");

    let ((one, p1), (two, p2), (three, p3), (_, p4)) = (jpg(1), jpg(2), jpg(3), jpg(4));
    let t = now() - 3600.0;
    let mut chain = Chain::default();
    let frame = |picture: &str| Kind::Frame { app: "krita".into(), change: Some(0.1), picture: Some(picture.into()), front: Some(30.0), pointer: None };
    chain.push(t, Some("ada/ship"), frame(&p1));
    chain.push(t + 30.0, Some("ada/ship"), frame(&p2));
    chain.push(t + 60.0, Some("ada/sketch"), frame(&p3));
    chain.push(now() - 35.0 * 86_400.0, Some("ada/ship"), frame(&p4));
    assert_eq!(upload(&app, &laptop, chain.take()).await.status, StatusCode::OK);
    assert_eq!(app.count("SELECT count(*) FROM frames WHERE user_id = $1", uid).await, 4);
    assert_eq!(want(&app, &laptop).await, json!([]), "nothing is shared yet");
    let page = b.get("/settings").await.body;
    assert!(page.contains("ada/ship") && page.contains("3 frames") && page.contains("ada/sketch"), "{page}");

    let shared = b.post("/settings/frames", &[("csrf", &csrf), ("project", "ada/ship"), ("share", "1")]).await;
    assert_eq!(shared.location(), "/settings?done=frames_shared#frames");
    assert_eq!(want(&app, &laptop).await, json!([p2, p1]), "newest first, none older than devices keep");
    assert_eq!(app.api(Method::GET, "/api/v1/frames", None, Some(&laptop)).await.json()["share"], json!(["ada/ship"]));

    assert_eq!(send_picture(&app, &laptop, &p1, two.clone()).await, StatusCode::UNPROCESSABLE_ENTITY, "not the picture its name says");
    let held = app.leave_one_connection().await;
    assert_eq!(send_picture(&app, &laptop, &p1, one.clone()).await, StatusCode::CREATED);
    drop(held);
    assert_eq!(bucket.lock().unwrap().get(&key(&p1)), Some(&one));
    assert_eq!(send_picture(&app, &laptop, &p1, one.clone()).await, StatusCode::OK, "already stored");
    assert_eq!(send_picture(&app, &laptop, &p3, three.clone()).await, StatusCode::FORBIDDEN, "ada/sketch isn't shared");
    assert_eq!(send_picture(&app, &laptop, &"c".repeat(64), one.clone()).await, StatusCode::NOT_FOUND);
    assert_eq!(send_picture(&app, &laptop, "nothex", one.clone()).await, StatusCode::BAD_REQUEST);
    let other = b.pair("desktop").await;
    assert_eq!(send_picture(&app, &other, &p2, two.clone()).await, StatusCode::NOT_FOUND, "only the device that kept it");
    assert_eq!(want(&app, &laptop).await, json!([p2]));

    let gone = app.api(Method::POST, "/api/v1/frames/gone", Some(json!({ "pictures": [p2, p4, "nope"] })), Some(&laptop)).await;
    assert_eq!(gone.status, StatusCode::NO_CONTENT);
    assert_eq!(want(&app, &laptop).await, json!([]));

    // Deleted on the device: the copy goes.
    chain.push(now() - 60.0, None, Kind::FrameDeleted { picture: p1.clone(), at: t });
    assert_eq!(upload(&app, &laptop, chain.take()).await.status, StatusCode::OK);
    assert_eq!(kairos_server::frames::cleanup(&app.st).await.unwrap(), 1);
    assert!(bucket.lock().unwrap().is_empty());
    assert_eq!(app.count("SELECT count(*) FROM frames WHERE user_id = $1 AND stored_at IS NOT NULL", uid).await, 0);

    // Put in the shared project on the device: storage wants it.
    chain.push(now() - 50.0, None, Kind::FrameProject { pictures: vec![p3.clone()], at: t + 60.0, to: "ada/ship".into() });
    assert_eq!(upload(&app, &laptop, chain.take()).await.status, StatusCode::OK);
    assert_eq!(want(&app, &laptop).await, json!([p3]));
    assert_eq!(send_picture(&app, &laptop, &p3, three.clone()).await, StatusCode::CREATED);
    assert_eq!(kairos_server::frames::cleanup(&app.st).await.unwrap(), 0);
    // Stopping keeps what's already uploaded, and so does turning frames off.
    let stopped = b.post("/settings/frames", &[("csrf", &csrf), ("project", "ada/ship"), ("share", "0")]).await;
    assert_eq!(stopped.location(), "/settings?done=frames_unshared#frames");
    assert_eq!(kairos_server::frames::cleanup(&app.st).await.unwrap(), 0);
    b.post("/settings/frames", &[("csrf", &csrf), ("on", "0")]).await;
    assert_eq!(kairos_server::frames::cleanup(&app.st).await.unwrap(), 0);
    assert_eq!(bucket.lock().unwrap().get(&key(&p3)), Some(&three));
    assert_eq!(app.count("SELECT count(*) FROM frames WHERE user_id = $1 AND stored_at IS NOT NULL", uid).await, 1);
    b.post("/settings/frames", &[("csrf", &csrf), ("on", "1")]).await;

    // A device that goes takes its copies with it.
    app.exec("DELETE FROM devices WHERE name = 'laptop'").await;
    assert_eq!(app.count("SELECT count(*) FROM frames WHERE user_id = $1", uid).await, 0);
    assert_eq!(kairos_server::frames::cleanup(&app.st).await.unwrap(), 1);
    assert!(bucket.lock().unwrap().is_empty());

    // Turning frames off stops sharing.
    b.post("/settings/frames", &[("csrf", &csrf), ("on", "0")]).await;
    assert_eq!(app.count("SELECT cardinality(frame_share)::bigint FROM users WHERE id = $1", uid).await, 0);
    app.finish().await;
}

#[tokio::test]
async fn programs_get_a_timelapse_link_to_shared_frames() {
    let (r2, _) = storage().await;
    let app = TestApp::with_storage(&[("KAIROS_SERVER_KEY", "a server key that is long enough to use here")], Some(r2)).await;
    let mut b = app.browser();
    b.sign_in("Ada Lovelace", "ada@example.com").await;
    let uid = user_id(&app, "ada").await;
    app.exec("UPDATE users SET role = 'admin', frames_on = TRUE, frame_share = '{ada/ship}'").await;
    let laptop = b.pair("laptop").await;
    let ((one, p1), (two, p2), (_, p3)) = (jpg(1), jpg(2), jpg(3));
    let t = now() - 3600.0;
    let mut chain = Chain::default();
    let frame = |picture: &str| Kind::Frame { app: "krita".into(), change: Some(0.1), picture: Some(picture.into()), front: Some(30.0), pointer: None };
    chain.push(t - 1.0, Some("ada/ship"), Kind::Focus { class: Class::Making, app: None, testing: None, editor: None });
    for (i, p) in [&p1, &p2, &p3].into_iter().enumerate() {
        let ts = t + 30.0 * i as f64;
        chain.push(ts, None, Kind::Present { input: None, keys: None, injected: None });
        chain.push(ts, Some("ada/ship"), frame(p));
    }
    assert_eq!(upload(&app, &laptop, chain.take()).await.status, StatusCode::OK);
    assert_eq!(send_picture(&app, &laptop, &p1, one.clone()).await, StatusCode::CREATED);
    assert_eq!(send_picture(&app, &laptop, &p2, two.clone()).await, StatusCode::CREATED);

    programs::create(&app.st.pool, None, "stardance", "A program", "test").await.unwrap();
    let key = programs::new_key(&app.st.pool, None, "stardance", Some("site"), "test").await.unwrap().0;
    let row = app.api(Method::GET, "/api/v1/users/ada/project/ada/ship", None, Some(&key)).await.json();
    assert_eq!(row["frames"]["shared"], 2, "{row}");
    let link = row["frames"]["timelapse"].as_str().unwrap().to_string();
    assert!(link.starts_with(&format!("{}/timelapse/{uid}/", app.url)) && link.ends_with("/ada/ship"), "{link}");
    let path = link.strip_prefix(&app.url).unwrap().to_string();
    let public = app.api(Method::GET, "/api/v1/users/ada/project/ada/ship", None, None).await.json();
    assert!(public.get("frames").is_none(), "{public}");
    assert_eq!(app.api(Method::GET, "/api/v1/users/ada/frames/ada/ship", None, None).await.status, StatusCode::FORBIDDEN);

    let all = app.api(Method::GET, "/api/v1/users/ada/frames/ada/ship", None, Some(&key)).await.json();
    assert_eq!(all["timelapse"], link.as_str());
    assert_eq!(all["next_after"], Value::Null);
    let pics: Vec<&str> = all["frames"].as_array().unwrap().iter().map(|f| f["picture"].as_str().unwrap()).collect();
    assert_eq!(pics, [format!("{link}?pic={p1}"), format!("{link}?pic={p2}")], "only stored ones, oldest first");
    assert_eq!(all["frames"][0]["app"], "krita");
    let later = app.api(Method::GET, &format!("/api/v1/users/ada/frames/ada/ship?after={}", t + 10.0), None, Some(&key)).await.json();
    assert_eq!(later["frames"].as_array().unwrap().len(), 1);

    let page = b.get(&path).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("ada/ship") && page.body.contains(&p1) && page.body.contains(&p2) && !page.body.contains(&p3), "{}", page.body);
    let pic = b.get(&format!("{path}?pic={p1}")).await;
    assert_eq!((pic.status, pic.body), (StatusCode::OK, String::from_utf8_lossy(&one).into_owned()));
    assert_eq!(b.get(&format!("{path}?pic={p3}")).await.status, StatusCode::NOT_FOUND, "not stored");
    let forged = path.replace(&format!("/{uid}/"), &format!("/{}/", uid + 1));
    assert_eq!(b.get(&forged).await.status, StatusCode::NOT_FOUND);
    assert_eq!(b.get(&format!("{}/sketch", path.trim_end_matches("/ship"))).await.status, StatusCode::NOT_FOUND, "the link is for one project");

    // A deleted frame drops out of the link. The rest stay after sharing stops.
    chain.push(now() - 60.0, None, Kind::FrameDeleted { picture: p1.clone(), at: t });
    assert_eq!(upload(&app, &laptop, chain.take()).await.status, StatusCode::OK);
    assert_eq!(b.get(&format!("{path}?pic={p1}")).await.status, StatusCode::NOT_FOUND);
    assert!(!b.get(&path).await.body.contains(&p1));
    app.exec("UPDATE users SET frame_share = '{}', frames_on = FALSE").await;
    assert_eq!(b.get(&format!("{path}?pic={p2}")).await.status, StatusCode::OK);
    assert_eq!(app.api(Method::GET, "/api/v1/users/ada/project/ada/ship", None, Some(&key)).await.json()["frames"]["shared"], 1);
    app.finish().await;
}

#[tokio::test]
async fn frames_of_the_same_moment_stay_on_one_page() {
    let app = TestApp::new().await;
    let mut b = app.browser();
    b.sign_in("Ada Lovelace", "ada@example.com").await;
    b.pair("laptop").await;
    // The 500th and 501st are of the same moment.
    app.exec(
        "INSERT INTO frames (user_id, device_id, picture, ts, app, project, stored_at)
         SELECT d.user_id, d.id, lpad(i::text, 64, '0'), 1800000000.25 + CASE WHEN i = 501 THEN 500 ELSE i END, 'krita', 'ada/ship', now()
         FROM devices d, generate_series(1, 510) i",
    )
    .await;
    programs::create(&app.st.pool, None, "stardance", "A program", "test").await.unwrap();
    let key = programs::new_key(&app.st.pool, None, "stardance", Some("site"), "test").await.unwrap().0;
    let first = app.api(Method::GET, "/api/v1/users/ada/frames/ada/ship", None, Some(&key)).await.json();
    let next = first["next_after"].as_f64().unwrap();
    let rest = app.api(Method::GET, &format!("/api/v1/users/ada/frames/ada/ship?after={next}"), None, Some(&key)).await.json();
    let n = |page: &Value| page["frames"].as_array().unwrap().len();
    assert_eq!((n(&first), n(&rest)), (501, 9));
    assert_eq!(rest["next_after"], Value::Null);
    app.finish().await;
}

#[tokio::test]
async fn devices_hear_the_old_names_of_a_shared_project() {
    let app = TestApp::new().await;
    let mut b = app.browser();
    b.sign_in("Ada Lovelace", "ada@example.com").await;
    app.exec("UPDATE users SET role = 'admin', frames_on = TRUE, frame_share = '{ada/ship}'").await;
    app.exec("INSERT INTO project_aliases (user_id, alias, canonical) SELECT id, a, c FROM users, (VALUES ('ship', 'ada/ship'), ('diary', 'ada/diary')) v (a, c)").await;
    let laptop = b.pair("laptop").await;
    assert_eq!(app.api(Method::GET, "/api/v1/frames", None, Some(&laptop)).await.json()["share"], json!(["ada/ship", "ship"]));
    app.finish().await;
}

#[tokio::test]
async fn without_storage_nothing_is_asked_for_or_taken() {
    let app = TestApp::new().await;
    let mut b = app.browser();
    b.sign_in("Ada Lovelace", "ada@example.com").await;
    app.exec("UPDATE users SET role = 'admin', frames_on = TRUE, frame_share = '{ada/ship}'").await;
    let laptop = b.pair("laptop").await;
    let (one, p1) = jpg(1);
    let mut chain = Chain::default();
    chain.push(now() - 60.0, Some("ada/ship"), Kind::Frame { app: "krita".into(), change: Some(0.1), picture: Some(p1.clone()), front: Some(30.0), pointer: None });
    assert_eq!(upload(&app, &laptop, chain.take()).await.status, StatusCode::OK);
    assert_eq!(app.api(Method::GET, "/api/v1/frames", None, Some(&laptop)).await.json()["want"], json!([]));
    assert_eq!(send_picture(&app, &laptop, &p1, one).await, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!b.get("/settings").await.body.contains("Share with programs"));
    app.finish().await;
}

#[tokio::test]
async fn deleting_or_moving_a_frame_weeks_later_changes_the_time_it_covered() {
    let app = TestApp::new().await;
    let mut b = app.browser();
    b.sign_in("Ada Lovelace", "ada@example.com").await;
    let uid = user_id(&app, "ada").await;
    let laptop = b.pair("laptop").await;
    let t = now() - 20.0 * 86_400.0;
    let mut chain = Chain::default();
    chain.push(t, Some("ada/art"), Kind::Focus { class: Class::Making, app: None, testing: None, editor: None });
    let mut pictures = Vec::new();
    for i in 1..=4 {
        let ts = t + 30.0 * f64::from(i);
        chain.push(ts, None, Kind::Present { input: None, keys: None, injected: None });
        let p = jpg(i as u8).1;
        chain.push(ts, Some("ada/art"), Kind::Frame { app: "krita".into(), change: Some(0.1), picture: Some(p.clone()), front: Some(30.0), pointer: None });
        pictures.push(p);
    }
    assert_eq!(upload(&app, &laptop, chain.take()).await.status, StatusCode::OK);
    let making = |rows: &[(String, String, String, f64)], project: &str| -> f64 {
        rows.iter().filter(|r| r.1 == project && r.2 == "making").map(|r| r.3).sum()
    };
    assert_eq!(making(&day_seconds(&app, uid).await, "ada/art"), 120.0);

    // Edits arrive today, about frames from 20 days ago.
    let today = now() - 120.0;
    chain.push(today, None, Kind::FrameDeleted { picture: pictures[0].clone(), at: t + 30.0 });
    chain.push(today + 1.0, None, Kind::FrameProject { pictures: vec![pictures[3].clone()], at: t + 120.0, to: "ada/ship".into() });
    assert_eq!(upload(&app, &laptop, chain.take()).await.status, StatusCode::OK);
    let rows = day_seconds(&app, uid).await;
    assert_eq!((making(&rows, "ada/art"), making(&rows, "ada/ship")), (60.0, 30.0), "{rows:?}");
    assert_eq!(app.count("SELECT count(*) FROM projects WHERE user_id = $1 AND id = 'ada/ship'", uid).await, 1);
    app.finish().await;
}
