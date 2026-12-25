mod common;

use axum::http::{header, Method, StatusCode};
use common::{upload, user_id, Browser, Chain, Resp, TestApp};
use kairos_core::event::{Class, Kind};
use kairos_server::accounts;
use serde_json::Value;

// 2026-06-01T00:00:00Z. Ada lives in Asia/Kolkata, so her June 2 starts at 18:30 UTC on June 1.
const D: f64 = 1_780_272_000.0;
const SHA: &str = "abc1234def5678abc1234def5678abc1234def56";

fn local(day: f64, h: f64, m: f64) -> f64 {
    D + 18.5 * 3600.0 + day * 86_400.0 + h * 3600.0 + m * 60.0
}

async fn person<'a>(app: &'a TestApp, name: &str, role: &str) -> Browser<'a> {
    let mut b = app.browser();
    let username = name.to_lowercase();
    b.sign_in(name, &format!("{username}@example.com")).await;
    if role != "user" {
        accounts::grant(&app.st.pool, None, &username, role, "test").await.unwrap();
    }
    b
}

async fn seed(app: &TestApp) -> Browser<'_> {
    let mut ada = person(app, "Ada", "user").await;
    app.exec("UPDATE users SET timezone = 'Asia/Kolkata' WHERE username = 'ada'").await;

    let laptop = ada.pair("ada-laptop").await;
    let mut c = Chain::default();
    c.push(local(0.0, 9.0, 0.0), None, Kind::Backends { focus: "x11".into(), idle: "xprintidle".into(), focus_error: None, idle_error: None });
    c.editing("ada/site", local(0.0, 10.0, 0.0), local(0.0, 11.0, 0.0));
    c.push(local(0.0, 11.0, 5.0), Some("ada/site"), Kind::Commit { sha: SHA.into(), files: 3, added: 40, removed: 2, authored: None, committed: None, via: None, changes: vec![], replaces: None, not_before: None });
    c.editing("ada/other", local(0.0, 14.0, 0.0), local(0.0, 14.0, 30.0));
    c.push(local(0.0, 16.0, 0.0), None, Kind::Focus { class: Class::Editor, app: None, testing: None, editor: None });
    for i in 1..=10 {
        c.push(local(0.0, 16.0, i as f64), None, Kind::Present { input: None, keys: None, injected: None });
    }
    c.editing("ada/site", local(1.0, 23.0, 30.0), local(2.0, 0.0, 30.0));
    assert_eq!(upload(app, &laptop, c.take()).await.status, StatusCode::OK);

    let desktop = ada.pair("ada-desktop").await;
    let mut c = Chain::default();
    c.push(local(1.0, 8.0, 0.0), None, Kind::Backends { focus: "none".into(), idle: "none".into(), focus_error: None, idle_error: None });
    c.editing("ada/site", local(1.0, 9.0, 0.0), local(1.0, 9.0, 20.0));
    assert_eq!(upload(app, &desktop, c.take()).await.status, StatusCode::OK);

    app.exec("UPDATE projects SET hidden = true WHERE id = 'ada/other'").await;
    ada
}

fn ok(r: &Resp) -> &str {
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    &r.body
}

async fn audit_rows(app: &TestApp, action: &str) -> Vec<(Option<i64>, Option<i64>, Value)> {
    let c = app.st.pool.get().await.unwrap();
    c.query("SELECT actor_id, target_user_id, detail FROM audit_log WHERE action = $1 ORDER BY id", &[&action])
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect()
}

async fn create_program(b: &mut Browser<'_>, csrf: &str, slug: &str) -> Resp {
    b.post("/admin/programs", &[("csrf", csrf), ("slug", slug), ("name", "Stardance")]).await
}

#[tokio::test]
async fn the_review_pages_are_gone() {
    let app = TestApp::new().await;
    let mut ada = person(&app, "Ada", "user").await;
    let mut rev = person(&app, "Rev", "reviewer").await;
    let mut boss = person(&app, "Boss", "admin").await;
    for b in [&mut ada, &mut rev, &mut boss] {
        for path in ["/review", "/review/@ada", "/review/@ada/github"] {
            assert_eq!(b.get(path).await.status, StatusCode::NOT_FOUND, "{path}");
        }
        assert!(!ok(&b.get("/me").await).contains("href=\"/review\""));
    }
    assert!(!ok(&rev.get("/me").await).contains("href=\"/admin\""));
    app.finish().await;
}

#[tokio::test]
async fn public_pages_never_mention_review_or_signals() {
    let app = TestApp::new().await;
    let mut ada = seed(&app).await;
    let mut visitor = app.browser();
    for path in ["/", "/me", "/@ada", "/@ada/p/ada/site", "/leaderboards", "/extension", "/docs", "/settings"] {
        for (who, b) in [("ada", &mut ada), ("visitor", &mut visitor)] {
            let r = b.get(path).await;
            if r.status != StatusCode::OK {
                continue;
            }
            let lower = r.body.to_lowercase();
            for word in ["signal", "/review", "suspicious", "reviewer"] {
                assert!(!lower.contains(word), "{path} for {who} mentions {word}");
            }
        }
    }
    app.finish().await;
}

