mod common;

use std::time::Duration;

use axum::http::{Method, StatusCode};
use common::{upload, Chain, TestApp};
use kairos_server::db;
use kairos_server::util::now;

fn url() -> String {
    std::env::var("KAIROS_TEST_DATABASE_URL").expect("KAIROS_TEST_DATABASE_URL is set")
}

#[tokio::test]
async fn connections_nobody_needs_are_closed() {
    let pool = db::pool(&url()).unwrap();
    let mut held = Vec::new();
    for _ in 0..5 {
        held.push(pool.get().await.unwrap());
    }
    drop(held);
    assert_eq!(pool.status().size, 5);

    tokio::time::sleep(Duration::from_millis(1100)).await;
    for _ in 0..5 {
        pool.get().await.unwrap().query_one("SELECT 1", &[]).await.unwrap();
    }
    db::close_idle(&pool, Duration::from_secs(1));
    assert_eq!(pool.status().size, 1);
    pool.get().await.unwrap().query_one("SELECT 1", &[]).await.unwrap();
}

#[tokio::test]
async fn a_held_connection_stays_open() {
    let pool = db::pool(&url()).unwrap();
    let held = pool.get().await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    db::close_idle(&pool, Duration::ZERO);
    held.query_one("SELECT 1", &[]).await.unwrap();
}

#[tokio::test]
async fn the_server_turns_off_what_a_small_postgres_cant_afford() {
    let pool = db::pool(&url()).unwrap();
    let c = pool.get().await.unwrap();
    assert_eq!(c.query_one("SHOW jit", &[]).await.unwrap().get::<_, String>(0), "off");
    assert_eq!(c.query_one("SHOW max_parallel_workers_per_gather", &[]).await.unwrap().get::<_, String>(0), "0");
}

/// One that asks for a second while it holds the first fails when enough of them run at once.
#[tokio::test]
async fn no_page_needs_two_connections_at_once() {
    let app = TestApp::with(&[("KAIROS_SERVER_KEY", "a server key that is long enough to use here")]).await;
    let mut b = app.browser();
    b.sign_in("Ada Lovelace", "ada@example.com").await;
    let token = b.pair("laptop").await;
    app.exec("UPDATE users SET role = 'superadmin'; INSERT INTO flags (name, audience) VALUES ('frames', 'everyone'), ('hackatime_sync', 'everyone') ON CONFLICT (name) DO UPDATE SET audience = 'everyone'").await;
    let t = now() - 3600.0;
    let mut chain = Chain::default();
    chain.editing("ada/site", t, t + 600.0);
    let held = app.leave_one_connection().await;
    assert_eq!(upload(&app, &token, chain.take()).await.status, StatusCode::OK);
    for path in ["/me", "/settings", "/@ada", "/@ada/p/ada/site", "/leaderboards", "/admin", "/admin/flags", "/device"] {
        assert_eq!(b.get(path).await.status, StatusCode::OK, "{path}");
    }
    let csrf = b.csrf().await;
    assert_eq!(b.post("/settings/key", &[("csrf", &csrf)]).await.status, StatusCode::OK);
    for path in ["/api/v1/frames", "/api/v1/labels", "/api/v1/tokens", "/api/v1/device/me"] {
        assert_eq!(app.api(Method::GET, path, None, Some(&token)).await.status, StatusCode::OK, "{path}");
    }
    drop(held);
    app.finish().await;
}
