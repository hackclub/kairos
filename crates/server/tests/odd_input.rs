mod common;

use axum::http::{Method, StatusCode};
use common::{upload, user_id, Chain, TestApp};
use kairos_server::programs;
use kairos_server::util::{now, urlenc};
use serde_json::json;

const NAMES: [&str; 22] = [
    "a/../b", "..", "a//b", "/lead", "trail/", "a?b=c#d", "100%", "%2F", "<script>alert(1)</script>", "\"q' &amp;", "日本/語", "🦀", " spaced ", "a\\b",
    "con,ma", "null", "\u{202e}rtl", "a+b", "{{x}}", "$1", "';--", "ada/ordinary",
];

fn links(html: &str) -> Vec<String> {
    html.split("href=\"").skip(1).filter_map(|s| s.split('"').next()).filter(|h| h.starts_with('/')).map(|h| h.replace("&amp;", "&").replace("&#38;", "&")).collect()
}

#[tokio::test]
async fn odd_names_and_queries_break_nothing() {
    let app = TestApp::new().await;
    let mut b = app.browser();
    b.sign_in("Ada Lovelace", "ada@example.com").await;
    let token = b.pair("lap\"top <b>").await;
    let uid = user_id(&app, "ada").await;
    let t = now() - 3.0 * 3600.0;
    let mut chain = Chain::default();
    let long = "x".repeat(200);
    let names: Vec<&str> = NAMES.iter().copied().chain([long.as_str()]).collect();
    for (i, n) in names.iter().enumerate() {
        let at = t + i as f64 * 400.0;
        chain.editing(n, at, at + 240.0);
        chain.prompt(at + 250.0, Some(n), "claude\"<i>");
        chain.reply(at + 260.0, Some(n), "claude\"<i>");
    }
    assert_eq!(upload(&app, &token, chain.take()).await.status, StatusCode::OK);
    programs::create(&app.st.pool, None, "stardance", "A program", "test").await.unwrap();
    let key = programs::new_key(&app.st.pool, None, "stardance", Some("site"), "test").await.unwrap().0;

    let mut bad: Vec<String> = Vec::new();
    let odd = ["%00", "%FF", "-262143-01-01", "99999999999999999999999", "a%27%3B--"];
    let mut paths: Vec<(String, bool)> = Vec::new();
    for v in odd {
        for p in ["/me?from={}&to={}", "/@ada?from={}&to={}", "/@{}", "/@{}/badge.svg", "/@ada/badge.svg?project={}&range={}", "/@ada/p/{}", "/@ada/p/ada/ordinary?from={}&to={}",
            "/leaderboards?period={}&range={}&page={}", "/device?code={}", "/device/connect?port={}&state={}&challenge={}", "/settings?done={}", "/timelapse/1/{}/x", "/timelapse/{}/a/x",
            "/settings/hackatime/callback?code={}&state={}", "/auth/callback?code={}&state={}", "/auth/login?next={}", "/static/{}", "/download/latest/{}", "/download/{}/{}/{}", "/admin", "/docs?x={}", "/extension?x={}"] {
            paths.push((p.replace("{}", v), false));
        }
        for p in ["/api/v1/users/{}/stats", "/api/v1/users/ada/stats?start_date={}&end_date={}&limit={}&features=projects,languages&filter_by_project={}",
            "/api/v1/users/ada/stats?total_seconds=true&test_param={}&filter_by_category={}&start_date={}", "/api/v1/users/ada/projects?since={}&until={}",
            "/api/v1/users/ada/projects/details?start={}&end={}&projects={}", "/api/v1/users/ada/project/{}", "/api/v1/users/ada/frames/{}?after={}", "/api/v1/users/ada/frames/x?after={}",
            "/api/v1/users/ada/heartbeats/spans?project={}", "/api/v1/users/ada/heartbeats/spans?start_date={}&end_date={}", "/api/v1/users/{}/trust_factor", "/api/v1/leaderboard/weekly?limit={}",
            "/api/v1/users/lookup_email/{}", "/api/v1/users/lookup_slack_uid/{}"] {
            paths.push((p.replace("{}", v), true));
        }
    }
    for (p, program) in &paths {
        let r = if *program { app.api(Method::GET, p, None, Some(&key)).await } else { b.get(p).await };
        if r.status.is_server_error() {
            bad.push(format!("{} {p}", r.status));
        }
        if r.status == StatusCode::TOO_MANY_REQUESTS {
            bad.push(format!("rate limited at {p}"));
            break;
        }
    }
    let mut c2 = app.browser();
    std::mem::swap(&mut c2.jar, &mut b.jar);
    for n in &names {
        let r = app.api(Method::GET, &format!("/api/v1/users/ada/project/{}", urlenc(n)), None, Some(&key)).await;
        if r.status != StatusCode::OK || r.json()["name"] != json!(n) {
            bad.push(format!("{} api project {n:?}", r.status));
        }
    }
    let mut found = std::collections::BTreeSet::new();
    for from in ["/me", "/@ada", "/settings", "/leaderboards"] {
        let page = c2.get(from).await;
        if page.status != StatusCode::OK || page.body.contains("<script>alert") || page.body.contains("<i>") {
            bad.push(format!("{} {from}, or a name on it isn't escaped", page.status));
        }
        found.extend(links(&page.body).into_iter().filter(|h| h.contains("/p/")));
    }
    for h in &found {
        let r = c2.get(h).await;
        if r.status != StatusCode::OK || r.body.contains("<script>alert") {
            bad.push(format!("{} link {h}, or a name on it isn't escaped", r.status));
        }
    }
    assert!(found.len() >= 6, "{found:?}");
    for body in [json!([]), json!({}), json!({"events": 3}), json!({"events": [1, null, {}]}), json!({"events": [{"kind": "prompt", "ts": 1e300, "project": "\u{0}"}]})] {
        for p in ["/api/v1/events", "/api/v1/tokens", "/api/v1/labels", "/api/v1/frames/gone", "/api/v1/device/start", "/api/v1/device/poll", "/api/v1/device/exchange"] {
            let r = app.api(Method::POST, p, Some(body.clone()), Some(&token)).await;
            if r.status.is_server_error() {
                bad.push(format!("{} POST {p} {body}", r.status));
            }
        }
    }
    let editor = kairos_server::accounts::new_editor_key(&app.st, uid).await.unwrap();
    for beat in [json!({"time": 1e308, "project": "x"}), json!({"time": 1e-300}), json!({"time": 4e9, "project": "future\u{0}", "language": "\u{0}"}), json!([[], 1, null])] {
        let r = app.api(Method::POST, "/api/hackatime/v1/users/current/heartbeats.bulk", Some(beat.clone()), Some(&editor)).await;
        if r.status.is_server_error() {
            bad.push(format!("{} beat {beat}", r.status));
        }
    }
    for p in ["/me", "/@ada", "/@ada/p/ada/ordinary"] {
        let r = c2.get(p).await;
        if r.status != StatusCode::OK {
            bad.push(format!("{} {p} after odd beats", r.status));
        }
    }
    for p in ["stats?features=projects,languages", "projects", "projects/details", "spans"] {
        let r = app.api(Method::GET, &format!("/api/v1/users/ada/{p}"), None, Some(&editor)).await;
        if r.status != StatusCode::OK {
            bad.push(format!("{} {p} after odd beats", r.status));
        }
    }
    assert!(bad.is_empty(), "\n{}", bad.join("\n"));
    app.finish().await;
}
