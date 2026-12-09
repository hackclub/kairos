mod common;

use axum::http::StatusCode;
use common::{user_id, TestApp};
use kairos_server::accounts;
use kairos_server::auth::User;
use kairos_server::flags::{self, Audience, Flag};
use serde_json::{json, Value};

async fn role_of(app: &TestApp, name: &str) -> String {
    let c = app.st.pool.get().await.unwrap();
    c.query_one("SELECT role FROM users WHERE username = $1", &[&name]).await.unwrap().get(0)
}

async fn flag_rows(app: &TestApp) -> Vec<(String, String)> {
    let c = app.st.pool.get().await.unwrap();
    c.query("SELECT name, audience FROM flags ORDER BY name", &[]).await.unwrap().iter().map(|r| (r.get(0), r.get(1))).collect()
}

async fn audit_rows(app: &TestApp) -> Vec<(Option<i64>, Value)> {
    let c = app.st.pool.get().await.unwrap();
    c.query("SELECT actor_id, detail FROM audit_log WHERE action = 'flag.set' ORDER BY id", &[]).await.unwrap().iter().map(|r| (r.get(0), r.get(1))).collect()
}

#[tokio::test]
async fn a_flag_with_no_row_uses_its_default_and_unknown_rows_are_ignored() {
    let app = TestApp::new().await;
    assert_eq!(flags::audience(&app.st.pool, Flag::HackatimeSync).await.unwrap(), Audience::Admins);
    app.exec("INSERT INTO flags (name, audience) VALUES ('retired_thing', 'everyone')").await;
    let all = flags::all(&app.st.pool).await.unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!((all[0].flag, all[0].audience, all[0].by.as_deref(), all[0].at.as_deref()), (Flag::HackatimeSync, Audience::Admins, None, None));
    assert!(app.st.pool.get().await.unwrap().execute("INSERT INTO flags (name, audience) VALUES ('x', 'nobody')", &[]).await.is_err());
    app.finish().await;
}

#[tokio::test]
async fn the_flags_page_is_for_superadmins_only() {
    let app = TestApp::new().await;
    let mut ada = app.browser();
    ada.sign_in("Ada Lovelace", "ada@example.com").await;
    let mut bea = app.browser();
    bea.sign_in("Bea Hacker", "bea@example.com").await;
    accounts::grant(&app.st.pool, None, "ada", "admin", "cli").await.unwrap();

    assert_eq!(bea.get("/admin/flags").await.status, StatusCode::NOT_FOUND);
    assert_eq!(ada.get("/admin/flags").await.status, StatusCode::NOT_FOUND);
    let admin_page = ada.get("/admin").await;
    assert_eq!(admin_page.status, StatusCode::OK);
    assert!(!admin_page.body.contains("/admin/flags"), "admins are not shown the link");

    let csrf = ada.csrf().await;
    let refused = ada.post("/admin/flags", &[("csrf", &csrf), ("name", "hackatime_sync"), ("audience", "everyone")]).await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND);
    assert!(flag_rows(&app).await.is_empty());
    assert!(audit_rows(&app).await.is_empty());

    accounts::grant(&app.st.pool, None, "ada", "superadmin", "cli").await.unwrap();
    assert!(ada.get("/admin").await.body.contains("/admin/flags"));
    let page = ada.get("/admin/flags").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("Hackatime sync") && page.body.contains("default"), "{}", page.body);

    assert_eq!(ada.post("/admin/flags", &[("csrf", "00"), ("name", "hackatime_sync"), ("audience", "everyone")]).await.status, StatusCode::FORBIDDEN);
    for (name, audience) in [("nope", "everyone"), ("hackatime_sync", "nobody")] {
        let bad = ada.post("/admin/flags", &[("csrf", &csrf), ("name", name), ("audience", audience)]).await;
        assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    }
    assert!(flag_rows(&app).await.is_empty());

    let ok = ada.post("/admin/flags", &[("csrf", &csrf), ("name", "hackatime_sync"), ("audience", "everyone")]).await;
    assert_eq!(ok.status, StatusCode::SEE_OTHER, "{}", ok.body);
    assert_eq!(flag_rows(&app).await, vec![("hackatime_sync".to_string(), "everyone".to_string())]);
    let ada_id = user_id(&app, "ada").await;
    assert_eq!(audit_rows(&app).await, vec![(Some(ada_id), json!({ "flag": "hackatime_sync", "from": "admins", "to": "everyone" }))]);
    let page = ada.get("/admin/flags").await;
    assert!(page.body.contains("by ada") && page.body.contains("<option value=\"everyone\" selected>"), "{}", page.body);

    ada.post("/admin/flags", &[("csrf", &csrf), ("name", "hackatime_sync"), ("audience", "off")]).await;
    assert_eq!(flag_rows(&app).await, vec![("hackatime_sync".to_string(), "off".to_string())], "one row per flag");
    assert_eq!(audit_rows(&app).await.len(), 2);
    app.finish().await;
}