#[tokio::test]
async fn admins_manage_program_keys_in_the_browser() {
    let app = TestApp::new().await;
    person(&app, "Ada", "user").await;
    let mut rev = person(&app, "Rev", "reviewer").await;
    let mut boss = person(&app, "Boss", "admin").await;
    let boss_id = user_id(&app, "boss").await;
    let csrf = boss.get("/admin").await.csrf();
    let rev_csrf = rev.csrf().await;

    assert_eq!(create_program(&mut rev, &rev_csrf, "stardance").await.status, StatusCode::NOT_FOUND);
    assert_eq!(create_program(&mut boss, "00", "stardance").await.status, StatusCode::FORBIDDEN);
    let bad = create_program(&mut boss, &csrf, "Star Dance").await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    assert!(bad.body.contains("lowercase letters"), "{}", bad.body);
    let made = create_program(&mut boss, &csrf, "stardance").await;
    assert_eq!((made.status, made.location().as_str()), (StatusCode::SEE_OTHER, "/admin#programs"));
    assert!(create_program(&mut boss, &csrf, "stardance").await.body.contains("already exists"));

    let res = boss.post("/admin/programs/key", &[("csrf", &csrf), ("slug", "stardance"), ("name", "site")]).await;
    assert_eq!(res.headers[header::CACHE_CONTROL], "no-store");
    let key = ok(&res).split("<div class=\"cmd\"><code>").nth(1).unwrap().split("</code>").next().unwrap().to_string();
    assert!(key.starts_with("kp_") && key.len() > 40, "{key}");
    assert_eq!(rev.post("/admin/programs/key", &[("csrf", &rev_csrf), ("slug", "stardance")]).await.status, StatusCode::NOT_FOUND);
    assert_eq!(boss.post("/admin/programs/key", &[("csrf", &csrf), ("slug", "nope")]).await.status, StatusCode::BAD_REQUEST);

    let lookup = "/api/v1/users/lookup_email/ada@example.com";
    assert_eq!(app.api(Method::GET, lookup, None, Some(&key)).await.status, StatusCode::OK);
    let admin = boss.get("/admin").await;
    let prefix = &key[..11];
    assert!(ok(&admin).contains("Stardance") && admin.body.contains(prefix) && !admin.body.contains(&key));

    assert_eq!(rev.post("/admin/programs/revoke", &[("csrf", &rev_csrf), ("prefix", prefix)]).await.status, StatusCode::NOT_FOUND);
    let gone = boss.post("/admin/programs/revoke", &[("csrf", &csrf), ("prefix", prefix)]).await;
    assert_eq!((gone.status, gone.location().as_str()), (StatusCode::SEE_OTHER, "/admin#programs"));
    assert_eq!(app.api(Method::GET, lookup, None, Some(&key)).await.status, StatusCode::UNAUTHORIZED);
    assert!(ok(&boss.get("/admin").await).contains("revoked"));

    for action in ["program.create", "program.key_create", "program.key_revoke"] {
        let rows = audit_rows(&app, action).await;
        assert_eq!(rows.len(), 1, "{action}");
        assert_eq!((rows[0].0, rows[0].2["via"].as_str()), (Some(boss_id), Some("admin")), "{action}");
    }
    app.finish().await;
}

fn beat(at: f64, path: Option<&str>) -> Kind {
    Kind::Heartbeat {
        at,
        editor: Some("vscode".into()),
        language: Some("Rust".into()),
        category: Some("coding".into()),
        path: path.map(String::from),
        write: false,
        ai_lines: None,
        human_lines: None,
        cursor: None,
    }
}

#[tokio::test]
async fn editor_heartbeats_from_a_device_are_stored_and_credit_nothing() {
    let app = TestApp::new().await;
    let mut ada = person(&app, "Ada", "user").await;
    app.exec("UPDATE users SET timezone = 'Asia/Kolkata' WHERE username = 'ada'").await;
    let laptop = ada.pair("ada-laptop").await;
    let mut c = Chain::default();
    c.editing("ada/site", local(0.0, 10.0, 0.0), local(0.0, 10.0, 30.0));
    assert_eq!(upload(&app, &laptop, c.take()).await.status, StatusCode::OK);
    let uid = user_id(&app, "ada").await;
    let credited = app.count("SELECT COALESCE(sum(seconds), 0)::int8 FROM user_days WHERE user_id = $1", uid).await;

    // Five heartbeats a minute apart, one the plugin queued while kairosd was down, and two that can't be stored.
    // Hackatime counts every gap up to two minutes: four between the five and two for the gap before them.
    let t = local(0.0, 12.0, 0.0);
    for i in 0..5 {
        c.push(t + 120.0 + 60.0 * i as f64, Some("ada/site"), beat(t + 60.0 * i as f64, Some("src/main.rs")));
    }
    c.push(t + 3600.0, None, beat(t - 7200.0, None));
    c.push(t + 3601.0, Some("ada/site"), beat(f64::MAX, Some("src/main.rs")));
    c.push(t + 3602.0, Some("ada/site"), beat(-1.0, None));
    assert_eq!(upload(&app, &laptop, c.take()).await.status, StatusCode::OK);

    assert_eq!(app.count("SELECT count(*) FROM heartbeats WHERE user_id = $1", uid).await, 6);
    assert_eq!(app.count("SELECT count(*) FROM heartbeats WHERE user_id = $1 AND project = 'ada/site' AND editor = 'vscode'", uid).await, 5);
    assert_eq!(app.count("SELECT count(*) FROM events WHERE kind = 'heartbeat' AND device_id IN (SELECT id FROM devices WHERE user_id = $1)", uid).await, 8);
    let after = app.count("SELECT COALESCE(sum(seconds), 0)::int8 FROM user_days WHERE user_id = $1", uid).await;
    assert_eq!(after, credited, "heartbeats are never credited");
    app.finish().await;
}
