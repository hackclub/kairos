mod common;
#[path = "../../core/tests/propgen/mod.rs"]
mod propgen;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};

use common::{upload, user_id, Browser, TestApp};
use kairos_core::credit::{agent_turns_renamed, filled_projects_renamed, with_late, Renames, Rule};
use kairos_core::event::{App, Class, Event, Kind, SentFrom, GENESIS, VERSION};
use kairos_core::union;
use kairos_server::credit::{local_day, rebuild_user, recount_later};
use propgen::{generate, measure, minus, norm, run_cases_from, Iv, Profile, Rng, BASE};
use serde_json::Value;

const ZONES: [&str; 4] = ["UTC", "Asia/Kolkata", "America/Los_Angeles", "Pacific/Auckland"];
const TOL: f64 = 1e-3;

static USERS: AtomicUsize = AtomicUsize::new(0);

type Row = (f64, f64, Option<String>, String);

const REALISTIC: Profile = Profile {
    events: 140,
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

fn sealed(es: &[Event], prev: &mut String) -> Vec<Value> {
    es.iter()
        .map(|e| {
            let mut e = e.clone();
            e.v = VERSION;
            e.seal(prev);
            *prev = e.hash.clone();
            serde_json::to_value(&e).unwrap()
        })
        .collect()
}

// Where batches start depends on the events only, so shrinking an event list keeps the cuts it still has.
fn starts_batch(e: &Event, div: u64) -> bool {
    let text = format!("{}{:?}", e.ts.to_bits(), e.kind);
    text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)) % div == 0
}

fn coalesce(mut rows: Vec<Row>) -> Vec<Row> {
    rows.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut out: Vec<Row> = Vec::new();
    for r in rows {
        match out.last_mut() {
            Some(l) if l.2 == r.2 && l.3 == r.3 && r.0 - l.1 < 1e-6 => l.1 = l.1.max(r.1),
            _ => out.push(r),
        }
    }
    out
}

fn diff(what: &str, a_name: &str, a: &[Row], b_name: &str, b: &[Row]) -> Option<String> {
    let keys = |rows: &[Row]| rows.iter().map(|r| (r.2.clone(), r.3.clone())).collect::<std::collections::BTreeSet<_>>();
    let mut all = keys(a);
    all.extend(keys(b));
    let pick = |rows: &[Row], k: &(Option<String>, String)| norm(rows.iter().filter(|r| (&r.2, &r.3) == (&k.0, &k.1)).map(|r| (r.0, r.1)).collect());
    let at = |t: f64| format!("+{:.3}", t - BASE);
    for k in all {
        let (ia, ib) = (pick(a, &k), pick(b, &k));
        let (only_a, only_b) = (minus(&ia, &ib), minus(&ib, &ia));
        if measure(&only_a) + measure(&only_b) > TOL {
            let show = |v: &[Iv]| v.iter().take(3).map(|iv| format!("[{}, {}]", at(iv.0), at(iv.1))).collect::<Vec<_>>().join(" ");
            return Some(format!(
                "{what} {:?}/{}: only in {a_name}: {:.3} s {}; only in {b_name}: {:.3} s {}",
                k.0,
                k.1,
                measure(&only_a),
                show(&only_a),
                measure(&only_b),
                show(&only_b)
            ));
        }
    }
    None
}

async fn stored(app: &TestApp, user: i64, table: &str) -> BTreeMap<i64, Vec<Row>> {
    let class = if table == "spans" { "class" } else { "'agent'" };
    let c = app.st.pool.get().await.unwrap();
    let rows = c
        .query(&format!("SELECT device_id, start_ts, end_ts, project, {class} FROM {table} WHERE user_id = $1"), &[&user])
        .await
        .unwrap();
    let mut out: BTreeMap<i64, Vec<Row>> = BTreeMap::new();
    for r in rows {
        out.entry(r.get(0)).or_default().push((r.get(1), r.get(2), r.get(3), r.get(4)));
    }
    out.into_iter().map(|(k, v)| (k, coalesce(v))).collect()
}

async fn days(app: &TestApp, user: i64, with_agents: bool) -> Vec<Row> {
    let c = app.st.pool.get().await.unwrap();
    let sql = format!("SELECT day::text, project, class, seconds FROM user_days WHERE user_id = $1 {}", if with_agents { "" } else { "AND class <> 'agent'" });
    let rows = c.query(&sql, &[&user]).await.unwrap();
    let mut keyed: BTreeMap<(String, String, String), f64> = BTreeMap::new();
    for r in rows {
        *keyed.entry((r.get(0), r.get(1), r.get(2))).or_default() += r.get::<_, f64>(3);
    }
    keyed.into_iter().enumerate().map(|(i, ((d, p, c), s))| (i as f64, i as f64 + s, Some(format!("{d} {p}")), c)).collect()
}

type ToolDays = BTreeMap<(String, String, String), i64>;

async fn tool_days(app: &TestApp, user: i64) -> ToolDays {
    let c = app.st.pool.get().await.unwrap();
    let rows = c.query("SELECT day::text, project, harness, prompts FROM user_tool_days WHERE user_id = $1", &[&user]).await.unwrap();
    rows.iter().map(|r| ((r.get(0), r.get(1), r.get(2)), i64::from(r.get::<_, i32>(3)))).collect()
}

