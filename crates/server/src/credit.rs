//! The user row is locked for the day rebuild, so concurrent uploads from two devices of one user
//! serialize there and each sees the other's committed spans.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::Result;
use chrono::{DateTime, Days, NaiveDate, TimeZone};
use chrono_tz::Tz;
use futures_util::{pin_mut, TryStreamExt};
use kairos_core::credit::{agent_turns_renamed, filled_projects_renamed, unsettled_labels, Renames, Rule, CLOCK_SLACK_SECS, FILL_SECS, HERE_CARRY_SECS, PAUSE_MAX_SECS, REVISION, TURN_MAX_SECS};
use kairos_core::event::{App, Event, Kind};
use kairos_core::{union, Interval, IntervalSet};
use serde_json::Value;
use tokio_postgres::types::{Json, ToSql};
use tokio_postgres::{GenericClient, Transaction};

pub const RULE: Rule = Rule::CURRENT;
// Spans that end more than SETTLE before a batch's first event are final, so a new event may only change credit that
// reaches back at most this far: the rule's typing lookback, answer window and edit evidence must each be at most
// SETTLE.
pub(crate) const SETTLE: f64 = 3600.0;
// Credit at or after the cut may depend on events up to this far before it: a reply can be read until read_expiry
// after it finished, and bridging time leans on credit up to BRIDGE_MAX before it (and on input up to two BRIDGE_MAX
// before it), so read_expiry plus BRIDGE_MAX must be at most CONTEXT (a reply from before the loaded events has
// expired by then).
// `credit::tests::the_rule_stays_inside_what_the_server_loads` fails when the defaults outgrow either.
const CONTEXT: f64 = 2.5 * 3600.0;
// How far before the loaded events a turn's start and end are still read, to know which turns run at the edge.
const AGENT_CONTEXT: f64 = 24.0 * 3600.0;
// How far before the loaded events the edits that label a turn are still read (credit_v11): a turn running after the agent
// cut started up to two TURN_MAX before it and took its project from a start one more TURN_MAX before that, and a turn is
// labeled by the edits FILL before its prompt, which is up to TURN_MAX before the start.
const EDIT_CONTEXT: f64 = 3.0 * TURN_MAX_SECS + FILL_SECS;
// A reply on another device counts here when it came up to TURN_MAX after its prompt and a prompt of its session was typed
// here up to HERE_CARRY before that one (credit_v17), so then this much is loaded: the last part finds where it was typed.
const JOIN_CONTEXT: f64 = CONTEXT + TURN_MAX_SECS + HERE_CARRY_SECS + 900.0;
// Two devices' clocks can be this far apart where a query only looks for a device to join with.
const CLOCK_ROOM: f64 = 86_400.0;
/// Stored spans are split to at most this length so range queries can bound start_ts.
pub const MAX_SPAN: f64 = 6.0 * 3600.0;

pub const PRIORITY: &[&str] = &["typing", "editing", "terminal", "testing", "making", "reading", "bridge", "trip", "remote"];

pub fn local_day(tz: Tz, t: f64) -> NaiveDate {
    DateTime::from_timestamp(t.floor() as i64, 0).map_or(NaiveDate::MIN, |d| d.with_timezone(&tz).date_naive())
}

/// Today in every zone chrono-tz knows, for a query to look up by the person's zone name, and today in UTC for any other.
/// Postgres doesn't know every name browsers report (prod's has no Asia/Calcutta), so a query can't work it out itself.
pub fn todays(t: f64) -> (Vec<&'static str>, Vec<NaiveDate>, NaiveDate) {
    let zones = chrono_tz::TZ_VARIANTS.iter();
    (zones.clone().map(|z| z.name()).collect(), zones.map(|&z| local_day(z, t)).collect(), local_day(chrono_tz::UTC, t))
}

/// Local midnight, or the first valid local time after it on DST-gap days.
pub fn day_start(tz: Tz, d: NaiveDate) -> f64 {
    for h in 0..4 {
        if let Some(t) = d.and_hms_opt(h, 0, 0).and_then(|n| tz.from_local_datetime(&n).earliest()) {
            return t.timestamp() as f64;
        }
    }
    d.and_hms_opt(0, 0, 0).map_or(0.0, |n| n.and_utc().timestamp() as f64)
}

fn next_day(d: NaiveDate) -> NaiveDate {
    d.checked_add_days(Days::new(1)).unwrap_or(d)
}

#[derive(Debug, Clone)]
pub(crate) struct Piece {
    pub(crate) start: f64,
    pub(crate) end: f64,
    pub(crate) project: Option<String>,
    pub(crate) class: String,
}

fn split(start: f64, end: f64) -> impl Iterator<Item = (f64, f64)> {
    let n = ((end - start) / MAX_SPAN).ceil().max(1.0) as usize;
    let step = (end - start) / n as f64;
    (0..n).map(move |i| (start + step * i as f64, if i + 1 == n { end } else { start + step * (i + 1) as f64 }))
}

/// Runs inside the upload transaction, which holds the device row lock.
pub async fn recompute_device(tx: &Transaction<'_>, device_id: i64, user_id: i64, from: f64, to: f64) -> Result<()> {
    recompute_with_viewers(tx, device_id, user_id, from, to, true).await
}

async fn recompute_with_viewers(tx: &Transaction<'_>, device_id: i64, user_id: i64, from: f64, to: f64, update_days: bool) -> Result<()> {
    recompute_device_inner(tx, device_id, user_id, from, to, update_days).await?;
    // What an agent did here can count on the device the person typed to it from (credit_v17).
    let viewers = t3_viewers(tx, device_id, user_id, from).await?;
    if viewers.is_empty() {
        return Ok(());
    }
    let from = from.min(unsettled(tx, device_id, from).await?.0);
    for (id, clock) in viewers {
        recompute_device_inner(tx, id, user_id, clock.shift(from), clock.shift(to), update_days).await?;
    }
    Ok(())
}

/// Turns times on one device's clock into another's, by how far each was behind the server's (see `networks::clock`).
pub struct Clock {
    of: Vec<(f64, f64)>,
    to: Vec<(f64, f64)>,
}

impl Clock {
    async fn between(c: &(impl GenericClient + Sync), of: i64, to: i64) -> Result<Clock> {
        let rows = c.query("SELECT device_id, since, skew FROM device_clocks WHERE device_id IN ($1, $2) ORDER BY since", &[&of, &to]).await?;
        let rows_of = |id: i64| rows.iter().filter(|r| r.get::<_, i64>(0) == id).map(|r| (r.get(1), r.get(2))).collect();
        Ok(Clock { of: rows_of(of), to: rows_of(to) })
    }

    fn back(self) -> Clock {
        Clock { of: self.to, to: self.of }
    }

    pub fn shift(&self, t: f64) -> f64 {
        let of = self.of[..self.of.partition_point(|r| r.0 <= t)].last().or(self.of.first());
        let Some(at) = of.map(|r| t + r.1) else { return t };
        let to = self.to.iter().rfind(|r| r.0 + r.1 <= at).or(self.to.first());
        // Closer than this the rule allows for, and what an upload takes to get here is in both.
        to.map(|r| at - r.1).filter(|x| (x - t).abs() > CLOCK_SLACK_SECS).unwrap_or(t)
    }
}

/// The person's other devices that had T3 Code in front around what this one sent from `from` on, when an agent here got
/// a prompt from the T3 Code app.
pub async fn t3_viewers(c: &(impl GenericClient + Sync), device_id: i64, user_id: i64, from: f64) -> Result<Vec<(i64, Clock)>> {
    let rows = c
        .query(
            "SELECT d.id FROM devices d WHERE d.user_id = $1 AND d.id <> $2
                AND EXISTS (SELECT 1 FROM events e WHERE e.device_id = $2 AND e.kind = 'prompt' AND e.ts >= $3 AND e.body->>'via' = 't3_code')
                AND (EXISTS (SELECT 1 FROM events e WHERE e.device_id = d.id AND e.kind = 'focus' AND e.ts >= $3 AND e.body->>'app' = 't3_code')
                  OR 't3_code' = (SELECT e.body->>'app' FROM events e WHERE e.device_id = d.id AND e.kind = 'focus' AND e.ts < $3 ORDER BY e.ts DESC, e.seq DESC LIMIT 1))
             ORDER BY d.id",
            &[&user_id, &device_id, &(from - TURN_MAX_SECS - HERE_CARRY_SECS - CLOCK_ROOM)],
        )
        .await?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let id = r.get(0);
        out.push((id, Clock::between(c, device_id, id).await?));
    }
    Ok(out)
}

