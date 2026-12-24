//! Timings for the heavy paths of the server on one big synthetic account. Ignored: it needs Postgres and takes minutes.
//!
//! PERF_EVENTS=100000 KAIROS_SLOW_MS=0 cargo test --release -p kairos-server --test perf -- --ignored --nocapture
//!
//! PERF_EVENTS is the size of the account's history (default 100000), PERF_ROUTE_RUNS the requests per route (default 15).
//! With KAIROS_SLOW_MS=0 every upload, credit recompute and merge read prints its steps on stderr.
mod common;
#[path = "../../core/benches/synth.rs"]
mod synth;

use std::time::Instant;

use axum::http::Method;
use common::{upload, user_id, TestApp};
use kairos_core::event::{Event, GENESIS};
use kairos_server::credit::rebuild_user;
use kairos_server::hackatime::seen_by_kairos;
use serde_json::Value;

fn env_n(key: &str, default: usize) -> usize {
    std::env::var(key).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn pct(sorted: &[f64], p: f64) -> f64 {
    sorted[(((sorted.len() - 1) as f64) * p).round() as usize]
}

fn stats(mut v: Vec<f64>) -> (f64, f64, f64) {
    v.sort_by(|a, b| a.total_cmp(b));
    (pct(&v, 0.5), pct(&v, 0.95), *v.last().unwrap())
}

fn sealed(events: Vec<Event>) -> Vec<Value> {
    let mut prev = GENESIS.to_string();
    events
        .into_iter()
        .map(|mut e| {
            e.seal(&prev);
            prev = e.hash.clone();
            serde_json::to_value(&e).unwrap()
        })
        .collect()
}

async fn explain(app: &TestApp, label: &str, sql: &str, params: &[&(dyn tokio_postgres::types::ToSql + Sync)]) {
    let c = app.st.pool.get().await.unwrap();
    let rows = c.query(&format!("EXPLAIN (ANALYZE, BUFFERS) {sql}"), params).await.unwrap();
    println!("\n#### EXPLAIN {label}\n\n```");
    for r in rows {
        println!("{}", r.get::<_, String>(0));
    }
    println!("```");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn perf_heavy_account() {
    let _ = tracing_subscriber::fmt().with_max_level(tracing::Level::WARN).with_writer(std::io::stderr).with_ansi(false).try_init();
    let total = env_n("PERF_EVENTS", 100_000);
    let runs = env_n("PERF_ROUTE_RUNS", 15);

    let app = TestApp::new().await;
    let mut b = app.browser();
    b.sign_in("perf", "perf@example.com").await;
    let token = b.pair("perf laptop").await;
    let uid = user_id(&app, "perf").await;
    app.exec("UPDATE users SET trust = 'trusted'").await;

    let t = Instant::now();
    let all = sealed(synth::synth(total, 8, 11));
    println!("## server perf, {} events of history ({} sealed in {:.0} ms)\n", all.len(), all.len(), ms(t));

    let first = all.first().and_then(|e| e["ts"].as_f64()).unwrap();
    // Small batches on a growing history, then big ones. The device bucket allows 60 uploads in a burst.
    println!("### uploads through POST /api/v1/events (one device, history grows)\n");
    println!("| batch | history before | request ms | events/s | body KB |");
    println!("|---|---|---|---|---|");
    let mut at = 0;
    let mut small = Vec::new();
    let plan: Vec<usize> = {
        let mut p = Vec::new();
        let mut n = 0;
        while n < 20_000.min(all.len()) {
            p.push(500);
            n += 500;
        }
        while n < all.len() {
            let k = 5000.min(all.len() - n);
            p.push(k);
            n += k;
        }
        p
    };
    for (i, k) in plan.iter().enumerate() {
        let batch = all[at..at + k].to_vec();
        let body_kb = serde_json::to_string(&batch).unwrap().len() as f64 / 1024.0;
        let t = Instant::now();
        let r = upload(&app, &token, batch).await;
        let took = ms(t);
        assert_eq!(r.status, 200, "{}", r.body);
        if *k == 500 {
            small.push(took);
        }
        if i % 8 == 0 || *k == 5000 {
            println!("| {k} | {at} | {took:.0} | {:.0} | {body_kb:.0} |", *k as f64 / (took / 1000.0));
        }
        at += k;
    }
    let (p50, p95, max) = stats(small);
    println!("\n500-event batches while history grew to 20k: p50 {p50:.0} ms, p95 {p95:.0} ms, max {max:.0} ms");

    let dev: i64 = app.st.pool.get().await.unwrap().query_one("SELECT id FROM devices WHERE user_id = $1", &[&uid]).await.unwrap().get(0);
    {
        let c = app.st.pool.get().await.unwrap();
        c.batch_execute("ANALYZE").await.unwrap();
        for t in ["events", "spans", "agent_spans", "user_days", "heartbeats"] {
            let n: i64 = c.query_one(&format!("SELECT count(*) FROM {t}"), &[]).await.unwrap().get(0);
            println!("rows in {t}: {n}");
        }
        let size: String = c.query_one("SELECT pg_size_pretty(pg_total_relation_size('events'))", &[]).await.unwrap().get(0);
        println!("events table with indexes: {size}");
    }

    println!("\n### credit rebuild for the whole account (rebuild_user)\n");
    let mut full = Vec::new();
    for _ in 0..2 {
        let t = Instant::now();
        rebuild_user(&app.st.pool, uid).await.unwrap();
        full.push(ms(t));
    }
    println!("full rebuild of {} events: {:.0} ms, again {:.0} ms", all.len(), full[0], full[1]);

    // An incremental recompute is an upload at the end of a long history: one more small batch after the big ones.
    println!("\n### incremental upload at the end of the history\n");
    let last_ts = all.last().and_then(|e| e["ts"].as_f64()).unwrap();
    let more = tail_chain(&app, dev, last_ts).await;
    let mut inc = Vec::new();
    for batch in more {
        let mut r;
        let mut t;
        loop {
            t = Instant::now();
            r = upload(&app, &token, batch.clone()).await;
            if r.status != 429 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        assert_eq!(r.status, 200, "{}", r.body);
        inc.push(ms(t));
    }
    let (p50, p95, max) = stats(inc);
    println!("20 uploads of 50 events after {} events: p50 {p50:.0} ms, p95 {p95:.0} ms, max {max:.0} ms", all.len());

    println!("\n### routes on the heavy account ({runs} requests each, ms)\n");
    println!("| route | status | p50 | p95 | max | body KB |");
    println!("|---|---|---|---|---|---|");
    let key = kairos_server::accounts::new_editor_key(&app.st, uid).await.unwrap();
    let browser_routes = [
        "/me",
        "/@perf",
        "/@perf/p/hackclub/project-0",
        "/leaderboards",
        "/settings",
    ];
    let key_routes = [
        "/api/v1/users/perf/spans",
        "/api/v1/users/perf/spans?start_date=2025-10-05&end_date=2025-10-06",
        "/api/v1/users/perf/stats",
        "/api/v1/users/perf/stats?features=languages,projects",
        "/api/v1/users/perf/projects",
        "/api/v1/users/perf/projects/details",
        "/api/v1/users/perf/heartbeats/spans",
        "/api/v1/leaderboard/daily",
        "/api/v1/leaderboard/weekly",
    ];
    for path in browser_routes {
        let mut times = Vec::new();
        let mut last = (0u16, 0usize);
        for _ in 0..runs {
            let t = Instant::now();
            let r = b.get(path).await;
            times.push(ms(t));
            last = (r.status.as_u16(), r.body.len());
        }
        let (p50, p95, max) = stats(times);
        println!("| {path} (signed in) | {} | {p50:.0} | {p95:.0} | {max:.0} | {:.0} |", last.0, last.1 as f64 / 1024.0);
    }
    for path in key_routes {
        let mut times = Vec::new();
        let mut last = (0u16, 0usize);
        for _ in 0..runs {
            let t = Instant::now();
            let r = app.api(Method::GET, path, None, Some(&key)).await;
            times.push(ms(t));
            last = (r.status.as_u16(), r.body.len());
        }
        let (p50, p95, max) = stats(times);
        println!("| {path} (editor key) | {} | {p50:.0} | {p95:.0} | {max:.0} | {:.0} |", last.0, last.1 as f64 / 1024.0);
    }
    let mut times = Vec::new();
    let mut last = 0;
    for _ in 0..3 {
        let t = Instant::now();
        let r = b.get("/settings/export").await;
        times.push(ms(t));
        last = r.body.len();
    }
    let (p50, p95, max) = stats(times);
    println!("| /settings/export (signed in, 3 runs, rate limited to 3 a day) | 200 | {p50:.0} | {p95:.0} | {max:.0} | {:.0} |", last as f64 / 1024.0);

    println!("\n### editor heartbeats through the relay (POST /api/v1/users/current/heartbeats*, editor key)\n");
    println!("| request | status | p50 ms | p95 ms | max ms |");
    println!("|---|---|---|---|---|");
    let beat = |i: usize| serde_json::json!({ "entity": format!("src/file{}.rs", i % 40), "type": "file", "time": last_ts + 1000.0 + i as f64, "project": "hackclub/project-0", "language": "Rust", "category": "coding", "is_write": i % 4 == 0 });
    for (label, bulk) in [("one heartbeat", 1usize), ("bulk of 25", 25)] {
        let mut times = Vec::new();
        let mut status = 0;
        for n in 0..runs * 3 {
            let (path, body) = if bulk == 1 {
                ("/api/v1/users/current/heartbeats", beat(n))
            } else {
                ("/api/v1/users/current/heartbeats.bulk", Value::Array((0..bulk).map(|i| beat(n * bulk + i + 10_000)).collect()))
            };
            let t = Instant::now();
            let r = app.api(Method::POST, path, Some(body), Some(&key)).await;
            times.push(ms(t));
            status = r.status.as_u16();
        }
        let (p50, p95, max) = stats(times);
        println!("| {label} | {status} | {p50:.1} | {p95:.1} | {max:.1} |");
    }

    // 20,000 "ai coding" heartbeats spread over the history, as a person with an agent and the relay on would have.
    app.exec(&format!(
        "INSERT INTO events (device_id, seq, ts, kind, project, body)
         SELECT {dev}, (SELECT max(seq) FROM events WHERE device_id = {dev}) + g, {first:.1}::float8 + (g - 1) * ({last_ts:.1}::float8 - {first:.1}::float8) / 20000.0, 'ai_heartbeat', NULL,
                jsonb_build_object('at', {first:.1}::float8 + (g - 1) * ({last_ts:.1}::float8 - {first:.1}::float8) / 20000.0 - 1.0, 'sent', true, 'agent', 'claude-code')
         FROM generate_series(1, 20000) g"
    ))
    .await;

    println!("\n### Hackatime merge read (seen_by_kairos), Kairos side only (20,000 ai heartbeats in the events table)\n");
    println!("| window | median ms | p95 ms | intervals |");
    println!("|---|---|---|---|");
    for (label, start, span) in [("1 day at the start of history", first, 86_400.0), ("1 day at the end", last_ts - 86_400.0, 86_400.0), ("7 days in the middle", (first + last_ts) / 2.0, 7.0 * 86_400.0)] {
        let mut times = Vec::new();
        let mut n = 0;
        for _ in 0..runs.min(8) {
            let t = Instant::now();
            n = seen_by_kairos(&app.st, uid, (start, start + span)).await.unwrap().len();
            times.push(ms(t));
        }
        let (p50, p95, _) = stats(times);
        println!("| {label} | {p50:.1} | {p95:.1} | {n} |");
    }

    let mid = (first + last_ts) / 2.0;
    {
        let mut c = app.st.pool.get().await.unwrap();
        let tx = c.transaction().await.unwrap();
        let n = 1000i32;
        let rows = tx
            .query(
                "EXPLAIN (ANALYZE, BUFFERS) INSERT INTO spans (device_id, user_id, start_ts, end_ts, project, class, rule)
                 SELECT $1, $2, 2000000000.0 + g * 100, 2000000000.0 + g * 100 + 50, 'hackclub/project-0', 'typing', 'credit_v13' FROM generate_series(1, $3) g",
                &[&dev, &uid, &n],
            )
            .await
            .unwrap();
        println!("\n#### EXPLAIN insert of 1,000 spans (rolled back)\n\n```");
        for r in rows {
            println!("{}", r.get::<_, String>(0));
        }
        println!("```");
        tx.rollback().await.unwrap();
    }
    let devices = vec![dev];
    explain(
        &app,
        "recompute_device tail read (one day, the upload path)",
        "(SELECT seq, body FROM events WHERE device_id = $1 AND ts < $2 AND kind = 'focus' ORDER BY ts DESC, seq DESC LIMIT 1)
         UNION ALL (SELECT seq, body FROM events WHERE device_id = $1 AND ts >= $4 AND ts < $2 AND kind IN ('pause', 'resume'))
         UNION ALL (SELECT seq, body FROM events WHERE device_id = $1 AND ts >= $3 AND ts < $2 AND kind IN ('agent_start', 'prompt', 'reply_done'))
         UNION ALL (SELECT seq, body FROM events WHERE device_id = $1 AND ts >= $5 AND ts < $2 AND kind = 'agent_edit')
         UNION ALL (SELECT seq, body FROM events WHERE device_id = $1 AND ts >= $2)",
        &[&dev, &(last_ts - 3600.0), &(last_ts - 3600.0 - 86_400.0), &(last_ts - 3600.0 - 21_600.0), &(last_ts - 3600.0 - 3600.0)],
    )
    .await;
    explain(
        &app,
        "seen_by_kairos ai_heartbeat read (no upper bound on ts), window in the middle",
        "SELECT at FROM (SELECT CASE WHEN jsonb_typeof(body->'at') = 'number' THEN (body->>'at')::float8 END AS at FROM events
         WHERE device_id = ANY($1) AND kind = 'ai_heartbeat' AND ts >= $2) e WHERE at >= $3 AND at <= $4",
        &[&devices, &(mid - 300.0), &(mid - 120.0), &(mid + 86_400.0)],
    )
    .await;
    explain(
        &app,
        "seen_by_kairos presents/pauses read, window of a day",
        "SELECT device_id, ts, kind, (body->>'until')::float8 FROM events
         WHERE device_id = ANY($1) AND kind IN ('present', 'pause', 'resume') AND ts >= $2 AND ts <= $3 ORDER BY device_id, ts, seq",
        &[&devices, &(mid - 3600.0), &(mid + 86_400.0)],
    )
    .await;
    explain(
        &app,
        "spans list for the spans API (whole history)",
        "SELECT s.start_ts, s.end_ts, COALESCE(a.canonical, s.project), s.class, s.device_id FROM spans s
         LEFT JOIN project_aliases a ON a.user_id = s.user_id AND a.alias = s.project
         WHERE s.user_id = $1 AND s.start_ts >= $2 AND s.start_ts < $3 AND s.end_ts > $4 ORDER BY s.start_ts",
        &[&uid, &(-21_600.0), &(last_ts + 86_400.0), &0.0],
    )
    .await;
    explain(
        &app,
        "spans API event_counts (whole history)",
        "SELECT e.kind, COUNT(*) FROM events e JOIN devices d ON d.id = e.device_id
         LEFT JOIN project_aliases a ON a.user_id = d.user_id AND a.alias = e.project
         WHERE d.user_id = $1 AND e.ts >= $2 AND e.ts < $3 AND ($4::text IS NULL OR COALESCE(a.canonical, e.project) = $4) GROUP BY e.kind",
        &[&uid, &0.0, &(last_ts + 86_400.0), &Option::<String>::None],
    )
    .await;
    explain(
        &app,
        "rebuild_user device bounds",
        "SELECT d.id, min(e.ts), max(e.ts) FROM devices d JOIN events e ON e.device_id = d.id WHERE d.user_id = $1 GROUP BY d.id",
        &[&uid],
    )
    .await;

    app.finish().await;
}

/// 20 batches of 50 events that continue the chain after the history, one a minute apart.
async fn tail_chain(app: &TestApp, dev: i64, after: f64) -> Vec<Vec<Value>> {
    let c = app.st.pool.get().await.unwrap();
    let prev: String = c
        .query_one("SELECT body->>'hash' FROM events WHERE device_id = $1 ORDER BY seq DESC LIMIT 1", &[&dev])
        .await
        .unwrap()
        .get(0);
    let mut chain = prev;
    let mut t = after + 7200.0;
    let mut out = Vec::new();
    for _ in 0..20 {
        let mut batch = Vec::new();
        for _ in 0..50 {
            t += 60.0;
            let mut e = Event::new(t, None, kairos_core::event::Kind::Present { input: None, keys: None, injected: None });
            e.seal(&chain);
            chain = e.hash.clone();
            batch.push(serde_json::to_value(&e).unwrap());
        }
        out.push(batch);
    }
    out
}