#[tokio::test]
async fn flags_set_refuses_anyone_but_a_superadmin() {
    let app = TestApp::new().await;
    let mut ada = app.browser();
    ada.sign_in("Ada Lovelace", "ada@example.com").await;
    accounts::grant(&app.st.pool, None, "ada", "admin", "cli").await.unwrap();
    let user = User {
        id: user_id(&app, "ada").await,
        username: "ada".into(),
        display_name: None,
        role: "admin".into(),
        is_public: true,
        show_ai_tools: true,
        timezone: "UTC".into(),
    };
    assert!(flags::set(&app.st.pool, &user, Flag::HackatimeSync, Audience::Everyone).await.is_err());
    assert!(flag_rows(&app).await.is_empty());
    app.finish().await;
}

#[tokio::test]
async fn the_admin_page_cannot_grant_or_change_a_superadmin() {
    let app = TestApp::new().await;
    let mut ada = app.browser();
    ada.sign_in("Ada Lovelace", "ada@example.com").await;
    let mut bea = app.browser();
    bea.sign_in("Bea Hacker", "bea@example.com").await;
    let mut cy = app.browser();
    cy.sign_in("Cy Young", "cy@example.com").await;
    accounts::grant(&app.st.pool, None, "ada", "admin", "cli").await.unwrap();
    accounts::grant(&app.st.pool, None, "bea", "superadmin", "cli").await.unwrap();
    assert_eq!(role_of(&app, "bea").await, "superadmin", "the CLI grants it");

    let page = ada.get("/admin?q=cy").await;
    assert!(!page.body.contains("<option>superadmin</option>"), "{}", page.body);
    let csrf = page.csrf();
    let grant = ada.post("/admin/role", &[("csrf", &csrf), ("username", "cy"), ("role", "superadmin")]).await;
    assert_eq!(grant.status, StatusCode::BAD_REQUEST, "{}", grant.body);
    assert_eq!(role_of(&app, "cy").await, "user");

    let demote = ada.post("/admin/role", &[("csrf", &csrf), ("username", "bea"), ("role", "user")]).await;
    assert_eq!(demote.status, StatusCode::BAD_REQUEST, "{}", demote.body);
    assert_eq!(role_of(&app, "bea").await, "superadmin");

    let bea_csrf = bea.csrf().await;
    let other = bea.post("/admin/role", &[("csrf", &bea_csrf), ("username", "cy"), ("role", "superadmin")]).await;
    assert_eq!(other.status, StatusCode::BAD_REQUEST, "superadmins use the CLI too: {}", other.body);
    assert_eq!(role_of(&app, "cy").await, "user");
    let ada_row = bea.post("/admin/role", &[("csrf", &bea_csrf), ("username", "ada"), ("role", "reviewer")]).await;
    assert_eq!(ada_row.status, StatusCode::SEE_OTHER, "a superadmin still manages the other roles");
    assert_eq!(role_of(&app, "ada").await, "reviewer");

    accounts::grant(&app.st.pool, None, "bea", "admin", "cli").await.unwrap();
    assert_eq!(role_of(&app, "bea").await, "admin", "and the CLI takes it away");
    app.finish().await;
}

#[tokio::test]
async fn a_superadmin_does_everything_an_admin_does() {
    let app = TestApp::new().await;
    let mut ada = app.browser();
    ada.sign_in("Ada Lovelace", "ada@example.com").await;
    accounts::grant(&app.st.pool, None, "ada", "superadmin", "cli").await.unwrap();
    let admin = ada.get("/admin").await;
    assert_eq!(admin.status, StatusCode::OK, "{}", admin.body);
    assert!(admin.body.contains("href=\"/admin\">Admin</a>"), "the nav shows Admin");
    assert_eq!(ada.get("/review").await.status, StatusCode::OK);
    assert!(accounts::may_set_trust("superadmin", "banned", "trusted"));
    app.finish().await;
}