/// The person's other devices where an agent got a prompt from the T3 Code app since `since`.
pub async fn t3_hosts(c: &(impl GenericClient + Sync), device_id: i64, user_id: i64, since: f64) -> Result<Vec<i64>> {
    let rows = c
        .query(
            "SELECT d.id FROM devices d WHERE d.user_id = $1 AND d.id <> $2
                AND EXISTS (SELECT 1 FROM events e WHERE e.device_id = d.id AND e.kind = 'prompt' AND e.ts >= $3 AND e.body->>'via' = 't3_code')
             ORDER BY d.id",
            &[&user_id, &device_id, &(since - CLOCK_ROOM)],
        )
        .await?;
    Ok(rows.iter().map(|r| r.get(0)).collect())
}

/// What each of `hosts`' agents were asked and answered in [since, until), and the edits that name their projects, on this
/// device's clock, with each event's seq: `Rule::apply_with`'s `elsewhere`.
pub async fn t3_turns(c: &(impl GenericClient + Sync), device_id: i64, hosts: &[i64], since: f64, until: f64) -> Result<Vec<(i64, Vec<(i64, Event)>)>> {
    let mut out = Vec::with_capacity(hosts.len());
    for &host in hosts {
        let clock = Clock::between(c, device_id, host).await?;
        let (since, until) = (clock.shift(since), clock.shift(until));
        let clock = clock.back();
        let rows = c
            .query(
                "SELECT seq, body FROM events WHERE device_id = $1 AND ts < $4 AND (ts >= $2 AND kind IN ('prompt', 'agent_start', 'reply_done', 'answered')
                    OR ts >= $3 AND kind = 'agent_edit') ORDER BY seq",
                &[&host, &since, &(since - EDIT_CONTEXT), &until],
            )
            .await?;
        let mut events: Vec<(i64, Event)> = rows.into_iter().filter_map(|r| Some((r.get(0), serde_json::from_value(r.get(1)).ok()?))).collect();
        for (_, e) in &mut events {
            e.ts = clock.shift(e.ts);
            match &mut e.kind {
                Kind::Prompt { sent: Some(at), .. } | Kind::Answered { asked: at, .. } => *at = clock.shift(*at),
                _ => {}
            }
        }
        out.push((host, events));
    }
    Ok(out)
}

/// The events before `until` that decide a device's credit after `cut`, and those of the devices whose agents it showed in T3 Code.
pub async fn load(c: &(impl GenericClient + Sync), device_id: i64, user_id: i64, cut: f64, until: f64) -> Result<(Vec<Event>, Vec<Vec<Event>>)> {
    // An agent turn that runs at the cut is rewritten from its start (below), and where it ends depends on every event
    // up to TURN_MAX after it.
    let ctx = cut - CONTEXT.max(TURN_MAX_SECS);
    let hosts = t3_hosts(c, device_id, user_id, cut - JOIN_CONTEXT).await?;
    let ctx = if hosts.is_empty() { ctx } else { cut - JOIN_CONTEXT };
    let params: [&(dyn ToSql + Sync); 6] = [&device_id, &ctx, &(ctx - AGENT_CONTEXT), &(ctx - PAUSE_MAX_SECS), &(ctx - EDIT_CONTEXT), &until];
    let rows = c
        .query_raw(
            "(SELECT seq, body FROM events WHERE device_id = $1 AND ts < $2 AND kind = 'focus' ORDER BY ts DESC, seq DESC LIMIT 1)
             UNION ALL (SELECT seq, body FROM events WHERE device_id = $1 AND ts >= $4 AND ts < $2 AND kind IN ('pause', 'resume'))
             UNION ALL (SELECT seq, body FROM events WHERE device_id = $1 AND ts >= $3 AND ts < $2 AND kind IN ('agent_start', 'prompt', 'reply_done'))
             UNION ALL (SELECT seq, body FROM events WHERE device_id = $1 AND ts >= $5 AND ts < $2 AND kind = 'agent_edit')
             UNION ALL (SELECT seq, body FROM events WHERE device_id = $1 AND ts >= $2 AND ts < $6)",
            params.iter().map(|p| *p as &dyn ToSql),
        )
        .await?;
    pin_mut!(rows);
    // A full rebuild reads a device's whole history, so rows are decoded as they arrive and only the events are kept.
    let mut events: Vec<(i64, Event)> = Vec::new();
    while let Some(r) = rows.try_next().await? {
        if let Ok(Json(e)) = r.try_get(1) {
            events.push((r.get(0), e));
        }
    }
    events.sort_by_key(|e| e.0);
    let events: Vec<Event> = events.into_iter().map(|(_, e)| e).collect();
    let shows_t3 = events.iter().any(|e| matches!(e.kind, Kind::Focus { app: Some(App::T3Code), .. }));
    let elsewhere = if shows_t3 { t3_turns(c, device_id, &hosts, ctx, until).await? } else { Vec::new() }
        .into_iter()
        .map(|(_, events)| events.into_iter().map(|(_, e)| e).collect())
        .collect();
    Ok((events, elsewhere))
}

/// The device's approved late prompts that can matter after `cut`.
async fn approved(c: &(impl GenericClient + Sync), device_id: i64, cut: f64) -> Result<Vec<Event>> {
    let rows = c
        .query(
            "SELECT e.body FROM late_prompts l JOIN events e ON e.device_id = l.device_id AND e.seq = l.seq
             WHERE l.device_id = $1 AND l.approved AND e.kind = 'late_prompt' ORDER BY l.seq",
            &[&device_id],
        )
        .await?;
    let late = rows.into_iter().filter_map(|r| serde_json::from_value(r.get(0)).ok());
    // Not further back than prompts are loaded, or one that was recorded would look missing.
    Ok(late.filter(|e: &Event| matches!(e.kind, Kind::LatePrompt { at, .. } if at >= cut - CONTEXT.max(TURN_MAX_SECS))).collect())
}

