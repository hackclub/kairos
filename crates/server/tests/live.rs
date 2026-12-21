mod common;

use std::time::Duration;

use axum::http::{header, StatusCode};
use chrono::Days;
use common::{day_seconds, upload, user_id, Chain, Events, TestApp};
use kairos_core::event::Kind;
use kairos_server::api::stats::user_by_name;
use kairos_server::credit::{day_start, local_day};
use kairos_server::live::{self, day_label};
use kairos_server::util::{now, short};

const WAIT: Duration = Duration::from_secs(5);

#[tokio::test]
async fn the_stream_needs_a_session() {
    let app = TestApp::new().await;
    let mut b = app.browser();
    let res = b.get("/me/live").await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);
    app.finish().await;
}

#[tokio::test]
async fn an_upload_pushes_fresh_totals_to_open_dashboards() {
    let app = TestApp::new().await;
    let mut b = app.browser();
    b.sign_in("Ada Lovelace", "ada@example.com").await;
    let token = b.pair("laptop").await;

    let res = b.open("/me/live").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[header::CONTENT_TYPE], "text/event-stream");
    assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
    assert!(res.headers()[header::CONTENT_SECURITY_POLICY].to_str().unwrap().contains("script-src 'self' 'nonce-"));
    let mut events = Events::new(res);

    let (name, data) = events.next(WAIT).await.expect("a snapshot on connect");
    assert_eq!(name, "snapshot");
    let first: serde_json::Value = serde_json::from_str(&data).unwrap();
    assert_eq!(first["week"], "0m");
    assert_eq!(first["bars"].as_array().unwrap().len(), 7);

    let t = now();
    let mut chain = Chain::default();
    chain.editing("ada/site", t - 1800.0, t - 300.0);
    assert_eq!(upload(&app, &token, chain.take()).await.status, StatusCode::OK);

    let pushed = events.json(WAIT).await.expect("a snapshot after the upload");
    let uid = user_id(&app, "ada").await;
    let total: f64 = day_seconds(&app, uid).await.iter().filter(|r| r.2 != "agent").map(|r| r.3).sum();
    assert!(total >= 1400.0, "{total}");
    assert_eq!(pushed["week"], short(total));
    app.finish().await;
}

#[tokio::test]
async fn other_users_do_not_see_the_update() {
    let app = TestApp::new().await;
    let mut ada = app.browser();
    ada.sign_in("Ada Lovelace", "ada@example.com").await;
    let token = ada.pair("laptop").await;
    let mut bob = app.browser();
    bob.sign_in("Bob Builder", "bob@example.com").await;
    let mut bobs = Events::new(bob.open("/me/live").await);
    assert!(bobs.next(WAIT).await.is_some());

    let t = now();
    let mut chain = Chain::default();
    chain.editing("ada/site", t - 1800.0, t - 300.0);
    assert_eq!(upload(&app, &token, chain.take()).await.status, StatusCode::OK);
    assert!(bobs.next(Duration::from_millis(600)).await.is_none());
    app.finish().await;
}