// Each prompt counts once, as first sent, under the project the rule labels it with.
async fn reference_tool_days(app: &TestApp, user: i64, devices: &[(i64, Vec<Event>)], renames: &Renames) -> ToolDays {
    let c = app.st.pool.get().await.unwrap();
    let zone: String = c.query_one("SELECT timezone FROM users WHERE id = $1", &[&user]).await.unwrap().get(0);
    let tz: chrono_tz::Tz = zone.parse().unwrap();
    let mut order: Vec<&(i64, Vec<Event>)> = devices.iter().collect();
    order.sort_by_key(|d| d.0);
    let mut seen = HashSet::new();
    let mut out = ToolDays::new();
    for (_, events) in order {
        for (e, label) in events.iter().zip(filled_projects_renamed(events, renames)) {
            let (Kind::Prompt { words, shape, .. }, Some(harness)) = (&e.kind, e.harness.as_deref()) else { continue };
            let key = (e.ts.to_bits(), *words, serde_json::to_string(shape).unwrap(), harness.to_string());
            if seen.insert(key) {
                let label = label.map_or("", |p| renames.get(p).map_or(p, String::as_str));
                *out.entry((local_day(tz, e.ts).to_string(), label.to_string(), harness.to_string())).or_default() += 1;
            }
        }
    }
    out
}

fn reference(events: &[Event], elsewhere: &[Vec<Event>]) -> (Vec<Row>, Vec<Row>) {
    reference_renamed(events, elsewhere, &Renames::new())
}

fn reference_renamed(events: &[Event], elsewhere: &[Vec<Event>], renames: &Renames) -> (Vec<Row>, Vec<Row>) {
    let credits = coalesce(Rule::CURRENT.apply_renamed(events, elsewhere, renames).into_iter().map(|c| (c.start, c.end, c.project, c.class.as_str().to_string())).collect());
    let mut by_project: BTreeMap<Option<String>, Vec<(f64, f64)>> = BTreeMap::new();
    for (iv, p) in agent_turns_renamed(events, renames) {
        by_project.entry(p.map(str::to_string)).or_default().push(iv);
    }
    let agents = by_project
        .into_iter()
        .flat_map(|(p, ivs)| union(ivs).into_iter().map(move |iv| (iv.0, iv.1, p.clone(), "agent".to_string())))
        .collect();
    (credits, coalesce(agents))
}

fn stored_vs_reference(with_agents: bool, stage: &str, spans: &BTreeMap<i64, Vec<Row>>, agents: &BTreeMap<i64, Vec<Row>>, devices: &[(i64, Vec<Event>)], renames: &Renames) -> Result<(), String> {
    for (n, (id, events)) in devices.iter().enumerate() {
        let elsewhere: Vec<Vec<Event>> = devices.iter().enumerate().filter(|(k, _)| *k != n).map(|(_, d)| d.1.clone()).collect();
        let (credits, runtime) = reference_renamed(events, &elsewhere, renames);
        let empty = Vec::new();
        if let Some(d) = diff(&format!("device {n} spans"), stage, spans.get(id).unwrap_or(&empty), "the rule over all events", &credits) {
            return Err(d);
        }
        if !with_agents {
            continue;
        }
        if let Some(d) = diff(&format!("device {n} agent_spans"), stage, agents.get(id).unwrap_or(&empty), "agent_turns over all events", &runtime) {
            return Err(d);
        }
    }
    Ok(())
}

/// A user in `zone` with `wanted` paired devices: the user id, the devices' tokens and their ids.
async fn account(app: &TestApp, zone: &str, wanted: usize) -> (i64, Vec<String>, Vec<i64>) {
    let (_, user, tokens, ids) = signed_in(app, zone, wanted).await;
    (user, tokens, ids)
}

async fn signed_in<'a>(app: &'a TestApp, zone: &str, wanted: usize) -> (Browser<'a>, i64, Vec<String>, Vec<i64>) {
    let n = USERS.fetch_add(1, Ordering::SeqCst);
    let name = format!("Case{n}");
    let mut b = app.browser();
    b.sign_in(&name, &format!("case{n}@example.com")).await;
    let user = user_id(app, &name.to_lowercase()).await;
    app.exec(&format!("UPDATE users SET timezone = '{zone}' WHERE id = {user}")).await;
    let mut tokens = Vec::new();
    for k in 0..wanted {
        tokens.push(b.pair(&format!("box{k}")).await);
    }
    let c = app.st.pool.get().await.unwrap();
    let ids = c.query("SELECT id FROM devices WHERE user_id = $1 ORDER BY id", &[&user]).await.unwrap().iter().map(|r| r.get(0)).collect();
    (b, user, tokens, ids)
}

async fn case(app: &TestApp, events: &[Event], seed: u64, two: bool, with_agents: bool, settings: bool) -> Result<(), String> {
    let mut rng = Rng::new(seed);
    let wanted = if two { 2 } else { 1 };
    let zone = rng.pick(&ZONES);
    let (mut browser, user, tokens, ids) = signed_in(app, zone, wanted).await;
    let devices: Vec<(i64, Vec<Event>)> = (0..wanted)
        .map(|k| (ids[k], events.iter().filter(|e| (e.v as usize).saturating_sub(1).min(wanted - 1) == k).cloned().collect()))
        .collect();

    let mut queue: Vec<(usize, Vec<Event>)> = Vec::new();
    for (k, (_, es)) in devices.iter().enumerate() {
        if es.is_empty() {
            continue;
        }
        let div = rng.pick(&[4u64, 8, 16, 32, 64, 1 << 20]);
        let mut batch: Vec<Event> = Vec::new();
        for e in es {
            if !batch.is_empty() && starts_batch(e, div) {
                queue.push((k, std::mem::take(&mut batch)));
            }
            batch.push(e.clone());
        }
        queue.push((k, batch));
    }
    let mut tags: Vec<usize> = queue.iter().map(|q| q.0).collect();
    if two {
        rng.shuffle(&mut tags);
    }
    let mut per: Vec<VecDeque<Vec<Event>>> = (0..wanted).map(|_| VecDeque::new()).collect();
    for (k, es) in queue {
        per[k].push_back(es);
    }
    let mut prevs = vec![GENESIS.to_string(); wanted];
    for k in tags {
        let es = per[k].pop_front().unwrap();
        let up = upload(app, &tokens[k], sealed(&es, &mut prevs[k])).await;
        if up.status != axum::http::StatusCode::OK {
            return Err(format!("upload of {} events for device {k} refused: {} {}", es.len(), up.status, up.body));
        }
        if settings && rng.chance(0.3) {
            change_something(app, &mut browser, user, ids[k], &mut rng).await;
        }
    }
    matches_full_rebuild(app, user, &devices, with_agents).await
}