async fn recompute_device_inner(tx: &Transaction<'_>, device_id: i64, user_id: i64, from: f64, to: f64, update_days: bool) -> Result<()> {
    let mut phases = crate::util::Phases::new();
    let tz = lock_user(tx, user_id).await?;
    phases.mark("lock_user");
    // An event that names no project is labeled by its session's edits, which can arrive later (credit_v11), so the
    // credit of an event whose turn or FILL window reaches `from` is stored again from where it begins.
    let (label_cut, label_agent) = unsettled(tx, device_id, from).await?;
    phases.mark("unsettled");
    let cut = (from - SETTLE).min(label_cut);
    let (mut events, elsewhere) = load(tx, device_id, user_id, cut, f64::INFINITY).await?;
    kairos_core::credit::with_late(&mut events, &approved(tx, device_id, cut).await?);
    let n_events = events.len() + elsewhere.iter().map(Vec::len).sum::<usize>();
    phases.mark("load_events");
    let renames = renames(tx, user_id).await?;

    let compute = move || {
        let mut raw = RULE.apply_renamed(&events, &elsewhere, &renames);
        raw.retain(|c| c.end > cut && c.end > c.start);
        raw.sort_by(|a, b| a.start.total_cmp(&b.start));
        let mut coalesced: Vec<(f64, f64, Option<String>, &'static str)> = Vec::with_capacity(raw.len());
        for c in raw {
            let s = c.start.max(cut);
            let e = c.end;
            if e <= s {
                continue;
            }
            let cls = c.class.as_str();
            match coalesced.last_mut() {
                Some(last) if last.1 == s && last.3 == cls && last.2 == c.project => {
                    last.1 = last.1.max(e);
                }
                _ => coalesced.push((s, e, c.project, cls)),
            }
        }
        let credits: Vec<Piece> = coalesced
            .into_iter()
            .flat_map(|(s, e, project, cls)| {
                split(s, e).map(move |(s, e)| Piece { start: s, end: e, project: project.clone(), class: cls.into() })
            })
            .filter(|p| p.end > p.start)
            .collect();

        let turns: Vec<(Option<String>, (f64, f64))> = agent_turns_renamed(&events, &renames).into_iter().map(|(iv, project)| (project.map(str::to_string), iv)).collect();
        // A turn's agent time grows until it ends, which can be up to TURN_MAX after it started, so one that runs at the
        // cut is stored again from its start.
        let agent_cut = turns.iter().filter(|(_, (s, e))| *s < cut && *e > cut).map(|(_, (s, _))| *s).fold(cut, f64::min).min(label_agent);
        let mut runtime: HashMap<Option<String>, Vec<(f64, f64)>> = HashMap::new();
        for (project, iv) in turns {
            runtime.entry(project).or_default().push(iv);
        }
        let agents: Vec<Piece> = runtime
            .into_iter()
            .flat_map(|(project, ivs)| union(ivs).into_iter().map(move |iv| (project.clone(), iv)))
            .filter(|(_, (_, e))| *e > agent_cut)
            .flat_map(|(project, (s, e))| {
                split(s.max(agent_cut), e).map(move |(s, e)| Piece { start: s, end: e, project: project.clone(), class: "agent".into() })
            })
            .filter(|p| p.end > p.start)
            .collect();
        let last_prompt = events.iter().filter(|e| matches!(e.kind, Kind::Prompt { .. }) && e.ts.is_finite()).map(|e| e.ts).fold(f64::NEG_INFINITY, f64::max);
        (credits, agents, agent_cut, last_prompt)
    };
    let (credits, agents, agent_cut, last_prompt) = tokio::task::spawn_blocking(compute).await?;

    phases.mark("rule");
    // A prompt's label can depend on edits after it, so the tool days reach every prompt loaded.
    let mut hi = to.max(cut).max(last_prompt);
    for (table, cut) in [("spans", cut), ("agent_spans", agent_cut)] {
        let floor = cut - MAX_SPAN;
        let old: Option<f64> = tx
            .query_one(&format!("SELECT max(end_ts) FROM {table} WHERE device_id = $1 AND start_ts >= $3 AND end_ts > $2"), &[&device_id, &cut, &floor])
            .await?
            .get(0);
        hi = hi.max(old.unwrap_or(cut));
        tx.execute(&format!("DELETE FROM {table} WHERE device_id = $1 AND start_ts >= $2"), &[&device_id, &cut]).await?;
        tx.execute(&format!("UPDATE {table} SET end_ts = $2 WHERE device_id = $1 AND start_ts >= $3 AND end_ts > $2"), &[&device_id, &cut, &floor]).await?;
    }

    phases.mark("replace_old_spans");
    let starts: Vec<f64> = credits.iter().map(|p| p.start).collect();
    let ends: Vec<f64> = credits.iter().map(|p| p.end).collect();
    let projects: Vec<Option<&str>> = credits.iter().map(|p| p.project.as_deref()).collect();
    let classes: Vec<&str> = credits.iter().map(|p| p.class.as_str()).collect();
    tx.execute(
        "INSERT INTO spans (device_id, user_id, start_ts, end_ts, project, class, rule)
         SELECT $1, $2, s, e, p, c, $7 FROM UNNEST($3::float8[], $4::float8[], $5::text[], $6::text[]) AS t(s, e, p, c)",
        &[&device_id, &user_id, &starts, &ends, &projects, &classes, &RULE.name()],
    )
    .await?;
    phases.mark("insert_spans");
    let starts: Vec<f64> = agents.iter().map(|p| p.start).collect();
    let ends: Vec<f64> = agents.iter().map(|p| p.end).collect();
    let projects: Vec<Option<&str>> = agents.iter().map(|p| p.project.as_deref()).collect();
    tx.execute(
        "INSERT INTO agent_spans (device_id, user_id, start_ts, end_ts, project)
         SELECT $1, $2, s, e, p FROM UNNEST($3::float8[], $4::float8[], $5::text[]) AS t(s, e, p)",
        &[&device_id, &user_id, &starts, &ends, &projects],
    )
    .await?;

    phases.mark("insert_agent_spans");
    hi = credits.iter().chain(&agents).map(|p| p.end).fold(hi, f64::max);
    let days = if update_days {
        rebuild_days(tx, user_id, tz, local_day(tz, agent_cut), local_day(tz, hi)).await
    } else {
        Ok(())
    };
    phases.mark("rebuild_days");
    if let Some(ms) = phases.slow() {
        tracing::warn!(device_id, user_id, events = n_events, spans = credits.len(), agent_spans = agents.len(), ms = %format!("{ms:.1}"), steps = %phases, "slow credit recompute");
    }
    days
}

async fn renames(tx: &Transaction<'_>, user_id: i64) -> Result<Renames> {
    let rows = tx.query("SELECT alias, canonical FROM project_aliases WHERE user_id = $1", &[&user_id]).await?;
    Ok(rows.iter().map(|r| (r.get(0), r.get(1))).collect())
}

/// credit_v11's labels of events before `from` that a batch starting there can still change: where credit they label begins
/// and where the first agent_start among them is.
async fn unsettled(tx: &Transaction<'_>, device_id: i64, from: f64) -> Result<(f64, f64)> {
    let rows = tx
        .query(
            "SELECT body FROM events WHERE device_id = $1 AND ts >= $2 AND kind IN ('prompt', 'agent_start', 'reply_done', 'answered') ORDER BY seq",
            &[&device_id, &(from - 2.0 * TURN_MAX_SECS)],
        )
        .await?;
    let events: Vec<Event> = rows.into_iter().filter_map(|r| serde_json::from_value(r.get(0)).ok()).collect();
    Ok(unsettled_labels(&events, from))
}

/// Counts again the devices whose frame edits reached past their rewind allowance (`devices.recount_from`), locked the
/// way an upload locks its device. One that fails is left for the next run without holding up the rest.
pub async fn recount_later(st: &crate::St) -> Result<usize> {
    decided_late(&st.pool).await?;
    let mut after = 0i64;
    let mut done = 0;
    loop {
        let next = st.pool.get().await?.query_opt("SELECT id FROM devices WHERE recount_from IS NOT NULL AND id > $1 ORDER BY id LIMIT 1", &[&after]).await?;
        let Some(row) = next else { return Ok(done) };
        after = row.get(0);
        match recount(&st.pool, after).await {
            Ok(Some(user_id)) => {
                done += 1;
                crate::live::publish(st, user_id);
            }
            Ok(None) => {}
            Err(e) => tracing::warn!(device_id = after, error = format!("{e:#}"), "recount failed"),
        }
    }
}

/// Has the devices with newly decided late prompts counted again from the first of them, or the reply before it.
async fn decided_late(pool: &deadpool_postgres::Pool) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "WITH done AS (UPDATE late_prompts SET counted = true WHERE NOT counted RETURNING device_id, seq),
             since AS (SELECT device_id, min(LEAST((e.body->>'at')::float8, CASE WHEN jsonb_typeof(e.body->'reply_at') = 'number' THEN (e.body->>'reply_at')::float8 END)) AS at FROM done JOIN events e USING (device_id, seq)
                       WHERE jsonb_typeof(e.body->'at') = 'number' GROUP BY device_id)
             UPDATE devices d SET recount_from = LEAST(d.recount_from, s.at) FROM since s WHERE d.id = s.device_id",
            &[],
        )
        .await?;
    Ok(())
}