#[tokio::test]
async fn a_user_can_keep_three_streams_open() {
    let app = TestApp::new().await;
    let mut b = app.browser();
    b.sign_in("Ada Lovelace", "ada@example.com").await;
    let uid = user_id(&app, "ada").await;

    let mut open = Vec::new();
    for _ in 0..3 {
        let res = b.open("/me/live").await;
        assert_eq!(res.status(), StatusCode::OK);
        open.push(res);
    }
    assert_eq!(app.st.live.streams(uid), 3);
    let fourth = b.open("/me/live").await;
    assert_eq!(fourth.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(app.st.live.streams(uid), 3);

    let mut other = app.browser();
    other.sign_in("Bob Builder", "bob@example.com").await;
    assert_eq!(other.open("/me/live").await.status(), StatusCode::OK);

    drop(open.pop());
    assert_eq!(app.st.live.streams(uid), 2);
    assert_eq!(b.open("/me/live").await.status(), StatusCode::OK);
    drop(open);
    drop(fourth);
    app.finish().await;
}

fn snap_of(html: &str) -> serde_json::Value {
    let start = html.find("id=\"snap\"").expect("page has snapshot script");
    let after = &html[start..];
    let body = after.split_once('>').expect("script open tag").1;
    let json = body.split_once("</script>").expect("script close tag").0;
    serde_json::from_str(json).expect("snapshot is valid json")
}

#[tokio::test]
async fn a_picked_past_day_shows_only_that_days_spans_in_the_users_zone() {
    let app = TestApp::new().await;
    let mut ada = app.browser();
    ada.sign_in("Ada Lovelace", "ada@example.com").await;
    let token = ada.pair("laptop").await;
    app.exec("UPDATE users SET timezone = 'Asia/Kolkata' WHERE username = 'ada'").await;

    let tz = chrono_tz::Asia::Kolkata;
    let today = local_day(tz, now());
    let yesterday = today.checked_sub_days(Days::new(1)).unwrap();
    let two_ago = today.checked_sub_days(Days::new(2)).unwrap();
    let y0 = day_start(tz, yesterday);
    let d0 = day_start(tz, two_ago);

    let mut chain = Chain::default();
    chain.editing("ada/site", d0 + 12.0 * 3600.0, d0 + 12.5 * 3600.0);
    chain.editing("ada/site", d0 + 23.5 * 3600.0, y0 + 0.5 * 3600.0);
    chain.editing("ada/secret", y0 + 10.0 * 3600.0, y0 + 11.0 * 3600.0);
    chain.prompt(y0 + 14.0 * 3600.0, Some("ada/site"), "claude-code");
    chain.push_from(y0 + 14.0 * 3600.0 + 5.0, Some("ada/site"), "claude-code", Kind::AgentStart { session: "s1".into() });
    chain.reply(y0 + 14.0 * 3600.0 + 1200.0, Some("ada/site"), "claude-code");
    assert_eq!(upload(&app, &token, chain.take()).await.status, StatusCode::OK);
    app.exec("UPDATE projects SET hidden = true WHERE id = 'ada/secret'").await;

    let uid = user_id(&app, "ada").await;
    let y_iso = yesterday.to_string();
    let d_iso = two_ago.to_string();
    let rows = day_seconds(&app, uid).await;
    let y_total: f64 = rows.iter().filter(|r| r.0 == y_iso && r.2 != "agent").map(|r| r.3).sum();
    let y_agent: f64 = rows.iter().filter(|r| r.0 == y_iso && r.2 == "agent").map(|r| r.3).sum();
    assert!(y_total > 3600.0, "{y_total}");
    assert!(y_agent > 600.0, "{y_agent}");

    let page = ada.get(&format!("/me?from={y_iso}&to={y_iso}")).await;
    assert_eq!(page.status, StatusCode::OK);
    let snap = snap_of(&page.body);
    let label = day_label(yesterday, today);
    let total = short(y_total);
    let agent = short(y_agent);
    assert_eq!(snap["day_start"].as_f64().unwrap(), y0);
    assert_eq!(snap["day"]["date"], y_iso);
    assert_eq!(snap["day"]["label"], label);
    assert_eq!(snap["day"]["total"], total);
    assert_eq!(snap["day"]["agent"], agent);
    assert!(page.body.contains(&format!("id=\"dial-b\">{total}</b>")), "{}", page.body);
    assert!(page.body.contains(&format!("id=\"dial-s\">{label}</span>")), "{}", page.body);
    assert!(page.body.contains(&format!("Your agents ran <b>{agent}</b> that day")), "{}", page.body);
    assert!(!page.body.contains("focus time today"));
    assert!(page.body.contains("class=\"wk pickable dim\" id=\"wk\""), "{}", page.body);
    assert!(page.body.contains(&format!("wk-day on\"")) && page.body.contains(&format!("data-day=\"{y_iso}\"")), "{}", page.body);
    assert!(page.body.contains("id=\"dial-prev\" aria-label=\"Previous day\">"), "{}", page.body);
    assert!(page.body.contains("id=\"dial-next\" aria-label=\"Next day\">"), "{}", page.body);

    let spans = snap["spans"].as_array().unwrap();
    assert!(!spans.is_empty());
    assert!(spans.iter().all(|s| {
        let lo = s[0].as_f64().unwrap();
        let hi = s[1].as_f64().unwrap();
        lo >= 0.0 && lo < hi && hi <= 24.0
    }), "{spans:?}");
    let first_start = spans[0][0].as_f64().unwrap();
    assert!(first_start < 0.05, "midnight-crossing span starts at 0: {spans:?}");
    assert!(spans.iter().any(|s| s[0].as_f64().unwrap() >= 9.95 && s[0].as_f64().unwrap() < 10.5 && s[1].as_f64().unwrap() > 10.5), "hidden project included for owner: {spans:?}");
    assert!(!spans.iter().any(|s| s[0].as_f64().unwrap() >= 11.9 && s[1].as_f64().unwrap() <= 12.6), "two days ago excluded: {spans:?}");

    let bars = snap["bars"].as_array().unwrap();
    assert_eq!(bars.len(), 7);
    assert_eq!(bars.last().unwrap()["day"], today.to_string());
    assert!(page.body.contains(&format!("data-day=\"{y_iso}\"")));

    let two_page = ada.get(&format!("/me?from={d_iso}&to={d_iso}")).await;
    let two_spans = snap_of(&two_page.body)["spans"].as_array().unwrap().clone();
    assert!(two_spans.iter().all(|s| s[0].as_f64().unwrap() >= 0.0 && s[1].as_f64().unwrap() <= 24.0), "{two_spans:?}");
    assert!(two_spans.iter().any(|s| s[1].as_f64().unwrap() > 23.95), "midnight-crossing span ends at 24: {two_spans:?}");
    assert!(two_page.body.contains("id=\"dial-prev\" aria-label=\"Previous day\" disabled>"), "{}", two_page.body);
    assert!(two_page.body.contains("id=\"dial-next\" aria-label=\"Next day\">"), "{}", two_page.body);
    assert!(two_page.body.contains("Your agents ran <b>0m</b> that day"), "{}", two_page.body);

    let mut visitor = app.browser();
    let profile = visitor.get("/@ada").await;
    assert_eq!(profile.status, StatusCode::OK);
    assert!(!profile.body.contains("ada/secret"));
    assert_eq!(visitor.get("/@ada/p/ada/secret").await.status, StatusCode::NOT_FOUND);

    let future = today.checked_add_days(Days::new(30)).unwrap();
    let future_page = ada.get(&format!("/me?from={future}&to={future}")).await;
    assert_eq!(future_page.status, StatusCode::OK);
    assert!(snap_of(&future_page.body).get("day").is_none());
    assert!(future_page.body.contains("focus time today"));
    assert!(future_page.body.contains("id=\"dial-prev\" aria-label=\"Previous day\">"), "{}", future_page.body);
    assert!(future_page.body.contains("id=\"dial-next\" aria-label=\"Next day\" disabled>"), "{}", future_page.body);
    assert!(future_page.body.contains("class=\"wk pickable\" id=\"wk\""), "{}", future_page.body);
    assert!(future_page.body.contains("Your agents ran <b data-live=\"agent\">"), "{}", future_page.body);

    let garbage_page = ada.get("/me?from=nope&to=also-nope").await;
    assert_eq!(garbage_page.status, StatusCode::OK);
    assert!(snap_of(&garbage_page.body).get("day").is_none());

    let range_page = ada.get(&format!("/me?from={y_iso}&to={today}")).await;
    assert_eq!(range_page.status, StatusCode::OK);
    assert!(snap_of(&range_page.body).get("day").is_none());
    assert!(range_page.body.contains("class=\"wk pickable\" id=\"wk\""), "{}", range_page.body);

    let older = today.checked_sub_days(Days::new(14)).unwrap();
    let older_page = ada.get(&format!("/me?from={older}&to={older}")).await;
    assert_eq!(older_page.status, StatusCode::OK);
    assert_eq!(snap_of(&older_page.body)["day"]["date"], older.to_string());
    assert!(older_page.body.contains("class=\"wk pickable\" id=\"wk\""), "{}", older_page.body);
    assert!(!older_page.body.contains("wk-day on"), "{}", older_page.body);

    let user = user_by_name(&app.st, "ada").await.unwrap().unwrap();
    let direct_future = live::snapshot(&app.st, &user, Some(future)).await.unwrap();
    assert!(direct_future.day.is_none());
    assert_eq!(direct_future.day_start, day_start(tz, today));

    app.finish().await;
}