/// What else moves stored credit between two uploads.
async fn change_something(app: &TestApp, b: &mut Browser<'_>, user: i64, device: i64, rng: &mut Rng) {
    let (one, other) = (rng.pick(&NAMES), rng.pick(&NAMES));
    match rng.below(5) {
        0 | 1 => {
            let csrf = b.csrf().await;
            b.post("/settings/projects/merge", &[("csrf", &csrf), ("from", one), ("into", other)]).await;
        }
        2 => {
            let csrf = b.csrf().await;
            b.post("/settings/projects/unmerge", &[("csrf", &csrf), ("alias", one)]).await;
        }
        3 => {
            let csrf = b.csrf().await;
            let name = app.st.pool.get().await.unwrap().query_one("SELECT username FROM users WHERE id = $1", &[&user]).await.unwrap().get::<_, String>(0);
            let saved = b.post("/settings/profile", &[("csrf", &csrf), ("username", &name), ("timezone", rng.pick(&ZONES))]).await;
            assert_eq!(saved.status, axum::http::StatusCode::SEE_OTHER, "{}", saved.body);
        }
        _ => {
            let yes = rng.chance(0.7);
            app.exec(&format!(
                "INSERT INTO late_prompts (device_id, seq, approved) SELECT device_id, seq, {yes} FROM events WHERE device_id = {device} AND kind = 'late_prompt'
                 ON CONFLICT (device_id, seq) DO UPDATE SET approved = EXCLUDED.approved, counted = false"
            ))
            .await;
            recount_later(&app.st).await.unwrap();
        }
    }
}

/// What the uploads stored equals the rule over all events, and a full rebuild stores the same.
async fn matches_full_rebuild(app: &TestApp, user: i64, devices: &[(i64, Vec<Event>)], with_agents: bool) -> Result<(), String> {
    let c = app.st.pool.get().await.unwrap();
    let rows = c.query("SELECT alias, canonical FROM project_aliases WHERE user_id = $1", &[&user]).await.unwrap();
    let renames: &Renames = &rows.iter().map(|r| (r.get(0), r.get(1))).collect();
    let sent = devices;
    let mut devices = devices.to_vec();
    for (id, events) in &mut devices {
        let rows = c.query("SELECT seq FROM late_prompts WHERE device_id = $1 AND approved ORDER BY seq", &[&*id]).await.unwrap();
        let late: Vec<Event> = rows.iter().map(|r| events[r.get::<_, i64>(0) as usize - 1].clone()).collect();
        with_late(events, &late);
    }
    drop(c);
    let devices = &devices[..];
    let (spans, agents, live_days) = (stored(app, user, "spans").await, stored(app, user, "agent_spans").await, days(app, user, with_agents).await);
    stored_vs_reference(with_agents, "the incremental recompute", &spans, &agents, devices, renames)?;
    let (live_tools, expected_tools) = (tool_days(app, user).await, reference_tool_days(app, user, sent, renames).await);
    if live_tools != expected_tools {
        return Err(format!("user_tool_days after the uploads {live_tools:?} are not what the rule gives all the events {expected_tools:?}"));
    }

    rebuild_user(&app.st.pool, user).await.map_err(|e| format!("rebuild failed: {e:#}"))?;
    let (rspans, ragents, rdays) = (stored(app, user, "spans").await, stored(app, user, "agent_spans").await, days(app, user, with_agents).await);
    stored_vs_reference(with_agents, "the full rebuild", &rspans, &ragents, devices, renames)?;
    if let Some(d) = diff("user_days", "the incremental recompute", &live_days, "the full rebuild", &rdays) {
        return Err(d);
    }
    let rebuilt_tools = tool_days(app, user).await;
    if live_tools != rebuilt_tools {
        return Err(format!("user_tool_days after the uploads {live_tools:?} differ from a full rebuild's {rebuilt_tools:?}"));
    }

    for (table, rows) in [("spans", &rspans), ("agent_spans", &ragents)].into_iter().filter(|t| with_agents || t.0 == "spans") {
        let all: Vec<Iv> = rows.values().flatten().map(|r| (r.0, r.1)).collect();
        let union = measure(&norm(all));
        let c = app.st.pool.get().await.unwrap();
        let sum: f64 = c
            .query_one(
                &format!(
                    "SELECT COALESCE(sum(seconds), 0) FROM user_days WHERE user_id = $1 AND class {} 'agent'",
                    if table == "spans" { "<>" } else { "=" }
                ),
                &[&user],
            )
            .await
            .unwrap()
            .get(0);
        if (sum - union).abs() > TOL * 10.0 {
            return Err(format!("user_days hold {sum:.3} s for {table} but their union is {union:.3} s"));
        }
    }
    Ok(())
}

// Sign-in and pairing hit per-IP limits (300 page loads), so each app serves a few cases only.
const CASES_PER_APP: usize = 8;

fn run(name: &str, default_cases: usize, p: Profile, two: bool, agents: bool) -> Result<(), String> {
    let make = |rng: &mut Rng, p: Profile| {
        let mut all = generate(rng, p);
        if two {
            let mut other = generate(rng, p);
            other.iter_mut().for_each(|e| e.v = 2);
            all.extend(other);
        }
        all
    };
    run_made(name, default_cases, p, make, two, agents, false)
}

