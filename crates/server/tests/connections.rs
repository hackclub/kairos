use std::time::Duration;

use kairos_server::db;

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
