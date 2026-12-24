mod common;
#[path = "../../core/tests/propgen/mod.rs"]
mod propgen;

use common::{user_id, TestApp};
use kairos_core::event::{Event, Kind, GENESIS};
use kairos_server::credit::rebuild_user;
use propgen::{generate, Profile, Rng};
use serde_json::Value;
use tokio_postgres::types::Json;

const H: &str = r#""prev":"0000000000000000000000000000000000000000000000000000000000000000","hash":"5f2b8e4c9a1d3f7e6b0c2a4d8e1f3b5c7a9d2e4f6b8c0a1d3e5f7b9c2d4e6f8a""#;

// The bodies recompute_device sees: every kind, the numbers jsonb rewrites, fields a newer client adds, and ones it can't read.
fn bodies() -> Vec<String> {
    let mut out = Vec::new();
    for seed in 0..40u64 {
        let p = Profile {
            events: 200,
            gaps_of_days: seed % 2 == 0,
            crashed_turns: true,
            long_turns: seed % 3 == 0,
            projectless_replies: true,
            queued_heartbeats: true,
            long_pauses: seed % 5 == 0,
            hostile: seed % 2 == 1,
            wild: seed % 4 == 1,
            parent_folder: seed % 3 == 1,
        };
        let mut prev = GENESIS.to_string();
        for mut e in generate(&mut Rng::new(seed), p) {
            e.harness = Some("opencode".into());
            e.seal(&prev);
            prev = e.hash.clone();
            out.push(serde_json::to_string(&e).unwrap());
        }
    }
    let kinds = [
        r#""kind":"start","version":"0.1.39","os":"windows""#,
        r#""kind":"ai_heartbeat","at":1773100800.123456,"sent":true,"agent":"claude-code","path":"src/main.rs","language":"Rust","write":true,"ai_lines":-3"#,
        r#""kind":"wakatime_setup","relay":true,"cli":"1.2.3","shadow":false,"ai_sync":null"#,
        r#""kind":"receipt","token":"abc""#,
        r#""kind":"slept","secs":1234.5"#,
        r#""kind":"screen","locked":true"#,
        r#""kind":"reader","read":18446744073709551615,"unreadable":0"#,
        r#""kind":"uploads","failed":3,"since":1773000000"#,
        r#""kind":"machine","vm":"wsl","remote":false"#,
        r#""kind":"blocked","folder":"documents","blocked":true"#,
        r#""kind":"blocked","folder":"somewhere_new","blocked":false"#,
        r#""kind":"exclusions","count":2"#,
        r#""kind":"frame","app":"blender","change":0.125,"picture":"abcd","front":12.5,"pointer":{"grid":[[3,7],[143,1]],"outside":2,"moved":340,"clicks":4}"#,
        r#""kind":"frame_deleted","picture":"abcd","at":1773100700.5"#,
        r#""kind":"frame_project","pictures":["abcd","ef01"],"at":1773100700.5,"to":"ada/ship""#,
        r#""kind":"frame","app":"krita""#,
        r#""kind":"late_prompt","at":1773100700.5,"session":"s1","words":12,"pasted":false,"sent_from":"watch","reply_at":1773100600.25,"reply_words":80,"done_at":1773100790.5,"done_words":12"#,
        r#""kind":"prompt","words":12,"pasted":false,"session":"s1","shape":{"lines":2,"marked":{"pastes":1,"words":40},"new_metric":7},"via":"codex_app","permissions":"something_new","text_hash":"ab""#,
        r#""kind":"focus","class":"editor","app":"claude_desktop","testing":"localhost""#,
        r#""kind":"focus","class":"spreadsheet","app":"new_app","testing":"new_testing""#,
        r#""kind":"answered","session":"s1","asked":1773100700.25,"why":"permission""#,
        r#""kind":"heartbeat","at":1773100800.999999999999,"write":false,"cursor":{"line":3,"column":9,"lines":120}"#,
        r#""kind":"commit","sha":"deadbeef","files":2,"added":10,"removed":1,"authored":-5,"via":"cherry_pick","changes":[{"path":"a.rs","added":10,"removed":1}],"not_before":1773100000.5"#,
        r#""kind":"some_future_kind","nested":{"a":[1,2.5,"x",null,{"b":true}]},"big":123456789012345678901234567890"#,
        r#""kind":"agent_edit","session":"s1","path":"é/\n/\u00e9x","added":1,"removed":0,"extra":{"deep":[[[]]]}"#,
    ];
    for (i, k) in kinds.iter().enumerate() {
        out.push(format!(r#"{{"v":1,"ts":{}.{i}3,"project":"ada/🦀","harness":"codex",{k},{H}}}"#, 1773100800 + i));
    }
    out.extend(
        [
            r#"{"v":1,"ts":1773100800,"kind":"idle"}"#,
            r#"{"v":1,"ts":1e3,"kind":"resume"}"#,
            r#"{"v":1,"ts":-0.0,"kind":"resume"}"#,
            r#"{"v":1,"ts":5e-324,"kind":"resume"}"#,
            r#"{"v":1,"ts":1.7976931348623157e308,"kind":"resume"}"#,
            r#"{"v":1,"ts":0.30000000000000004,"kind":"resume"}"#,
            r#"{"v":1,"ts":1773100800.1,"ts":1773100801.2,"kind":"resume"}"#,
            r#"{"v":1,"ts":1773100800.5,"kind":"present","input":"0000000000000ff","keys":null,"unknown_field":1}"#,
            r#"{"v":1,"ts":1773100800,"kind":"pause","until":"later"}"#,
            r#"{"v":1,"ts":"1773100800","kind":"idle"}"#,
            r#"{"v":-1,"ts":1773100800,"kind":"idle"}"#,
            r#"{"v":4294967296,"ts":1773100800,"kind":"idle"}"#,
            r#"{"v":1,"ts":1773100800,"kind":"prompt","words":3.0,"pasted":false,"session":"s1"}"#,
            r#"{"v":1,"ts":1773100800,"kind":"agent_start"}"#,
            r#"{"v":1,"ts":1773100800,"kind":7}"#,
            r#"{"v":1,"ts":1773100800}"#,
            r#"{"v":1,"ts":1e400,"kind":"idle"}"#,
            r#"{"v":1,"ts":null,"kind":"idle"}"#,
            r#"[1,2,3]"#,
            r#""idle""#,
            r#"null"#,
        ]
        .map(String::from),
    );
    out
}

#[tokio::test]
async fn bodies_decode_straight_from_jsonb_as_they_did_through_a_value() {
    let bodies = bodies();
    let app = TestApp::new().await;
    let c = app.st.pool.get().await.unwrap();
    let rows = c.query("SELECT b::jsonb FROM unnest($1::text[]) WITH ORDINALITY AS t(b, n) ORDER BY n", &[&bodies]).await.unwrap();
    assert_eq!(rows.len(), bodies.len());
    let (mut kept, mut unknown, mut skipped) = (0, 0, 0);
    for (r, text) in rows.iter().zip(&bodies) {
        let old: Option<Event> = r.try_get::<_, Value>(0).ok().and_then(|b| serde_json::from_value(b).ok());
        let new: Option<Event> = r.try_get::<_, Json<Event>>(0).ok().map(|Json(e)| e);
        assert_eq!(old, new, "{text}");
        match new {
            Some(Event { kind: Kind::Unknown, .. }) => unknown += 1,
            Some(_) => kept += 1,
            None => skipped += 1,
        }
    }
    assert!(kept > 5000 && unknown >= 1 && skipped >= 10, "kept {kept}, unknown {unknown}, skipped {skipped}");
    drop(c);
    app.finish().await;
}

fn status_kib(field: &str) -> u64 {
    let s = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = s.lines().find(|l| l.starts_with(field)).unwrap();
    line.split_whitespace().nth(1).unwrap().parse().unwrap()
}

// Peak memory of a full rebuild of one device with about as many events as the busiest on prod (BUGS #91).
// cargo test --release -p kairos-server --test rebuild -- --ignored --nocapture
#[tokio::test]
#[ignore]
async fn rebuild_peak_memory() {
    let app = TestApp::new().await;
    let mut b = app.browser();
    b.sign_in("Ada Lovelace", "ada@example.com").await;
    let uid = user_id(&app, "ada").await;
    b.pair("laptop").await;
    let c = app.st.pool.get().await.unwrap();
    let device: i64 = c.query_one("SELECT id FROM devices WHERE user_id = $1", &[&uid]).await.unwrap().get(0);
    {
        let p = Profile {
            events: 2000,
            gaps_of_days: false,
            crashed_turns: false,
            long_turns: false,
            projectless_replies: false,
            queued_heartbeats: false,
            long_pauses: false,
            hostile: false,
            wild: false,
            parent_folder: false,
        };
        let mut prev = GENESIS.to_string();
        let (mut seqs, mut tss, mut kinds, mut projects, mut bodies) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for (i, mut e) in generate(&mut Rng::new(7), p).into_iter().enumerate() {
            e.harness = Some("opencode".into());
            e.seal(&prev);
            prev = e.hash.clone();
            seqs.push(i as i64 + 1);
            tss.push(e.ts);
            kinds.push(e.kind.name().to_string());
            projects.push(e.project.clone());
            bodies.push(serde_json::to_value(&e).unwrap());
        }
        c.execute(
            "INSERT INTO events (device_id, seq, ts, kind, project, body) SELECT $1, s, t, k, p, b
             FROM UNNEST($2::bigint[], $3::float8[], $4::text[], $5::text[], $6::jsonb[]) AS u(s, t, k, p, b)",
            &[&device, &seqs, &tss, &kinds, &projects, &bodies],
        )
        .await
        .unwrap();
    }
    // Copies of the sample a day apart, until the device has about 110k events.
    c.batch_execute(&format!(
        "INSERT INTO events (device_id, seq, ts, kind, project, body)
         SELECT device_id, seq + k * n, ts + k * span, kind, project, jsonb_set(body, '{{ts}}', to_jsonb(ts + k * span))
         FROM events, (SELECT count(*) n, ceil((max(ts) - min(ts)) / 86400 + 1) * 86400 span FROM events WHERE device_id = {device}) m,
              generate_series(1, ceil(110000.0 / (SELECT count(*) FROM events WHERE device_id = {device}))::int - 1) k
         WHERE device_id = {device}"
    ))
    .await
    .unwrap();
    let r = c
        .query_one("SELECT count(*), sum(pg_column_size(body))::bigint, sum(octet_length(body::text))::bigint FROM events WHERE device_id = $1", &[&device])
        .await
        .unwrap();
    let (n, stored, text): (i64, i64, i64) = (r.get(0), r.get(1), r.get(2));
    let before = status_kib("VmRSS:");
    std::fs::write("/proc/self/clear_refs", "5").unwrap();
    rebuild_user(&app.st.pool, uid).await.unwrap();
    let peak = status_kib("VmHWM:");
    let spans = app.count("SELECT count(*) FROM spans WHERE user_id = $1", uid).await;
    println!("events {n}, jsonb {} MB stored / {} MB as text, spans {spans}", stored / 1_000_000, text / 1_000_000);
    println!("RSS before rebuild {} MiB, peak during rebuild {} MiB, rebuild added {} MiB", before / 1024, peak / 1024, (peak - before) / 1024);
    assert!(spans > 0);
    drop(c);
    app.finish().await;
}