fn run_made(name: &str, default_cases: usize, p: Profile, make: impl Fn(&mut Rng, Profile) -> Vec<Event>, two: bool, agents: bool, settings: bool) -> Result<(), String> {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let app = RefCell::new(rt.block_on(TestApp::new()));
    let used = Cell::new(0);
    let result = run_cases_from(name, default_cases, 120, p, make, |events, seed| {
        if used.get() == CASES_PER_APP {
            let old = app.replace(rt.block_on(TestApp::new()));
            rt.block_on(old.finish());
            used.set(0);
        }
        used.set(used.get() + 1);
        rt.block_on(case(&app.borrow(), events, seed, two, agents, settings))
    });
    rt.block_on(app.into_inner().finish());
    result
}

fn check(name: &str, default_cases: usize, p: Profile, two: bool, agents: bool) {
    if let Err(e) = run(name, default_cases, p, two, agents) {
        panic!("{e}");
    }
}

const HOSTILE: Profile = Profile { hostile: true, ..REALISTIC };

const NAMES: [&str; 6] = ["ada/site", "ada/api", "ada/lib", "ada/shop", "ada/web", "shop"];

/// A log the way real ones get messy: projects renamed halfway (some of it still under the old id), pictures deleted or put
/// in another project, prompts found late, and stretches that reach the log long after what came next.
fn messy(rng: &mut Rng, events: Vec<Event>, device: u32) -> Vec<Event> {
    let mut events = events;
    let (lo, hi) = (events[0].ts, events[events.len() - 1].ts);
    for _ in 0..rng.below(4) {
        let (from, to, at) = (rng.pick(&NAMES), rng.pick(&NAMES), rng.range(lo, hi));
        if from == to {
            continue;
        }
        for e in &mut events {
            if e.ts > at && e.project.as_deref() == Some(from) && rng.chance(0.85) {
                e.project = Some(to.into());
            }
        }
        events.push(Event::new(at, Some(to.into()), Kind::ProjectAlias { from: from.into() }));
    }
    let presents: Vec<f64> = events.iter().filter(|e| matches!(e.kind, Kind::Present { .. })).map(|e| e.ts).collect();
    for i in 0..if presents.is_empty() { 0 } else { rng.below(12) } {
        let (at, picture) = (rng.pick(&presents), format!("{device:032x}{i:032x}"));
        let frame = Kind::Frame { app: "krita".into(), change: Some(0.5), picture: Some(picture.clone()), front: Some(30.0), pointer: None };
        events.push(Event::new(at, Some(rng.pick(&NAMES).into()), frame));
        let later = at + rng.range(1.0, 40.0 * 3600.0);
        if rng.chance(0.3) {
            events.push(Event::new(later, None, Kind::FrameDeleted { picture, at }));
        } else if rng.chance(0.3) {
            events.push(Event::new(later, None, Kind::FrameProject { pictures: vec![picture], at, to: rng.pick(&NAMES).into() }));
        }
    }
    let replies: Vec<f64> = events.iter().filter(|e| matches!(e.kind, Kind::ReplyDone { .. })).map(|e| e.ts).collect();
    for _ in 0..if replies.is_empty() { 0 } else { rng.below(3) } {
        let at = rng.pick(&replies) + rng.range(20.0, 900.0);
        let kind = Kind::LatePrompt { at, session: "s1".into(), words: 40, pasted: false, sent: None, sent_from: SentFrom::Phone, reply_at: None, reply_words: None, done_at: None, done_words: None };
        events.push(Event::new(at + rng.range(100.0, 30.0 * 3600.0), Some(rng.pick(&NAMES).into()), kind));
    }
    events.sort_by(|a, b| a.ts.total_cmp(&b.ts));
    for _ in 0..rng.below(4) {
        let from = rng.below(events.len());
        let moved: Vec<Event> = events.drain(from..(from + 1 + rng.below(15)).min(events.len())).collect();
        let to = (from + rng.below(80)).min(events.len());
        events.splice(to..to, moved);
    }
    events.iter_mut().for_each(|e| e.v = device);
    events
}

fn check_messy(name: &str, default_cases: usize, two: bool, t3: bool) {
    let make = |rng: &mut Rng, p: Profile| {
        let p = Profile {
            parent_folder: rng.chance(0.7),
            long_turns: rng.chance(0.5),
            projectless_replies: rng.chance(0.3),
            queued_heartbeats: rng.chance(0.3),
            long_pauses: rng.chance(0.3),
            crashed_turns: rng.chance(0.3),
            gaps_of_days: rng.chance(0.2),
            ..p
        };
        let logs: Vec<Vec<Event>> = if t3 {
            let (here, there) = split_by_t3_code(generate(rng, p)).into_iter().partition(|e| e.v != 2);
            vec![here, there]
        } else {
            (0..if two { 2 } else { 1 }).map(|_| generate(rng, p)).collect()
        };
        let mut all = Vec::new();
        for (log, device) in logs.into_iter().zip(1..).filter(|(log, _)| !log.is_empty()) {
            all.extend(messy(rng, log, device));
        }
        all
    };
    if let Err(e) = run_made(name, default_cases, REALISTIC, make, two, true, true) {
        panic!("{e}");
    }
}

#[test]
fn incremental_equals_full_for_a_messy_history() {
    check_messy("messy", 16, false, false);
}

#[test]
fn incremental_equals_full_for_a_messy_history_on_two_devices() {
    check_messy("messy_two", 12, true, false);
}

#[test]
fn incremental_equals_full_for_a_messy_history_with_agents_on_another_device() {
    check_messy("messy_t3", 12, true, true);
}

#[test]
fn incremental_equals_full_on_one_device() {
    check("one_device", 30, REALISTIC, false, true);
}

#[test]
fn incremental_equals_full_on_two_devices_of_one_user() {
    check("two_devices", 20, REALISTIC, true, true);
}