async fn recount(pool: &deadpool_postgres::Pool, id: i64) -> Result<Option<i64>> {
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let Some(r) = tx.query_opt("SELECT user_id, recount_from, last_event_ts FROM devices WHERE id = $1 AND recount_from IS NOT NULL FOR NO KEY UPDATE", &[&id]).await? else {
        return Ok(None);
    };
    let (user_id, from, last): (i64, f64, Option<f64>) = (r.get(0), r.get(1), r.get(2));
    recompute_device(&tx, id, user_id, from, last.unwrap_or(from).max(from)).await?;
    tx.execute("UPDATE devices SET recount_from = NULL WHERE id = $1", &[&id]).await?;
    tx.commit().await?;
    Ok(Some(user_id))
}

pub async fn lock_user(tx: &Transaction<'_>, user_id: i64) -> Result<Tz> {
    let tz: String = tx.query_one("SELECT timezone FROM users WHERE id = $1 FOR NO KEY UPDATE", &[&user_id]).await?.get(0);
    Ok(tz.parse().unwrap_or(chrono_tz::UTC))
}

pub async fn rebuild_user(pool: &deadpool_postgres::Pool, user_id: i64) -> Result<()> {
    let started = std::time::Instant::now();
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let tz = lock_user(&tx, user_id).await?;
    let devices = tx
        .query(
            "SELECT d.id, min(e.ts), max(e.ts) FROM devices d JOIN events e ON e.device_id = d.id
             WHERE d.user_id = $1 GROUP BY d.id",
            &[&user_id],
        )
        .await?;
    for r in &devices {
        recompute_device_inner(&tx, r.get(0), user_id, r.get(1), r.get(2), false).await?;
    }
    rebuild_all(&tx, user_id, tz).await?;
    tx.execute("UPDATE users SET credit_revision = $2 WHERE id = $1", &[&user_id, &REVISION]).await?;
    tx.commit().await?;
    if let Some(ms) = crate::util::slow_since(started) {
        tracing::warn!(user_id, devices = devices.len(), ms = %format!("{ms:.1}"), "slow credit rebuild");
    }
    Ok(())
}

/// Each user is tried once per call, so one that fails doesn't stop the rest.
pub async fn rebuild_stale(pool: &deadpool_postgres::Pool) -> Result<usize> {
    let mut after = 0i64;
    let mut done = 0;
    loop {
        let next = pool
            .get()
            .await?
            .query_opt("SELECT id FROM users WHERE credit_revision < $1 AND id > $2 ORDER BY id LIMIT 1", &[&REVISION, &after])
            .await?;
        let Some(row) = next else { return Ok(done) };
        after = row.get(0);
        match rebuild_user(pool, after).await {
            Ok(()) => done += 1,
            Err(e) => tracing::warn!(user_id = after, error = format!("{e:#}"), "credit rebuild failed"),
        }
    }
}

/// Moves the stored credit of a person whose `ids` go by other names now (`aliases::refresh`).
pub async fn rebuild_renamed(tx: &Transaction<'_>, user_id: i64, tz: Tz, ids: &[String]) -> Result<()> {
    // Spans keep the id they were recorded with. Only a turn that names no project can be named differently: by a session
    // whose edits name several ids, which are one project or stop being one.
    let devices = tx
        .query(
            "SELECT device_id, min(at) FROM (
                SELECT e.device_id, min(e.ts) FILTER (WHERE e.kind = 'agent_edit') AS at
                FROM events e JOIN devices d ON d.id = e.device_id
                WHERE d.user_id = $1 AND e.kind IN ('agent_edit', 'prompt', 'agent_start', 'reply_done', 'answered')
                GROUP BY e.device_id, e.body->>'session'
                HAVING bool_or(e.kind = 'agent_edit' AND e.project = ANY($2)) AND bool_or(e.kind <> 'agent_edit' AND e.project IS NULL)
                    AND count(DISTINCT e.project) FILTER (WHERE e.kind = 'agent_edit') > 1) s
             GROUP BY device_id ORDER BY device_id",
            &[&user_id, &ids],
        )
        .await?;
    for r in &devices {
        let from: f64 = r.get(1);
        recompute_with_viewers(tx, r.get(0), user_id, from, from, false).await?;
    }
    rebuild_all(tx, user_id, tz).await
}

pub async fn rebuild_all(tx: &Transaction<'_>, user_id: i64, tz: Tz) -> Result<()> {
    tx.execute("DELETE FROM user_days WHERE user_id = $1", &[&user_id]).await?;
    tx.execute("DELETE FROM user_tool_days WHERE user_id = $1", &[&user_id]).await?;
    let r = tx
        .query_one(
            "SELECT min(lo), max(hi) FROM (
                SELECT min(start_ts) lo, max(end_ts) hi FROM spans WHERE user_id = $1
                UNION ALL SELECT min(start_ts), max(end_ts) FROM agent_spans WHERE user_id = $1
                UNION ALL SELECT min(e.ts), max(e.ts) FROM events e JOIN devices d ON d.id = e.device_id
                    WHERE d.user_id = $1 AND e.kind = 'prompt') x",
            &[&user_id],
        )
        .await?;
    let (lo, hi): (Option<f64>, Option<f64>) = (r.get(0), r.get(1));
    if let (Some(lo), Some(hi)) = (lo, hi) {
        rebuild_days(tx, user_id, tz, local_day(tz, lo), local_day(tz, hi)).await?;
    }
    Ok(())
}

struct GroupedSpans {
    meta: Vec<(i64, Option<String>, String)>,
    items: Vec<(f64, f64, usize)>,
}

async fn load_grouped(tx: &Transaction<'_>, table: &str, user_id: i64, lo: f64, hi: f64, aliases: &HashMap<String, String>) -> Result<GroupedSpans> {
    let (select, group_by) = if table == "spans" {
        ("device_id, project, class, array_agg(start_ts), array_agg(end_ts)", "device_id, project, class")
    } else {
        ("device_id, project, 'agent'::text, array_agg(start_ts), array_agg(end_ts)", "device_id, project")
    };
    let rows = tx
        .query(
            &format!(
                "SELECT {select} FROM {table}
                 WHERE user_id = $1 AND start_ts >= $2 AND start_ts < $3 AND end_ts > $4
                 GROUP BY {group_by}"
            ),
            &[&user_id, &(lo - MAX_SPAN), &hi, &lo],
        )
        .await?;
    let mut meta = Vec::with_capacity(rows.len());
    let mut items = Vec::new();
    for r in &rows {
        let device_id: i64 = r.get(0);
        let project: Option<String> = r.get(1);
        let project = project.map(|p| aliases.get(&p).cloned().unwrap_or(p));
        let class: String = r.get(2);
        let starts: Vec<f64> = r.get(3);
        let ends: Vec<f64> = r.get(4);
        let idx = meta.len();
        meta.push((device_id, project, class));
        items.reserve(starts.len());
        for (s, e) in starts.into_iter().zip(ends) {
            let s = s.max(lo);
            let e = e.min(hi);
            if e > s {
                items.push((s, e, idx));
            }
        }
    }
    Ok(GroupedSpans { meta, items })
}

fn merge_sorted_intervals(a: &[Interval], b: &[Interval]) -> Vec<Interval> {
    let mut out: Vec<Interval> = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        let next = match (a.get(i), b.get(j)) {
            (Some(&x), Some(&y)) if x.0 <= y.0 => {
                i += 1;
                x
            }
            (_, Some(&y)) => {
                j += 1;
                y
            }
            (Some(&x), None) => {
                i += 1;
                x
            }
            (None, None) => break,
        };
        match out.last_mut() {
            Some(last) if next.0 <= last.1 => last.1 = last.1.max(next.1),
            _ => out.push(next),
        }
    }
    out
}

fn is_disjoint_sorted(pieces: &[(i64, Piece)]) -> bool {
    let mut prev_end = f64::NEG_INFINITY;
    for (_, p) in pieces {
        if p.end <= p.start || p.start < prev_end {
            return false;
        }
        prev_end = p.end;
    }
    true
}

