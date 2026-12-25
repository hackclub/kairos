mod common;

use axum::http::{Method, StatusCode};
use common::{upload, user_id, Chain, TestApp};
use serde_json::{json, Value};

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64()
}

fn label(event: &Value, go: bool, question: bool) -> Value {
    json!({ "hash": event["hash"], "ts": event["ts"], "harness": event["harness"], "project": event["project"], "v": 1, "go": go, "question": question })
}

async fn send(app: &TestApp, token: &str, labels: Vec<Value>) -> Value {
    let r = app.api(Method::POST, "/api/v1/labels", Some(json!({ "labels": labels })), Some(token)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    r.json()
}

async fn shown(app: &TestApp, uid: i64) -> Vec<String> {
    let c = app.st.pool.get().await.unwrap();
    kairos_server::labels::view(&c, uid, true).await.unwrap().stats.into_iter().map(|s| s.value).collect()
}

#[tokio::test]
async fn each_uploaded_prompt_counts_once_and_only_while_on() {
    let app = TestApp::new().await;
    let mut b = app.browser();
    b.sign_in("Ada Lovelace", "ada@example.com").await;
    let uid = user_id(&app, "ada").await;
    let laptop = b.pair("laptop").await;
    let desktop = b.pair("desktop").await;
    let t = now() - 3600.0;

    let mut chain = Chain::default();
    for i in 0..3 {
        chain.prompt(t + i as f64 * 60.0, Some("ada/site"), "claude-code");
    }
    let prompts = chain.take();
    assert_eq!(upload(&app, &laptop, prompts.clone()).await.status, StatusCode::OK);
    // The desktop reads a copy of the same session, so the first prompt comes again with a hash of its own.
    let mut copy = Chain::default();
    copy.prompt(t, Some("ada/site"), "claude-code");
    let copied = copy.take();
    assert_eq!(upload(&app, &desktop, copied.clone()).await.status, StatusCode::OK);
    let never_uploaded = json!({ "hash": "abc123", "ts": t + 600.0, "harness": "claude-code", "project": "ada/site", "v": 1, "go": false, "question": true });

    assert_eq!(app.api(Method::GET, "/api/v1/labels", None, Some(&laptop)).await.json(), json!({ "on": false, "godot_addon_on": true, "remote_on": false }));
    assert_eq!(send(&app, &laptop, vec![label(&prompts[0], false, true)]).await, json!({ "on": false, "godot_addon_on": true, "remote_on": false }));
    assert_eq!(app.count("SELECT count(*) FROM prompt_labels WHERE user_id = $1", uid).await, 0);

    let csrf = b.csrf().await;
    let on = b.post("/settings/labels", &[("csrf", &csrf), ("on", "1")]).await;
    assert_eq!((on.status, on.location()), (StatusCode::SEE_OTHER, "/settings?done=labels_on#labels".to_string()));
    assert_eq!(app.api(Method::GET, "/api/v1/labels", None, Some(&laptop)).await.json(), json!({ "on": true, "godot_addon_on": true, "remote_on": false }));
    let mine = vec![label(&prompts[0], false, true), label(&prompts[1], true, false), label(&prompts[2], false, false), never_uploaded];
    assert_eq!(send(&app, &laptop, mine.clone()).await, json!({ "on": true, "godot_addon_on": true, "remote_on": false }));
    assert_eq!(send(&app, &laptop, mine).await, json!({ "on": true, "godot_addon_on": true, "remote_on": false }), "a resend changes nothing");
    assert_eq!(send(&app, &desktop, vec![label(&copied[0], false, true)]).await, json!({ "on": true, "godot_addon_on": true, "remote_on": false }));
    assert_eq!(app.count("SELECT count(*) FROM prompt_labels WHERE user_id = $1", uid).await, 5);
    assert_eq!(shown(&app, uid).await, ["3", "33% or more", "33% or more"]);
    assert!(b.get("/me").await.body.contains("33% or more"));

    let export: Value = b.get("/settings/export").await.json();
    assert_eq!(export["profile"]["labels_on"], true);
    assert_eq!(export["profile"]["godot_addon_on"], true);
    assert_eq!(export["prompt_labels"].as_array().map(Vec::len), Some(5));

    b.post("/settings/labels", &[("csrf", &csrf), ("on", "0")]).await;
    assert_eq!(send(&app, &laptop, vec![]).await, json!({ "on": false, "godot_addon_on": true, "remote_on": false }));
    assert_eq!(shown(&app, uid).await, ["3", "33% or more", "33% or more"], "turning off keeps what was sent");
    app.finish().await;
}

#[tokio::test]
async fn godot_addon_defaults_on_and_round_trips_through_device_poll() {
    let app = TestApp::new().await;
    let mut b = app.browser();
    b.sign_in("Ada Lovelace", "ada@example.com").await;
    let laptop = b.pair("laptop").await;

    assert_eq!(app.api(Method::GET, "/api/v1/labels", None, Some(&laptop)).await.json(), json!({ "on": false, "godot_addon_on": true, "remote_on": false }));
    let page = b.get("/settings").await.body;
    assert!(page.contains("id=\"godot-addon\"") && page.contains("/settings/godot-addon"));

    let csrf = b.csrf().await;
    let off = b.post("/settings/godot-addon", &[("csrf", &csrf), ("on", "0")]).await;
    assert_eq!((off.status, off.location()), (StatusCode::SEE_OTHER, "/settings?done=godot_addon_off#godot-addon".to_string()));
    assert_eq!(app.api(Method::GET, "/api/v1/labels", None, Some(&laptop)).await.json(), json!({ "on": false, "godot_addon_on": false, "remote_on": false }));
    assert_eq!(send(&app, &laptop, vec![]).await, json!({ "on": false, "godot_addon_on": false, "remote_on": false }));
    let export: Value = b.get("/settings/export").await.json();
    assert_eq!(export["profile"]["godot_addon_on"], false);

    let on = b.post("/settings/godot-addon", &[("csrf", &csrf), ("on", "1")]).await;
    assert_eq!((on.status, on.location()), (StatusCode::SEE_OTHER, "/settings?done=godot_addon_on#godot-addon".to_string()));
    assert_eq!(app.api(Method::GET, "/api/v1/labels", None, Some(&laptop)).await.json(), json!({ "on": false, "godot_addon_on": true, "remote_on": false }));
    app.finish().await;
}

#[tokio::test]
async fn servers_are_off_until_turned_on_and_devices_follow() {
    let app = TestApp::new().await;
    let mut b = app.browser();
    b.sign_in("Ada Lovelace", "ada@example.com").await;
    let laptop = b.pair("laptop").await;
    let mut now = false;
    for (on, done) in [("0", "servers_off"), ("1", "servers_on"), ("0", "servers_off")] {
        assert_eq!(app.api(Method::GET, "/api/v1/labels", None, Some(&laptop)).await.json()["remote_on"], now);
        assert_eq!(b.get("/settings").await.body.contains("kairos remote remove"), now);
        let csrf = b.csrf().await;
        let set = b.post("/settings/servers", &[("csrf", &csrf), ("on", on)]).await;
        assert_eq!((set.status, set.location()), (StatusCode::SEE_OTHER, format!("/settings?done={done}#servers")));
        now = on == "1";
        let export: Value = b.get("/settings/export").await.json();
        assert_eq!(export["profile"]["remote_on"], now);
    }
    app.finish().await;
}

#[tokio::test]
async fn labels_inside_an_uploaded_event_are_not_stored() {
    let app = TestApp::new().await;
    let mut b = app.browser();
    b.sign_in("Ada Lovelace", "ada@example.com").await;
    let laptop = b.pair("laptop").await;

    let mut chain = Chain::default();
    chain.prompt(now() - 3600.0, Some("ada/site"), "claude-code");
    let mut event = chain.take().remove(0);
    event.as_object_mut().unwrap().remove("hash");
    event["shape"] = json!({ "lines": 1, "labels": { "v": 1, "go": false, "question": true, "preview": "why is my secret plan failing?" } });
    let hash = blake3::hash(format!("{}{event}", event["prev"].as_str().unwrap()).as_bytes()).to_hex().to_string();
    event["hash"] = json!(hash);

    let r = upload(&app, &laptop, vec![event]).await;
    assert_eq!((r.status, r.json()["accepted"].as_i64(), r.json()["last_hash"].as_str()), (StatusCode::OK, Some(1), Some(hash.as_str())), "{}", r.body);
    let c = app.st.pool.get().await.unwrap();
    let body: String = c.query_one("SELECT body::text FROM events", &[]).await.unwrap().get(0);
    assert!(!body.contains("labels") && !body.contains("secret plan"), "{body}");
    assert!(body.contains("lines"), "the rest of the shape stays: {body}");
}