// Every agent window as T3 Code's, most of which name no project, and every prompt as sent from it.
fn in_t3_code(mut events: Vec<Event>) -> Vec<Event> {
    for (i, e) in events.iter_mut().enumerate() {
        match &mut e.kind {
            Kind::Focus { class: class @ (Class::AgentTerminal | Class::AgentApp), app, .. } => {
                (*class, *app) = (Class::AgentApp, Some(App::T3Code));
                e.project = e.project.take().filter(|_| i % 4 == 0);
            }
            Kind::Prompt { via, .. } => *via = Some(App::T3Code),
            _ => {}
        }
    }
    events
}

// One person's log as two devices have it: T3 Code in front on the first, and its agents on the second.
fn split_by_t3_code(events: Vec<Event>) -> Vec<Event> {
    let mut events = in_t3_code(events);
    for e in &mut events {
        match &mut e.kind {
            Kind::Prompt { .. } => e.v = 2,
            Kind::AgentStart { .. } | Kind::ReplyDone { .. } | Kind::Answered { .. } | Kind::AgentEdit { .. } | Kind::AgentCommit { .. } => e.v = 2,
            _ => {}
        }
    }
    events
}

fn check_t3(name: &str, default_cases: usize, p: Profile, two: bool) {
    let make = |rng: &mut Rng, p: Profile| if two { split_by_t3_code(generate(rng, p)) } else { in_t3_code(generate(rng, p)) };
    if let Err(e) = run_made(name, default_cases, p, make, two, true, false) {
        panic!("{e}");
    }
}

#[test]
fn incremental_equals_full_when_agents_run_on_another_device_than_t3_code() {
    check_t3("t3", 40, REALISTIC, true);
    check_t3("t3_long", 20, Profile { long_turns: true, crashed_turns: true, projectless_replies: true, ..REALISTIC }, true);
}

#[test]
fn incremental_equals_full_in_t3_code_windows_that_name_no_project() {
    check_t3("t3_here", 40, REALISTIC, false);
}

#[test]
fn a_split_log_gives_the_first_device_credit_for_what_the_second_ran() {
    let secs = |c: Vec<kairos_core::credit::Credit>| kairos_core::credit::total_credit_secs(&c);
    let (mut alone, mut both) = (0.0, 0.0);
    for seed in 0..20 {
        let (here, there): (Vec<Event>, Vec<Event>) = split_by_t3_code(generate(&mut Rng::new(seed), REALISTIC)).into_iter().partition(|e| e.v != 2);
        alone += secs(Rule::CURRENT.apply(&here));
        both += secs(Rule::CURRENT.apply_with(&here, &[there]));
    }
    assert!(both > alone + 600.0, "{both} {alone}");
}

#[test]
fn incremental_equals_full_on_two_devices_with_duplicate_out_of_order_and_orphan_events() {
    check("two_devices_hostile", 20, HOSTILE, true, false);
}

#[test]
fn incremental_equals_full_with_duplicate_out_of_order_and_orphan_events() {
    check("hostile", 30, HOSTILE, false, false);
}

#[test]
fn incremental_equals_full_with_long_turns_that_learn_their_project_late() {
    check("long_turns", 40, Profile { long_turns: true, ..REALISTIC }, false, false);
}

#[test]
fn incremental_equals_full_with_replies_that_have_no_project() {
    check("projectless_replies", 40, Profile { projectless_replies: true, ..REALISTIC }, false, true);
}

#[test]
fn incremental_agent_spans_equal_full_with_turns_longer_than_the_settle_window() {
    check("long_turn_agent_spans", 40, Profile { long_turns: true, ..REALISTIC }, false, true);
}

#[test]
fn incremental_equals_full_with_queued_heartbeats() {
    check("queued_heartbeats", 40, Profile { queued_heartbeats: true, ..REALISTIC }, false, false);
}

#[test]
fn incremental_equals_full_with_turns_that_never_finish_across_gaps_of_days() {
    check("crashed_turns", 40, Profile { crashed_turns: true, gaps_of_days: true, ..REALISTIC }, false, false);
}

#[test]
fn incremental_equals_full_with_long_pauses() {
    check("long_pauses", 40, Profile { long_pauses: true, ..REALISTIC }, false, false);
}

// Uploaded as they happen: a three-hour agent turn whose project's only events in between are hours apart, then a
// 12-hour pause followed by two short ones, with an upload six hours in.
#[test]
fn incremental_equals_full_for_a_long_turn_and_a_long_pause_uploaded_as_they_happen() {
    let h = 3600.0;
    let t0 = BASE + h;
    let at = |ts: f64, project: Option<&str>, kind: Kind| Event::new(ts, project.map(str::to_string), kind);
    let presents = |from: f64| (1..=10).map(move |i| Event::new(from + 60.0 * f64::from(i), None, Kind::Present { input: None, keys: None, injected: None }));
    let p = Some("ada/site");
    let mut batches = vec![
        vec![
            at(t0, p, Kind::Focus { class: Class::AgentTerminal, app: None, testing: None, editor: None }),
            at(t0 + 10.0, p, Kind::Prompt { words: 12, pasted: false, model: None, session: "s1".into(), shape: None, version: None, via: None, permissions: None, text_hash: None, sent: None, sent_from: None }),
            at(t0 + 20.0, p, Kind::AgentStart { session: "s1".into() }),
        ],
        vec![at(t0 + 2.0 * h, p, Kind::Focus { class: Class::Editor, app: None, testing: None, editor: None })],
        vec![at(t0 + 3.0 * h, p, Kind::ReplyDone { session: "s1".into(), reply_words: 40, tools: 3, files_changed: 1, model: None, wrote: Vec::new() })],
        vec![
            at(t0 + 4.0 * h, None, Kind::Pause { until: t0 + 16.0 * h }),
            at(t0 + 4.0 * h + 60.0, None, Kind::Pause { until: t0 + 4.0 * h + 360.0 }),
            at(t0 + 4.0 * h + 120.0, None, Kind::Pause { until: t0 + 4.0 * h + 420.0 }),
        ],
        vec![at(t0 + 10.0 * h, p, Kind::Focus { class: Class::Terminal, app: None, testing: None, editor: None })],
        vec![at(t0 + 17.0 * h, p, Kind::Focus { class: Class::Terminal, app: None, testing: None, editor: None })],
    ];
    for b in batches.iter_mut() {
        let from = b[0].ts;
        b.extend(presents(from));
    }
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let app = rt.block_on(TestApp::new());
    let result = rt.block_on(async {
        let (user, tokens, ids) = account(&app, "UTC", 1).await;
        let mut prev = GENESIS.to_string();
        for b in &batches {
            let up = upload(&app, &tokens[0], sealed(b, &mut prev)).await;
            assert_eq!(up.status, axum::http::StatusCode::OK, "{}", up.body);
        }
        let all: Vec<Event> = batches.concat();
        let (credits, runtime) = reference(&all, &[]);
        assert_eq!(runtime, vec![(t0 + 20.0, t0 + 3.0 * h, p.map(str::to_string), "agent".to_string())]);
        assert!(credits.iter().all(|c| c.0 >= t0 + 17.0 * h || c.1 <= t0 + 4.0 * h), "the pause holds until its end: {credits:?}");
        assert!(credits.iter().any(|c| c.0 >= t0 + 17.0 * h));
        matches_full_rebuild(&app, user, &[(ids[0], all)], true).await
    });
    rt.block_on(app.finish());
    if let Err(e) = result {
        panic!("{e}");
    }
}