/// Earlier groups win, then lower device ids, then projects in name order. Where stored spans start
/// depends on how uploads cut them up, so it must not decide who gets a second.
pub(crate) fn carve(mut pieces: Vec<(i64, Piece)>, rank: impl Fn(&Piece) -> usize) -> Vec<(i64, Piece)> {
    if pieces.len() <= 1 {
        return pieces.into_iter().filter(|(_, p)| p.end > p.start).collect();
    }
    if is_disjoint_sorted(&pieces) {
        return pieces;
    }
    pieces.sort_by(|a, b| a.1.start.total_cmp(&b.1.start));
    if is_disjoint_sorted(&pieces) {
        return pieces;
    }
    let mut by_rank: BTreeMap<usize, Vec<(i64, Piece)>> = BTreeMap::new();
    for item in pieces {
        if item.1.end > item.1.start {
            by_rank.entry(rank(&item.1)).or_default().push(item);
        }
    }
    let mut covered: Vec<Interval> = Vec::new();
    let mut out = Vec::new();
    let mut added: Vec<Interval> = Vec::new();
    let mut gaps: Vec<Interval> = Vec::new();
    for (_, mut grp) in by_rank {
        if is_disjoint_sorted(&grp) {
            added.clear();
            let mut ci = 0usize;
            for (device, p) in grp {
                let mut cur = p.start;
                while ci < covered.len() && covered[ci].1 <= cur {
                    ci += 1;
                }
                let mut k = ci;
                let mut pushed = false;
                while k < covered.len() && covered[k].0 < p.end {
                    let (cs, ce) = covered[k];
                    if cs > cur {
                        out.push((device, Piece { start: cur, end: cs, project: p.project.clone(), class: p.class.clone() }));
                        added.push((cur, cs));
                        pushed = true;
                    }
                    cur = cur.max(ce);
                    k += 1;
                }
                if p.end > cur {
                    if !pushed {
                        out.push((device, Piece { start: cur, end: p.end, ..p }));
                    } else {
                        out.push((device, Piece { start: cur, end: p.end, project: p.project, class: p.class }));
                    }
                    added.push((cur, p.end));
                }
            }
            if !added.is_empty() {
                covered = if covered.is_empty() {
                    let mut m: Vec<Interval> = Vec::with_capacity(added.len());
                    for &iv in &added {
                        match m.last_mut() {
                            Some(last) if iv.0 <= last.1 => last.1 = last.1.max(iv.1),
                            _ => m.push(iv),
                        }
                    }
                    m
                } else {
                    merge_sorted_intervals(&covered, &added)
                };
            }
        } else {
            grp.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.project.cmp(&b.1.project)).then(a.1.start.total_cmp(&b.1.start)));
            let mut set = IntervalSet::from_sorted(&covered);
            for (device, p) in grp {
                set.carve_into(p.start, p.end, 0.0, &mut gaps);
                if gaps.len() == 1 {
                    let (s, e) = gaps[0];
                    out.push((device, Piece { start: s, end: e, ..p }));
                } else {
                    for &(s, e) in &gaps {
                        out.push((device, Piece { start: s, end: e, ..p.clone() }));
                    }
                }
            }
            covered = set.into_vec();
        }
    }
    out
}

pub(crate) fn credit_rank_str(class: &str) -> usize {
    PRIORITY.iter().position(|c| *c == class).unwrap_or(PRIORITY.len())
}

fn is_disjoint_sorted_indexed(items: &[(f64, f64, usize)]) -> bool {
    let mut prev_end = f64::NEG_INFINITY;
    for &(s, e, _) in items {
        if e <= s || s < prev_end {
            return false;
        }
        prev_end = e;
    }
    true
}

/// Like `carve`, operating on `(start, end, group_idx)` so callers avoid per-span `String` clones.
/// Output intervals are pairwise disjoint and sorted by `start`.
pub(crate) fn carve_indexed<'a>(
    mut items: Vec<(f64, f64, usize)>,
    rank: impl Fn(usize) -> usize,
    device: impl Fn(usize) -> i64,
    project: impl Fn(usize) -> Option<&'a str>,
) -> Vec<(f64, f64, usize)> {
    items.retain(|&(s, e, _)| e > s);
    if items.len() <= 1 {
        return items;
    }
    if is_disjoint_sorted_indexed(&items) {
        return items;
    }
    // Stable, so spans that tie on everything the carve orders by keep the order they were read in.
    items.sort_by(|a, b| a.0.total_cmp(&b.0));
    if is_disjoint_sorted_indexed(&items) {
        return items;
    }
    let mut by_rank: BTreeMap<usize, Vec<(f64, f64, usize)>> = BTreeMap::new();
    for item in items {
        by_rank.entry(rank(item.2)).or_default().push(item);
    }
    let mut covered: Vec<Interval> = Vec::new();
    let mut out: Vec<(f64, f64, usize)> = Vec::new();
    let mut added: Vec<Interval> = Vec::new();
    let mut gaps: Vec<Interval> = Vec::new();
    for (_, mut grp) in by_rank {
        if is_disjoint_sorted_indexed(&grp) {
            added.clear();
            let mut ci = 0usize;
            for (start, end, g) in grp {
                let mut cur = start;
                while ci < covered.len() && covered[ci].1 <= cur {
                    ci += 1;
                }
                let mut k = ci;
                while k < covered.len() && covered[k].0 < end {
                    let (cs, ce) = covered[k];
                    if cs > cur {
                        out.push((cur, cs, g));
                        added.push((cur, cs));
                    }
                    cur = cur.max(ce);
                    k += 1;
                }
                if end > cur {
                    out.push((cur, end, g));
                    added.push((cur, end));
                }
            }
            if !added.is_empty() {
                covered = if covered.is_empty() {
                    let mut m: Vec<Interval> = Vec::with_capacity(added.len());
                    for &iv in &added {
                        match m.last_mut() {
                            Some(last) if iv.0 <= last.1 => last.1 = last.1.max(iv.1),
                            _ => m.push(iv),
                        }
                    }
                    m
                } else {
                    merge_sorted_intervals(&covered, &added)
                };
            }
        } else {
            grp.sort_by(|a, b| device(a.2).cmp(&device(b.2)).then(project(a.2).cmp(&project(b.2))).then(a.0.total_cmp(&b.0)));
            let mut set = IntervalSet::from_sorted(&covered);
            for (start, end, g) in grp {
                set.carve_into(start, end, 0.0, &mut gaps);
                for &(s, e) in &gaps {
                    out.push((s, e, g));
                }
            }
            covered = set.into_vec();
        }
    }
    out.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    out
}

fn add_grouped_by_day(
    out: &mut BTreeMap<(NaiveDate, String, String), f64>,
    tz: Tz,
    meta: &[(i64, Option<String>, String)],
    items: &[(f64, f64, usize)],
) {
    let mut by_idx: BTreeMap<(NaiveDate, usize), f64> = BTreeMap::new();
    let mut cached: Option<(f64, f64, NaiveDate)> = None;
    for &(start, end, g) in items {
        let mut t = start;
        while t < end {
            let (day, day_end) = match cached {
                Some((lo, hi, d)) if t >= lo && t < hi => (d, hi),
                _ => {
                    let d = local_day(tz, t);
                    let lo = day_start(tz, d);
                    let hi = day_start(tz, next_day(d));
                    if hi > lo {
                        cached = Some((lo, hi, d));
                    }
                    (d, hi)
                }
            };
            let cut = if day_end <= t { end } else { end.min(day_end) };
            *by_idx.entry((day, g)).or_default() += cut - t;
            t = cut;
        }
    }
    for ((day, g), secs) in by_idx {
        let (_, proj, cls) = &meta[g];
        *out.entry((day, proj.clone().unwrap_or_default(), cls.clone())).or_default() += secs;
    }
}

#[cfg(test)]
fn add_by_day(out: &mut BTreeMap<(NaiveDate, String, String), f64>, tz: Tz, p: &Piece) {
    let meta = [(0i64, p.project.clone(), p.class.clone())];
    add_grouped_by_day(out, tz, &meta, &[(p.start, p.end, 0)]);
}

pub(crate) fn credit_rank(p: &Piece) -> usize {
    credit_rank_str(&p.class)
}

