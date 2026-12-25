mod common;

use axum::http::{Method, StatusCode};
use common::{day_seconds, upload, user_id, Chain, TestApp};
use kairos_core::event::Kind;
use serde_json::{json, Value};

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64()
}

#[tokio::test]
async fn frames_stay_off_until_the_flag_and_the_person_turn_them_on() {
    let app = TestApp::new().await;
    let mut b = app.browser();
    b.sign_in("Ada Lovelace", "ada@example.com").await;
    let uid = user_id(&app, "ada").await;
    let laptop = b.pair("laptop").await;
    let ask = || app.api(Method::GET, "/api/v1/frames", None, Some(&laptop));
    let off = json!({ "on": false });
    assert_eq!(ask().await.json(), off);
    assert_eq!(app.api(Method::GET, "/api/v1/frames", None, Some("nope")).await.status, StatusCode::UNAUTHORIZED);

    let csrf = b.csrf().await;
    assert!(!b.get("/settings").await.body.contains("/settings/frames"), "the flag starts with admins only");
    assert_eq!(b.post("/settings/frames", &[("csrf", &csrf), ("on", "1")]).await.location(), "/settings");
    assert_eq!(app.count("SELECT count(*) FROM users WHERE id = $1 AND frames_on", uid).await, 0);

    app.exec("UPDATE users SET role = 'admin'").await;
    assert!(b.get("/settings").await.body.contains("/settings/frames"));
    let on = b.post("/settings/frames", &[("csrf", &csrf), ("on", "1")]).await;
    assert_eq!((on.status, on.location()), (StatusCode::SEE_OTHER, "/settings?done=frames_on#frames".to_string()));
    assert_eq!(ask().await.json(), json!({ "on": true, "apps": [], "share": [], "want": [] }));
    b.post("/settings/frames", &[("csrf", &csrf), ("apps", " SolveSpace.exe\nbad/name\nclip studio\n")]).await;
    assert_eq!(ask().await.json(), json!({ "on": true, "apps": ["solvespace", "clip-studio"], "share": [], "want": [] }));
    assert!(b.get("/settings").await.body.contains("clip-studio"));

    app.exec("UPDATE users SET role = 'user'").await;
    assert_eq!(ask().await.json(), off, "out of the flag's audience");
    app.exec("INSERT INTO flags (name, audience) VALUES ('frames', 'everyone')").await;
    assert_eq!(ask().await.json(), json!({ "on": true, "apps": ["solvespace", "clip-studio"], "share": [], "want": [] }));

    let export: Value = b.get("/settings/export").await.json();
    assert_eq!((&export["profile"]["frames_on"], &export["profile"]["frame_apps"]), (&json!(true), &json!(["solvespace", "clip-studio"])));

    b.post("/settings/frames", &[("csrf", &csrf), ("on", "0")]).await;
    assert_eq!(ask().await.json(), off);
    app.exec("UPDATE flags SET audience = 'off' WHERE name = 'frames'").await;
    b.post("/settings/frames", &[("csrf", &csrf), ("on", "1")]).await;
    assert_eq!(ask().await.json(), off, "the flag off wins");
    app.finish().await;
}

#[tokio::test]
async fn frame_events_are_kept_and_change_no_time() {
    let app = TestApp::new().await;
    let mut b = app.browser();
    b.sign_in("Ada Lovelace", "ada@example.com").await;
    let uid = user_id(&app, "ada").await;
    let laptop = b.pair("laptop").await;
    let t = now() - 3600.0;
    let mut chain = Chain::default();
    chain.editing("ada/site", t, t + 600.0);
    let plain = chain.take();
    assert_eq!(upload(&app, &laptop, plain).await.status, StatusCode::OK);
    let before = day_seconds(&app, uid).await;
    assert!(!before.is_empty());
    for i in 0..20 {
        let picture = (i % 2 == 0).then(|| "ab".repeat(32));
        chain.push(t + 700.0 + i as f64 * 30.0, None, Kind::Frame { app: "blender".into(), change: Some(0.25), picture, front: None, pointer: None });
    }
    assert_eq!(upload(&app, &laptop, chain.take()).await.status, StatusCode::OK);
    assert_eq!(app.count("SELECT count(*) FROM events e JOIN devices d ON d.id = e.device_id WHERE d.user_id = $1 AND e.kind = 'frame'", uid).await, 20);
    assert_eq!(day_seconds(&app, uid).await, before);
    app.finish().await;
}

#[tokio::test]
async fn old_frame_edits_past_the_rewind_allowance_are_counted_later() {
    let app = TestApp::new().await;
    let mut b = app.browser();
    b.sign_in("Ada Lovelace", "ada@example.com").await;
    let uid = user_id(&app, "ada").await;
    let laptop = b.pair("laptop").await;
    let (t, old) = (now() - 600.0, now() - 20.0 * 86_400.0);
    let waiting = "SELECT count(*) FROM devices WHERE user_id = $1 AND recount_from IS NOT NULL";
    let mut chain = Chain::default();
    chain.editing("ada/art", t, t + 300.0);
    assert_eq!(upload(&app, &laptop, chain.take()).await.status, StatusCode::OK);
    for i in 0..5 {
        let picture = format!("{i:064x}");
        chain.push(t + 310.0 + f64::from(i), None, Kind::FrameDeleted { picture, at: old + f64::from(i) * 60.0 });
        let res = upload(&app, &laptop, chain.take()).await;
        assert_eq!(res.status, StatusCode::OK, "edit {i} isn't held up: {}", res.body);
        assert_eq!(app.count(waiting, uid).await, i64::from(i >= 3), "the first three spend the allowance");
    }
    chain.push(old, Some("ada/art"), Kind::Focus { class: kairos_core::event::Class::Editor, app: None, testing: None, editor: None });
    assert_eq!(upload(&app, &laptop, chain.take()).await.status, StatusCode::TOO_MANY_REQUESTS, "other old events still wait");

    assert_eq!(kairos_server::credit::recount_later(&app.st).await.unwrap(), 1);
    assert_eq!(app.count(waiting, uid).await, 0);
    assert_eq!(kairos_server::credit::recount_later(&app.st).await.unwrap(), 0);
    app.finish().await;
}