// Two focus events share a timestamp before an upload's context: the one uploaded last is the one in front, whichever
// order the database hands equal timestamps back in. Rewriting the first one's row puts it last on disk.
#[test]
fn incremental_equals_full_when_the_focus_before_the_context_shares_its_timestamp() {
    let h = 3600.0;
    let t0 = BASE + h;
    let p = Some("ada/api".to_string());
    let focus = |class: Class, project: Option<String>| Event::new(t0, project, Kind::Focus { class, app: None, testing: None, editor: None });
    let presents = |from: f64| (1..=10).map(move |i| Event::new(from + 60.0 * f64::from(i), None, Kind::Present { input: None, keys: None, injected: None })).collect::<Vec<_>>();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let app = rt.block_on(TestApp::new());
    let result = rt.block_on(async {
        for pair in [[focus(Class::Terminal, p.clone()), focus(Class::Unknown, None)], [focus(Class::Unknown, None), focus(Class::Terminal, p.clone())]] {
            let terminal_last = pair[1].project.is_some();
            let batches = [[pair.to_vec(), presents(t0)].concat(), presents(t0 + 6.0 * h)];
            let (user, tokens, ids) = account(&app, "UTC", 1).await;
            let mut prev = GENESIS.to_string();
            for b in &batches {
                let up = upload(&app, &tokens[0], sealed(b, &mut prev)).await;
                assert_eq!(up.status, axum::http::StatusCode::OK, "{}", up.body);
                let d = ids[0];
                app.exec(&format!(
                    "WITH m AS (DELETE FROM events WHERE device_id = {d} AND seq = (SELECT min(seq) FROM events WHERE device_id = {d}) RETURNING *)
                     INSERT INTO events SELECT * FROM m"
                ))
                .await;
            }
            let all: Vec<Event> = batches.concat();
            assert_eq!(reference(&all, &[]).0.iter().any(|c| c.0 >= t0 + 6.0 * h), terminal_last);
            matches_full_rebuild(&app, user, &[(ids[0], all)], false).await?;
        }
        Ok::<(), String>(())
    });
    rt.block_on(app.finish());
    if let Err(e) = result {
        panic!("{e}");
    }
}

// The agent cd's into another repo mid-turn, so the reply names a different project than the start: the turn's agent
// time stays with the start's project and still ends at the reply.
#[test]
fn agent_time_stays_with_the_turns_start_when_its_reply_names_another_project() {
    let h = 3600.0;
    let t0 = BASE + h;
    let at = |ts: f64, project: Option<&str>, kind: Kind| Event::new(ts, project.map(str::to_string), kind);
    let done = |session: &str| Kind::ReplyDone { session: session.into(), reply_words: 40, tools: 3, files_changed: 1, model: None, wrote: Vec::new() };
    let mut all = vec![
        at(t0, None, Kind::AgentStart { session: "s1".into() }),
        at(t0 + 600.0, Some("ada/api"), done("s1")),
        at(t0 + h, Some("ada/lib"), Kind::AgentStart { session: "s2".into() }),
        at(t0 + h + 600.0, Some("ada/api"), done("s2")),
    ];
    all.extend((1..300).map(|i| at(t0 + 60.0 * f64::from(i) + 1.0, None, Kind::Present { input: None, keys: None, injected: None })));
    all.sort_by(|a, b| a.ts.total_cmp(&b.ts));
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let app = rt.block_on(TestApp::new());
    let result = rt.block_on(async {
        let (user, tokens, ids) = account(&app, "UTC", 1).await;
        let mut prev = GENESIS.to_string();
        for b in all.chunk_by(|a, b| ((a.ts - t0) / h).floor() == ((b.ts - t0) / h).floor()) {
            let up = upload(&app, &tokens[0], sealed(b, &mut prev)).await;
            assert_eq!(up.status, axum::http::StatusCode::OK, "{}", up.body);
        }
        let agent = |s: f64, e: f64, p: Option<&str>| (s, e, p.map(str::to_string), "agent".to_string());
        assert_eq!(reference(&all, &[]).1, vec![agent(t0, t0 + 600.0, None), agent(t0 + h, t0 + h + 600.0, Some("ada/lib"))]);
        matches_full_rebuild(&app, user, &[(ids[0], all)], true).await
    });
    rt.block_on(app.finish());
    if let Err(e) = result {
        panic!("{e}");
    }
}