pub async fn rebuild_days(tx: &Transaction<'_>, user_id: i64, tz: Tz, first: NaiveDate, last: NaiveDate) -> Result<()> {
    let lo = day_start(tz, first);
    let hi = day_start(tz, next_day(last));
    let alias_rows = tx.query("SELECT alias, canonical FROM project_aliases WHERE user_id = $1", &[&user_id]).await?;
    let aliases: HashMap<String, String> = alias_rows.iter().map(|r| (r.get(0), r.get(1))).collect();
    let raw_credit = load_grouped(tx, "spans", user_id, lo, hi, &aliases).await?;
    let raw_agent = load_grouped(tx, "agent_spans", user_id, lo, hi, &aliases).await?;
    let total_items = raw_credit.items.len() + raw_agent.items.len();
    let compute = move || {
        let credit = carve_indexed(
            raw_credit.items,
            |g| credit_rank_str(&raw_credit.meta[g].2),
            |g| raw_credit.meta[g].0,
            |g| raw_credit.meta[g].1.as_deref(),
        );
        let agent = carve_indexed(
            raw_agent.items,
            |_| 0,
            |g| raw_agent.meta[g].0,
            |g| raw_agent.meta[g].1.as_deref(),
        );
        let mut days = BTreeMap::new();
        add_grouped_by_day(&mut days, tz, &raw_credit.meta, &credit);
        add_grouped_by_day(&mut days, tz, &raw_agent.meta, &agent);
        days
    };
    let days = if total_items > 4096 {
        tokio::task::spawn_blocking(compute).await?
    } else {
        compute()
    };
    tx.execute("DELETE FROM user_days WHERE user_id = $1 AND day >= $2 AND day <= $3", &[&user_id, &first, &last]).await?;
    let mut ds = Vec::new();
    let mut projects = Vec::new();
    let mut classes = Vec::new();
    let mut secs = Vec::new();
    for ((d, p, c), s) in days {
        if d >= first && d <= last && s > 0.0 {
            ds.push(d);
            projects.push(p);
            classes.push(c);
            secs.push(s);
        }
    }
    tx.execute(
        "INSERT INTO user_days (user_id, day, project, class, seconds)
         SELECT $1, d, p, c, s FROM UNNEST($2::date[], $3::text[], $4::text[], $5::float8[]) AS t(d, p, c, s)",
        &[&user_id, &ds, &projects, &classes, &secs],
    )
    .await?;
    rebuild_tools(tx, user_id, tz, first, last).await
}

// Devices send what they like, so the id is checked and each day and project keeps only its busiest tools.
const TOOLS_PER_DAY: usize = 20;

fn tool_id(s: &str) -> bool {
    let ok = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.');
    (1..=32).contains(&s.len()) && s.bytes().all(ok) && !s.starts_with(['-', '_', '.'])
}