// An agent started in a folder that is no project (home, ~/Projects) names none on its prompts, agent_starts and replies, and
// its edits name the repos it works in. Prompts and replies at `prompts` and `replies`, edits as (time, project), all in
// session s1 and seconds after t0.
fn parent_folder_log(prompts: &[f64], edits: &[(f64, &str)], replies: &[f64]) -> Vec<Event> {
    let t0 = BASE + 3600.0;
    let at = |ts: f64, project: Option<&str>, kind: Kind| {
        let mut e = Event::new(t0 + ts, project.map(str::to_string), kind);
        e.harness = Some("claude-code".into());
        e
    };
    let present = |ts: f64| Event::new(t0 + ts, None, Kind::Present { input: None, keys: None, injected: None });
    let mut events = vec![Event::new(t0, None, Kind::Focus { class: Class::AgentTerminal, app: None, testing: None, editor: None })];
    for &p in prompts {
        events.push(at(p, None, Kind::Prompt { words: 30, pasted: false, model: None, session: "s1".into(), shape: None, version: None, via: None, permissions: None, text_hash: None, sent: None, sent_from: None }));
        events.push(at(p + 5.0, None, Kind::AgentStart { session: "s1".into() }));
        events.extend([present(p - 60.0), present(p)]);
    }
    for &r in replies {
        events.push(at(r, None, Kind::ReplyDone { session: "s1".into(), reply_words: 100, tools: 2, files_changed: 1, model: None, wrote: Vec::new() }));
        events.extend([present(r + 60.0), present(r + 120.0), present(r + 180.0)]);
    }
    for &(ts, project) in edits {
        events.push(at(ts, Some(project), Kind::AgentEdit { session: "s1".into(), path: "src/main.rs".into(), added: 3, removed: 1 }));
    }
    events.sort_by(|a, b| a.ts.total_cmp(&b.ts));
    events
}

async fn in_pieces(app: &TestApp, events: &[Event], cuts: &[usize]) -> Result<i64, String> {
    let (user, tokens, ids) = account(app, "UTC", 1).await;
    let mut prev = GENESIS.to_string();
    let mut from = 0;
    for &to in cuts.iter().chain([&events.len()]) {
        if to > from {
            let up = upload(app, &tokens[0], sealed(&events[from..to], &mut prev)).await;
            if up.status != axum::http::StatusCode::OK {
                return Err(format!("upload of events {from}..{to} refused: {} {}", up.status, up.body));
            }
            from = to;
        }
    }
    matches_full_rebuild(app, user, &[(ids[0], events.to_vec())], true).await?;
    Ok(user)
}

fn secs_of(rows: &[Row], class: &str, project: Option<&str>) -> f64 {
    rows.iter().filter(|r| r.3 == class && r.2.as_deref() == project).map(|r| r.1 - r.0).sum()
}

// Uploaded in two pieces cut at each event, and in pieces of one event, what is stored is what one rebuild stores, and the
// prompts count under `projects` ("" for none).
fn at_every_boundary(events: Vec<Event>, projects: &[(&str, i64)]) {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let app = RefCell::new(rt.block_on(TestApp::new()));
    let mut all: Vec<Vec<usize>> = (1..events.len()).map(|k| vec![k]).collect();
    all.push((1..events.len()).collect());
    for (n, cuts) in all.iter().enumerate() {
        if n > 0 && n % CASES_PER_APP == 0 {
            let old = app.replace(rt.block_on(TestApp::new()));
            rt.block_on(old.finish());
        }
        let result = rt.block_on(async {
            let user = in_pieces(&app.borrow(), &events, cuts).await?;
            let mut by_project: BTreeMap<String, i64> = BTreeMap::new();
            for ((_, project, _), n) in tool_days(&app.borrow(), user).await {
                *by_project.entry(project).or_default() += n;
            }
            let want: BTreeMap<String, i64> = projects.iter().map(|&(p, n)| (p.to_string(), n)).collect();
            if by_project != want {
                return Err(format!("prompts were counted under {by_project:?}, not {want:?}"));
            }
            Ok(())
        });
        if let Err(e) = result {
            panic!("uploaded cut at {cuts:?} of {} events: {e}", events.len());
        }
    }
    rt.block_on(app.into_inner().finish());
}

#[test]
fn incremental_equals_full_for_an_agent_started_in_a_parent_folder() {
    let events = parent_folder_log(&[100.0, 1500.0], &[(200.0, "ada/snake"), (230.0, "ada/snake")], &[400.0, 1700.0]);
    let (credits, runtime) = reference(&events, &[]);
    assert!(secs_of(&credits, "typing", Some("ada/snake")) > 0.0 && secs_of(&credits, "reading", Some("ada/snake")) > 0.0, "{credits:?}");
    assert_eq!((secs_of(&credits, "typing", None), secs_of(&credits, "reading", None)), (0.0, 0.0));
    assert!(runtime.iter().all(|r| r.2.as_deref() == Some("ada/snake")) && !runtime.is_empty(), "{runtime:?}");
    at_every_boundary(events, &[("ada/snake", 2)]);
}

// The edit that names the repo comes 3.8 hours after the prompt, in an upload of its own, long after the credit it names.
#[test]
fn incremental_equals_full_when_the_edit_that_names_the_project_arrives_hours_after_the_prompt() {
    let h = 3600.0;
    let events = parent_folder_log(&[100.0, 5.0 * h], &[(100.0 + 3.8 * h, "ada/snake"), (5.0 * h + 200.0, "ada/pong")], &[400.0, 5.0 * h + 300.0]);
    let (credits, runtime) = reference(&events, &[]);
    assert!(secs_of(&credits, "typing", Some("ada/snake")) > 0.0 && secs_of(&credits, "typing", Some("ada/pong")) > 0.0, "{credits:?}");
    assert_eq!(runtime.iter().map(|r| r.2.as_deref()).collect::<Vec<_>>(), vec![Some("ada/snake"), Some("ada/pong")]);
    at_every_boundary(events, &[("ada/pong", 1), ("ada/snake", 1)]);
}

#[test]
fn incremental_equals_full_for_a_turn_that_touches_two_repos() {
    let events = parent_folder_log(&[100.0, 2000.0], &[(150.0, "ada/snake"), (170.0, "ada/pong"), (2100.0, "ada/snake")], &[400.0, 2200.0]);
    let (credits, runtime) = reference(&events, &[]);
    assert!(secs_of(&credits, "typing", None) > 0.0 && secs_of(&credits, "typing", Some("ada/snake")) > 0.0, "the first turn stays blank, the second is snake: {credits:?}");
    assert_eq!(runtime.iter().map(|r| r.2.as_deref()).collect::<Vec<_>>(), vec![None, Some("ada/snake")]);
    at_every_boundary(events, &[("", 1), ("ada/snake", 1)]);
}

// Typed on Monday in a chat whose last reply came on Friday, and sent a quarter of an hour later.
#[test]
fn incremental_equals_full_for_a_prompt_written_long_after_the_last_reply() {
    let (t0, sent) = (BASE + 3600.0, BASE + 3600.0 + 70.0 * 3600.0);
    let at = |ts: f64, project: Option<&str>, kind: Kind| {
        let mut e = Event::new(ts, project.map(str::to_string), kind);
        e.harness = Some("claude-code".into());
        e
    };
    let ask = |ts: f64| at(ts, Some("ada/snake"), Kind::Prompt { words: 105, pasted: false, model: None, session: "s1".into(), shape: None, version: None, via: None, permissions: None, text_hash: None, sent: None, sent_from: None });
    let present = |ts: f64| at(ts, None, Kind::Present { input: None, keys: None, injected: None });
    let mut events = vec![at(t0, Some("ada/snake"), Kind::Focus { class: Class::AgentTerminal, app: None, testing: None, editor: None }), present(t0 + 60.0), ask(t0 + 100.0)];
    events.push(at(t0 + 400.0, Some("ada/snake"), Kind::ReplyDone { session: "s1".into(), reply_words: 100, tools: 2, files_changed: 1, model: None, wrote: Vec::new() }));
    events.extend([present(sent - 1020.0), present(sent - 960.0), present(sent - 900.0), ask(sent)]);
    at_every_boundary(events, &[("ada/snake", 2)]);
}

// Turns with no edits of their own take the repo the session's edits within four hours name, or stay blank when there is none.
#[test]
fn incremental_equals_full_for_a_turn_with_no_edits() {
    let h = 3600.0;
    let events = parent_folder_log(&[100.0, 1500.0, 3000.0, 6.0 * h], &[(150.0, "ada/snake")], &[400.0, 1700.0, 3200.0, 6.0 * h + 200.0]);
    let (credits, _) = reference(&events, &[]);
    assert!(secs_of(&credits, "typing", None) > 0.0 && secs_of(&credits, "typing", Some("ada/snake")) > 0.0, "{credits:?}");
    at_every_boundary(events, &[("", 1), ("ada/snake", 3)]);
}

#[test]
fn incremental_equals_full_for_agents_started_in_a_parent_folder() {
    check("parent_folder", 40, Profile { parent_folder: true, long_turns: true, ..REALISTIC }, false, true);
}

#[test]
fn incremental_equals_full_on_two_devices_for_agents_started_in_a_parent_folder() {
    check("parent_folder_two_devices", 20, Profile { parent_folder: true, ..REALISTIC }, true, true);
}

#[tokio::test]
async fn a_late_edit_names_a_session_with_no_prompt_the_way_a_rebuild_does() {
    let app = TestApp::new().await;
    let (user, tokens, ids) = account(&app, "UTC", 1).await;
    let at = |t: f64, project: Option<&str>, kind: Kind| Event::new(BASE + t, project.map(String::from), kind);
    let mut first = vec![
        at(0.0, None, Kind::Focus { class: Class::AgentTerminal, app: None, testing: None, editor: None }),
        at(105.0, None, Kind::AgentStart { session: "s".into() }),
        at(200.0, None, Kind::ReplyDone { session: "s".into(), reply_words: 100, tools: 0, files_changed: 0, model: None, wrote: Vec::new() }),
    ];
    first.extend((1..=10).map(|m| at(60.0 * f64::from(m), None, Kind::Present { input: Some("f".repeat(15)), keys: None, injected: None })));
    first.sort_by(|a, b| a.ts.total_cmp(&b.ts));
    let edit = vec![at(7200.0, Some("ada/snake"), Kind::AgentEdit { session: "s".into(), path: "a.rs".into(), added: 1, removed: 0 })];
    let secs = |spans: BTreeMap<i64, Vec<Row>>, project: Option<&str>| {
        spans.values().flatten().filter(|r| r.2.as_deref() == project).map(|r| r.1 - r.0).sum::<f64>()
    };

    let mut prev = GENESIS.to_string();
    assert_eq!(upload(&app, &tokens[0], sealed(&first, &mut prev)).await.status, axum::http::StatusCode::OK);
    let unnamed = secs(stored(&app, user, "spans").await, None);
    assert!(unnamed > 0.0);
    assert_eq!(upload(&app, &tokens[0], sealed(&edit, &mut prev)).await.status, axum::http::StatusCode::OK);
    let devices = [(ids[0], first.into_iter().chain(edit).collect::<Vec<_>>())];
    matches_full_rebuild(&app, user, &devices, true).await.unwrap();
    assert_eq!(secs(stored(&app, user, "spans").await, Some("ada/snake")), unnamed);
    assert_eq!(secs(stored(&app, user, "spans").await, None), 0.0);
    app.finish().await;
}