async fn rebuild_tools(tx: &Transaction<'_>, user_id: i64, tz: Tz, first: NaiveDate, last: NaiveDate) -> Result<()> {
    let (lo, hi) = (day_start(tz, first), day_start(tz, next_day(last)));
    // A copied session log (a fork, a moved or reopened thread, a second device) sends a prompt again with the same
    // time, words and shape, and those rows stay in the chain. Each prompt counts once, as first sent. A prompt that names
    // no project counts under the one its session's edits name (credit_v11), so the edits around it are read too.
    let ids: Vec<i64> = tx.query("SELECT id FROM devices WHERE user_id = $1", &[&user_id]).await?.iter().map(|r| r.get(0)).collect();
    let rows = if ids.is_empty() {
        Vec::new()
    } else {
        tx.query(
            "SELECT device_id, kind, ts, project, body FROM (
                 SELECT device_id, seq, kind, ts, project, body FROM events
                 WHERE device_id = ANY($1) AND kind = 'prompt' AND ts >= $2 AND ts < $4
                 UNION ALL
                 SELECT device_id, seq, kind, ts, project, body FROM events
                 WHERE device_id = ANY($1) AND kind = 'agent_edit' AND ts >= $3 AND ts < $4
             ) u ORDER BY device_id, seq",
            &[&ids, &lo, &(lo - FILL_SECS), &(hi + TURN_MAX_SECS)],
        )
        .await?
    };
    let aliases = renames(tx, user_id).await?;
    let mut counts: BTreeMap<(NaiveDate, String, String), i32> = BTreeMap::new();
    let mut seen: HashSet<(u64, Option<String>, String, String)> = HashSet::new();
    for device in rows.chunk_by(|a, b| a.get::<_, i64>(0) == b.get::<_, i64>(0)) {
        let bodies: Vec<Value> = device.iter().map(|r| r.get(4)).collect();
        let mut parsed: Vec<Event> = Vec::new();
        let at: Vec<Option<usize>> = bodies
            .iter()
            .map(|b| {
                let e = serde_json::from_value(b.clone()).ok()?;
                parsed.push(e);
                Some(parsed.len() - 1)
            })
            .collect();
        let filled = filled_projects_renamed(&parsed, &aliases);
        for ((r, body), at) in device.iter().zip(&bodies).zip(&at) {
            let ts: f64 = r.get(2);
            let Some(harness) = body.get("harness").and_then(Value::as_str).filter(|_| r.get::<_, String>(1) == "prompt") else { continue };
            let column: Option<String> = r.get(3);
            let project = match (column, *at) {
                (Some(p), _) => p,
                (None, Some(i)) if parsed[i].project.is_none() => filled[i].unwrap_or_default().to_string(),
                _ => String::new(),
            };
            let key = (ts.to_bits(), body.get("words").map(Value::to_string), body.get("shape").map(Value::to_string).unwrap_or_default(), harness.to_string());
            if !seen.insert(key) {
                continue;
            }
            let day = local_day(tz, ts);
            if ts >= lo && ts < hi && tool_id(harness) && day >= first && day <= last {
                *counts.entry((day, aliases.get(&project).cloned().unwrap_or(project), harness.to_string())).or_default() += 1;
            }
        }
    }
    let mut list: Vec<(NaiveDate, String, String, i32)> = counts.into_iter().map(|((d, p, h), n)| (d, p, h, n)).collect();
    list.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)).then(b.3.cmp(&a.3)).then(a.2.cmp(&b.2)));
    let mut kept: Vec<(NaiveDate, String, String, i32)> = Vec::new();
    for item in list {
        let same = kept.iter().rev().take_while(|k| (&k.0, &k.1) == (&item.0, &item.1)).count();
        if same < TOOLS_PER_DAY {
            kept.push(item);
        }
    }
    let days: Vec<NaiveDate> = kept.iter().map(|k| k.0).collect();
    let projects: Vec<&str> = kept.iter().map(|k| k.1.as_str()).collect();
    let harnesses: Vec<&str> = kept.iter().map(|k| k.2.as_str()).collect();
    let prompts: Vec<i32> = kept.iter().map(|k| k.3).collect();
    tx.execute("DELETE FROM user_tool_days WHERE user_id = $1 AND day >= $2 AND day <= $3", &[&user_id, &first, &last]).await?;
    tx.execute(
        "INSERT INTO user_tool_days (user_id, day, project, harness, prompts)
         SELECT $1, d, p, h, n FROM UNNEST($2::date[], $3::text[], $4::text[], $5::int[]) AS t(d, p, h, n)",
        &[&user_id, &days, &projects, &harnesses, &prompts],
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: f64, e: f64, class: &str) -> Piece {
        Piece { start: s, end: e, project: None, class: class.into() }
    }

    #[test]
    fn carving_keeps_each_second_once() {
        let rank = |p: &Piece| PRIORITY.iter().position(|c| *c == p.class).unwrap_or(9);
        let out = carve(vec![(2, p(0.0, 100.0, "reading")), (1, p(50.0, 150.0, "editing"))], rank);
        let total: f64 = out.iter().map(|(_, p)| p.end - p.start).sum();
        assert_eq!(total, 150.0);
        assert!(out.iter().any(|(_, p)| p.class == "editing" && p.start == 50.0 && p.end == 150.0));
    }

    #[test]
    fn a_tie_between_devices_does_not_depend_on_where_spans_were_cut() {
        let rank = |p: &Piece| PRIORITY.iter().position(|c| *c == p.class).unwrap_or(9);
        let on = |s: f64, e: f64, project: &str| Piece { start: s, end: e, project: Some(project.into()), class: "editing".into() };
        let whole = vec![(1, on(100.0, 400.0, "b")), (2, on(0.0, 300.0, "a"))];
        let cut = vec![(1, on(100.0, 250.0, "b")), (1, on(250.0, 400.0, "b")), (2, on(0.0, 120.0, "a")), (2, on(120.0, 300.0, "a"))];
        let per_project = |out: Vec<(i64, Piece)>| {
            let mut m = BTreeMap::new();
            for (_, p) in out {
                *m.entry(p.project.unwrap()).or_insert(0.0) += p.end - p.start;
            }
            m
        };
        let a = per_project(carve(whole, rank));
        assert_eq!(a, per_project(carve(cut, rank)));
        assert_eq!((a["a"], a["b"]), (100.0, 300.0), "the lower device keeps the shared seconds");
    }

    // main's carve, kept as the reference the new one must match as a set.
    fn carve_reference(mut pieces: Vec<(i64, Piece)>, rank: impl Fn(&Piece) -> usize) -> Vec<(i64, Piece)> {
        pieces.sort_by(|a, b| {
            rank(&a.1).cmp(&rank(&b.1)).then(a.0.cmp(&b.0)).then(a.1.project.cmp(&b.1.project)).then(a.1.start.total_cmp(&b.1.start))
        });
        let mut covered: Vec<(f64, f64)> = Vec::new();
        let mut out = Vec::new();
        for (device, p) in pieces {
            let mut cur = p.start;
            let first = covered.partition_point(|iv| iv.1 <= p.start);
            let mut gaps = Vec::new();
            for &(s, e) in &covered[first..] {
                if s >= p.end {
                    break;
                }
                if s > cur {
                    gaps.push((cur, s));
                }
                cur = cur.max(e);
            }
            if cur < p.end {
                gaps.push((cur, p.end));
            }
            for (s, e) in gaps {
                let at = covered.partition_point(|iv| iv.0 < s);
                covered.insert(at, (s, e));
                out.push((device, Piece { start: s, end: e, ..p.clone() }));
            }
        }
        out
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }

        fn chance(&mut self, p: f64) -> bool {
            ((self.next() >> 11) as f64 / (1u64 << 53) as f64) < p
        }
    }

    type Row = (i64, u64, u64, Option<String>, String);

    fn row(device: i64, start: f64, end: f64, project: &Option<String>, class: &str) -> Row {
        (device, start.to_bits(), end.to_bits(), project.clone(), class.to_string())
    }

    fn merged(rows: &[Row]) -> BTreeMap<(i64, Option<String>, String), Vec<(u64, u64)>> {
        let mut out: BTreeMap<(i64, Option<String>, String), Vec<(u64, u64)>> = BTreeMap::new();
        for r in rows {
            let v = out.entry((r.0, r.3.clone(), r.4.clone())).or_default();
            match v.last_mut() {
                Some(l) if f64::from_bits(l.1) >= f64::from_bits(r.1) => l.1 = l.1.max(r.2),
                _ => v.push((r.1, r.2)),
            }
        }
        out
    }

    #[test]
    fn carve_and_carve_indexed_match_the_old_carve() {
        let classes = ["typing", "editing", "terminal", "testing", "reading", "bridge", "trip", "other"];
        let projs: [Option<&str>; 4] = [None, Some("a"), Some("b"), Some("c")];
        let nudge = [0.0, 0.0, 1e-7, 5e-7, 1e-6, 1.5e-6, 0.25, 1.0];
        let mut failed: Vec<(usize, String, &str, bool)> = Vec::new();
        for seed in 0..30_000u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03);
            let base = if seed % 2 == 0 { 1_773_100_800.0 } else { 0.0 };
            let mut t = base;
            let mut pool = Vec::new();
            for _ in 0..4 + rng.below(40) {
                t += match rng.below(3) {
                    0 => rng.below(6) as f64,
                    1 => rng.below(40) as f64 * 0.25,
                    _ => rng.below(200) as f64 + (rng.next() >> 11) as f64 / (1u64 << 53) as f64,
                };
                pool.push(t);
                if rng.chance(0.5) {
                    pool.push(t + nudge[rng.below(nudge.len())]);
                }
            }
            pool.sort_by(|a, b| a.total_cmp(b));
            pool.dedup();
            let mode = rng.below(6);
            let n = rng.below(50);
            let mut raw: Vec<(i64, f64, f64, Option<String>, String)> = Vec::new();
            match mode {
                // all disjoint, sorted or shuffled (the fast paths)
                1 | 2 => {
                    let mut i = 0;
                    while i + 1 < pool.len() && raw.len() < n {
                        let j = i + 1 + rng.below(2);
                        if j >= pool.len() {
                            break;
                        }
                        raw.push((1 + rng.below(3) as i64, pool[i], pool[j], projs[rng.below(4)].map(str::to_string), classes[rng.below(classes.len())].to_string()));
                        i = if rng.chance(0.5) { j } else { j + 1 };
                    }
                    if mode == 2 {
                        for i in (1..raw.len()).rev() {
                            let k = rng.below(i + 1);
                            raw.swap(i, k);
                        }
                    }
                }
                // disjoint inside each class, overlapping across classes
                3 => {
                    for class in classes {
                        let mut i = 0;
                        while i + 1 < pool.len() && rng.chance(0.9) {
                            let j = i + 1 + rng.below(3);
                            if j >= pool.len() {
                                break;
                            }
                            raw.push((1 + rng.below(3) as i64, pool[i], pool[j], projs[rng.below(4)].map(str::to_string), class.to_string()));
                            i = if rng.chance(0.4) { j } else { j + 1 + rng.below(2) };
                        }
                    }
                }
                // many pieces on the same few starts across devices and projects
                4 => {
                    let starts: Vec<f64> = (0..1 + rng.below(3)).map(|_| pool[rng.below(pool.len())]).collect();
                    for _ in 0..n {
                        let s = starts[rng.below(starts.len())];
                        let e = if rng.chance(0.1) { s } else { s + [1e-7, 1e-6, 2e-6, 0.5, 3.0, 40.0][rng.below(6)] };
                        raw.push((1 + rng.below(3) as i64, s, e, projs[rng.below(4)].map(str::to_string), classes[rng.below(classes.len())].to_string()));
                    }
                }
                _ => {
                    for _ in 0..n {
                        let i = rng.below(pool.len());
                        let j = if rng.chance(0.15) { i } else { (i + rng.below(8)).min(pool.len() - 1) };
                        raw.push((1 + rng.below(3) as i64, pool[i], pool[j], projs[rng.below(4)].map(str::to_string), classes[rng.below(classes.len())].to_string()));
                    }
                }
            }
            let flat_rank = rng.chance(0.2);
            let rank_piece = |p: &Piece| if flat_rank { 0 } else { credit_rank(p) };

            let pieces: Vec<(i64, Piece)> = raw.iter().map(|(d, s, e, p, c)| (*d, Piece { start: *s, end: *e, project: p.clone(), class: c.clone() })).collect();
            let mut meta: Vec<(i64, Option<String>, String)> = Vec::new();
            let mut items: Vec<(f64, f64, usize)> = Vec::new();
            for (d, s, e, p, c) in &raw {
                let idx = meta.iter().position(|m| m.0 == *d && m.1 == *p && m.2 == *c).unwrap_or_else(|| {
                    meta.push((*d, p.clone(), c.clone()));
                    meta.len() - 1
                });
                items.push((*s, *e, idx));
            }

            let mut want: Vec<Row> = carve_reference(pieces.clone(), rank_piece).iter().map(|(d, p)| row(*d, p.start, p.end, &p.project, &p.class)).collect();
            let mut got: Vec<Row> = carve(pieces, rank_piece).iter().map(|(d, p)| row(*d, p.start, p.end, &p.project, &p.class)).collect();
            let idx_out = carve_indexed(
                items,
                |g| if flat_rank { 0 } else { credit_rank_str(&meta[g].2) },
                |g| meta[g].0,
                |g| meta[g].1.as_deref(),
            );
            assert!(idx_out.windows(2).all(|w| w[0].1 <= w[1].0), "seed {seed}: carve_indexed must be sorted and disjoint");
            let mut got_idx: Vec<Row> = idx_out.iter().map(|&(s, e, g)| row(meta[g].0, s, e, &meta[g].1, &meta[g].2)).collect();
            want.sort();
            got.sort();
            got_idx.sort();
            if got != want {
                failed.push((raw.len(), format!("carve seed {seed} mode {mode} flat_rank {flat_rank}\ninput {raw:?}"), "carve", flat_rank));
            }
            if got_idx != want {
                let same_coverage = merged(&got_idx) == merged(&want);
                failed.push((
                    raw.len(),
                    format!("carve_indexed seed {seed} mode {mode} flat_rank {flat_rank} same coverage per key {same_coverage}\ninput {raw:?}"),
                    "carve_indexed",
                    flat_rank,
                ));
            }
        }
        failed.sort_by_key(|f| f.0);
        let count = |who: &str, flat: bool| failed.iter().filter(|f| f.2 == who && f.3 == flat).count();
        let real = failed.iter().find(|f| !f.3).map_or("", |f| f.1.as_str());
        assert!(
            failed.is_empty(),
            "failures: carve flat {} real {}, carve_indexed flat {} real {}\nsmallest: {}\nsmallest with the real rank: {real}",
            count("carve", true),
            count("carve", false),
            count("carve_indexed", true),
            count("carve_indexed", false),
            failed.first().map_or("", |f| f.1.as_str())
        );
    }

    #[test]
    fn days_split_at_local_midnight() {
        let tz: Tz = "Asia/Kolkata".parse().unwrap();
        let d = NaiveDate::from_ymd_opt(2026, 3, 10).unwrap();
        let mid = day_start(tz, d);
        assert_eq!(mid, 1773081000.0);
        let mut out = BTreeMap::new();
        add_by_day(&mut out, tz, &p(mid - 600.0, mid + 300.0, "editing"));
        let v: Vec<f64> = out.values().copied().collect();
        assert_eq!(v, vec![600.0, 300.0]);
    }

    #[test]
    fn tool_ids() {
        assert!(tool_id("claude-code") && tool_id("roo-code") && tool_id("qwen-code"));
        assert!(!tool_id("") && !tool_id("Claude") && !tool_id("a b") && !tool_id("-x") && !tool_id(&"a".repeat(33)));
    }

    #[test]
    fn a_time_moves_by_what_both_clocks_were_off_in_its_hour() {
        let h = 3600.0;
        // The Pi started 200 s behind and was set right in its third hour, the laptop is 40 s ahead from its second on.
        let c = Clock { of: vec![(0.0, 200.0), (2.0 * h, 0.5)], to: vec![(0.0, 0.0), (h, -40.0)] };
        assert_eq!(c.shift(100.0), 300.0);
        assert_eq!(c.shift(1.5 * h), 1.5 * h + 240.0);
        assert_eq!(c.shift(3.0 * h), 3.0 * h + 40.5);
        assert_eq!(c.back().shift(3.0 * h + 40.5), 3.0 * h);
        let near = Clock { of: vec![(0.0, 1.9)], to: vec![(0.0, 0.2)] };
        assert_eq!(near.shift(5.0), 5.0);
        assert_eq!(Clock { of: vec![(0.0, 200.0)], to: Vec::new() }.shift(5.0), 5.0, "the other never said");
    }

    #[test]
    fn the_rule_stays_inside_what_the_server_loads() {
        use kairos_core::credit::{BRIDGE_MAX_SECS, DRAFT_SECS, EDITOR_PROJECT_SECS, HEARTBEAT_LAG_SECS, HERE_CARRY_SECS, SHOWN_SECS, TYPED_HERE_SECS};
        use kairos_core::event::INPUT_WINDOW_SECS;
        let v6 = kairos_core::credit::V6Params::default();
        // credit_v17: which project a T3 Code window shows leans on credit up to SHOWN before it.
        let read = v6.read_expiry_secs + BRIDGE_MAX_SECS + SHOWN_SECS;
        assert!(read <= CONTEXT, "a reply can be read {} s after it finished and bridged {BRIDGE_MAX_SECS} s on, the server loads {CONTEXT} s", v6.read_expiry_secs);
        assert!(2.0 * BRIDGE_MAX_SECS <= CONTEXT, "a gap's anchor reads input {BRIDGE_MAX_SECS} s before it, the server loads {CONTEXT} s");
        // credit_v16: a reply read and bridged at the cut fits the window its session's prompt was typed in, HERE_CARRY before
        // the reply, which is checked TYPED_HERE before the prompt was sent, up to lookback before it came.
        let here = HERE_CARRY_SECS + v6.lookback_secs + TYPED_HERE_SECS + read;
        assert!(here <= CONTEXT.max(TURN_MAX_SECS), "a reply at the cut reads input up to {here} s before it, the server loads presents {} s", CONTEXT.max(TURN_MAX_SECS));
        // Whatever a new event changes, a bridge can carry up to BRIDGE_MAX further back.
        for (name, secs) in [
            ("lookback_secs", v6.lookback_secs),
            ("DRAFT_SECS", DRAFT_SECS),
            ("answer_window_secs", v6.answer_window_secs),
            ("edit_evidence_secs", v6.edit_evidence_secs),
            ("a heartbeat's lag and edit_evidence_secs", HEARTBEAT_LAG_SECS + v6.edit_evidence_secs),
            ("a heartbeat's lag and EDITOR_PROJECT_SECS", HEARTBEAT_LAG_SECS + EDITOR_PROJECT_SECS),
            // A present's input seconds run up to INPUT_WINDOW before it, and a gap's anchor reads BRIDGE_MAX after it.
            ("a gap's anchor", INPUT_WINDOW_SECS + BRIDGE_MAX_SECS),
        ] {
            assert!(secs + 2.0 * BRIDGE_MAX_SECS + SHOWN_SECS <= SETTLE, "{name} {secs} and bridging reach back further than the settle window {SETTLE}");
        }
        assert_eq!(v6.turn_max_secs, TURN_MAX_SECS, "the server cuts agent turns with TURN_MAX_SECS");
        assert!(FILL_SECS <= TURN_MAX_SECS, "a label reads the edits around its turn's prompt, which the server loads TURN_MAX_SECS after it");
        // A label (credit_v11) is read from the edits FILL before its turn's prompt, which is up to TURN_MAX before the event it
        // labels; a reply is read until read_expiry after it, an answer reaches back to its question.
        let loaded = CONTEXT.max(TURN_MAX_SECS) + EDIT_CONTEXT;
        assert!(v6.read_expiry_secs + TURN_MAX_SECS + FILL_SECS <= loaded, "credit at the cut is labeled by edits up to {} s before it, the server loads {loaded} s", v6.read_expiry_secs + TURN_MAX_SECS + FILL_SECS);
        assert!(4.0 * TURN_MAX_SECS + FILL_SECS <= loaded, "an agent turn at the agent cut is labeled by edits up to {} s before the cut, the server loads {loaded} s", 4.0 * TURN_MAX_SECS + FILL_SECS);
        assert!(4.0 * TURN_MAX_SECS <= CONTEXT.max(TURN_MAX_SECS) + AGENT_CONTEXT, "and by prompts up to {} s before it", 4.0 * TURN_MAX_SECS);
        // A turn running after the agent cut started up to two TURN_MAX before the cut, and took its project from a start
        // up to one more TURN_MAX before that; the server reads them from AGENT_CONTEXT before its context, which is
        // itself at least TURN_MAX before the cut.
        assert!(2.0 * TURN_MAX_SECS <= AGENT_CONTEXT, "turns can run {TURN_MAX_SECS} s, the server reads {AGENT_CONTEXT} s of them");
    }

    #[test]
    fn long_spans_are_split() {
        let parts: Vec<_> = split(0.0, 13.0 * 3600.0).collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts.last().unwrap().1, 13.0 * 3600.0);
    }
}
