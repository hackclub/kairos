//! Uploads from paired devices. What lands here becomes the credited hours Hack Club programs read.

use std::collections::HashMap;

use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{Extensions, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use deadpool_postgres::GenericClient;
use kairos_core::event::{verify_chain, NoRelay, MAX_CHANGES, MAX_PATH_LEN, SKIPPED_KINDS};
use kairos_core::project::is_repo_link;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::aliases;
use crate::api::device::{self, Device};
use crate::credit;
use crate::frames;
use crate::limits::{self, Bucket};
use crate::live;
use crate::networks;
use crate::receipts;
use crate::util::{err, hash, now, AppError, Res};
use crate::St;

const MAX_BATCH: usize = 5000;
const FUTURE_SECS: f64 = 300.0;
const MAX_EVENT_BYTES: usize = 256 * 1024;
const MAX_EDITOR_LEN: usize = 48;
const GIT_DATE_SLACK: f64 = 86_400.0;
const VIA: [&str; 7] = ["commit", "amend", "cherry_pick", "revert", "rebase", "arrived", "unknown"];

#[derive(Deserialize)]
pub struct Upload {
    events: Vec<Value>,
}

struct Row {
    ts: f64,
    kind: String,
    project: Option<String>,
}

fn bad(error: &str, index: usize) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": error, "index": index }))).into_response()
}

fn project_id(s: &str) -> Option<String> {
    Some(s.chars().filter(|c| !c.is_control()).take(200).collect::<String>()).filter(|p| !p.is_empty())
}

fn git_date(v: &Value, key: &str, limit: f64) -> Option<i64> {
    v.get(key).and_then(Value::as_i64).filter(|t| *t > 0 && *t as f64 <= limit)
}

fn clean_changes(v: &Value) -> Option<Value> {
    let list = v.get("changes")?.as_array()?;
    let kept: Vec<Value> = list
        .iter()
        .filter_map(|c| {
            let path: String = c.get("path")?.as_str()?.chars().filter(|ch| !ch.is_control()).collect();
            if path.is_empty() || path.len() > MAX_PATH_LEN {
                return None;
            }
            let lines = |k: &str| c.get(k)?.as_u64().map(|x| x.min(i32::MAX as u64));
            Some(json!({ "path": path, "added": lines("added")?, "removed": lines("removed")? }))
        })
        .take(MAX_CHANGES)
        .collect();
    (!kept.is_empty()).then_some(Value::Array(kept))
}

/// The facts that only help explain a device's trouble, which credit never reads. A value that isn't what kairosd would
/// send is dropped, so it can't keep the event from being read back.
fn clean_facts(e: &mut Value) {
    let Some(m) = e.as_object_mut() else { return };
    let kind = m.get("kind").and_then(Value::as_str).unwrap_or("").to_string();
    let mut keep = |key: &str, good: fn(&Value) -> bool| {
        if m.get(key).is_some_and(|v| !good(v)) {
            m.remove(key);
        }
    };
    match kind.as_str() {
        "wakatime_setup" => keep("why", |v| NoRelay::deserialize(v).is_ok_and(|w| w != NoRelay::Unknown)),
        "focus" => keep("editor", |v| {
            let name = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'+' | b'-');
            v.as_str().is_some_and(|s| !s.is_empty() && s.len() <= MAX_EDITOR_LEN && s.bytes().all(name))
        }),
        "reader" => {
            keep("longest_pass", Value::is_u64);
            let skipped: serde_json::Map<String, Value> = m
                .get("skipped")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .filter(|(k, v)| SKIPPED_KINDS.contains(&k.as_str()) && v.as_u64().is_some_and(|n| n > 0))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if skipped.is_empty() {
                m.remove("skipped");
            } else {
                m.insert("skipped".into(), Value::Object(skipped));
            }
        }
        _ => {}
    }
}

/// Postgres can't keep a NUL inside JSON text.
fn has_nul(v: &Value) -> bool {
    match v {
        Value::String(s) => s.contains('\0'),
        Value::Array(a) => a.iter().any(has_nul),
        Value::Object(m) => m.iter().any(|(k, v)| k.contains('\0') || has_nul(v)),
        _ => false,
    }
}

pub fn repo_url(project: &str) -> Option<String> {
    let parts: Vec<&str> = project.split('/').collect();
    let plain = |s: &&str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if !parts.iter().all(plain) {
        return None;
    }
    match parts.len() {
        2 => Some(format!("https://github.com/{project}")),
        3 if parts[0].contains('.') => Some(format!("https://{project}")),
        _ => None,
    }
}

/// The oldest turn a client sends is 14 days back. An upload dated further behind what its device already sent makes
/// the server work through that much history again, so a device gets to do it only a few times (`Bucket::Rewind`).
const REWIND_SECS: f64 = 16.0 * 86_400.0;
/// Devices keep frames 30 days, so an edit never reaches further back than that.
const FRAME_REACH: f64 = 31.0 * 86_400.0;

/// Checks the token and the rate limit before the body is read.
pub struct Uploader(pub device::Device);

impl FromRequestParts<St> for Uploader {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, st: &St) -> Result<Self, Self::Rejection> {
        let dev = device::auth(st, &parts.headers).await?;
        limits::check(st, Bucket::Events, &dev.token_hash)?;
        Ok(Uploader(dev))
    }
}

pub async fn upload(State(st): State<St>, ext: Extensions, h: HeaderMap, Uploader(dev): Uploader, Json(mut up): Json<Upload>) -> Res<Response> {
    if up.events.len() > MAX_BATCH {
        return Err(err(StatusCode::PAYLOAD_TOO_LARGE, "at most 5000 events per request"));
    }
    let mut phases = crate::util::Phases::new();
    let lines: Vec<String> = up.events.iter().map(Value::to_string).collect();
    if let Some(i) = lines.iter().position(|l| l.len() > MAX_EVENT_BYTES) {
        return Ok(bad("too_big", i));
    }
    if let Some(i) = up.events.iter().position(has_nul) {
        return Ok(bad("bad_text", i));
    }
    if let Err(b) = verify_chain(lines.iter().map(String::as_str), None) {
        return Ok((StatusCode::BAD_REQUEST, Json(json!({ "error": "bad_hash", "index": b.line - 1, "reason": b.reason })))
            .into_response());
    }
    phases.mark("verify");
    // Labels only come in through /api/v1/labels, and a prompt's carry some of its words: none are stored with an event.
    for e in &mut up.events {
        if let Some(shape) = e.get_mut("shape").and_then(Value::as_object_mut) {
            shape.remove("labels");
        }
        clean_facts(e);
    }
    let limit = now() + FUTURE_SECS;
    let mut rows = Vec::with_capacity(up.events.len());
    for (i, v) in up.events.iter().enumerate() {
        let Some(ts) = v.get("ts").and_then(Value::as_f64).filter(|t| t.is_finite() && *t > 0.0 && *t <= limit) else {
            return Ok(bad("bad_ts", i));
        };
        let kind: String = v.get("kind").and_then(Value::as_str).unwrap_or("").chars().take(32).collect();
        rows.push(Row { ts, kind, project: v.get("project").and_then(Value::as_str).and_then(project_id) });
    }
    let version = device::client_version(&h);
    let mut c = st.pool.get().await?;
    let tx = c.transaction().await?;
    phases.mark("parse");
    let r = tx
        .query_opt("SELECT head, event_count, last_event_ts FROM devices WHERE id = $1 AND revoked_at IS NULL FOR NO KEY UPDATE", &[&dev.id])
        .await?
        .ok_or_else(|| err(StatusCode::UNAUTHORIZED, "unknown or revoked device token"))?;
    phases.mark("lock_device");
    let (head, count, last_ts): (Option<String>, i64, Option<f64>) = (r.get(0), r.get(1), r.get(2));
    if up.events.is_empty() {
        return Ok(Json(json!({ "accepted": 0, "last_hash": head })).into_response());
    }
    let first_prev = up.events[0].get("prev").and_then(Value::as_str).unwrap_or("").to_string();
    if count > 0 && head.as_deref() != Some(first_prev.as_str()) {
        return Ok((StatusCode::CONFLICT, Json(json!({ "error": "chain_mismatch", "last_hash": head }))).into_response());
    }
    let (lo, hi) = rows.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), r| (lo.min(r.ts), hi.max(r.ts)));
    // Deleting a frame or putting it in another project changes the credit of the time it covers, which can be weeks back.
    let from = up
        .events
        .iter()
        .zip(&rows)
        .filter(|(_, r)| matches!(r.kind.as_str(), "frame_deleted" | "frame_project"))
        .filter_map(|(v, r)| v.get("at").and_then(Value::as_f64).filter(|a| a.is_finite()).map(|a| a.clamp(r.ts - FRAME_REACH, r.ts)))
        .fold(lo, f64::min);
    // Past the allowance, frame edits alone don't hold up the upload (and every event behind them): the background job
    // counts those days again instead.
    let edge = last_ts.unwrap_or(hi) - REWIND_SECS;
    let mut later = None;
    let from = match (from < edge).then(|| limits::check(&st, Bucket::Rewind, &dev.id.to_string())) {
        Some(Err(_)) if lo >= edge => {
            later = Some(from);
            lo
        }
        Some(Err(e)) => return Err(e),
        _ => from,
    };

    let n = rows.len() as i64;
    let seqs: Vec<i64> = (count + 1..=count + n).collect();
    let ts: Vec<f64> = rows.iter().map(|r| r.ts).collect();
    let kinds: Vec<&str> = rows.iter().map(|r| r.kind.as_str()).collect();
    let projects: Vec<Option<&str>> = rows.iter().map(|r| r.project.as_deref()).collect();
    tx.execute(
        "INSERT INTO events (device_id, seq, ts, kind, project, body)
         SELECT $1, * FROM UNNEST($2::bigint[], $3::float8[], $4::text[], $5::text[], $6::jsonb[])",
        &[&dev.id, &seqs, &ts, &kinds, &projects, &up.events],
    )
    .await?;

    phases.mark("insert_events");
    let new_head = up.events.last().and_then(|v| v.get("hash")).and_then(Value::as_str).map(str::to_string);
    let backends = up.events.iter().rev().find(|v| v.get("kind").and_then(Value::as_str) == Some("backends")).map(|v| {
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(|x| x.chars().take(32).collect::<String>());
        json!({ "focus": s("focus"), "idle": s("idle") })
    });
    tx.execute(
        "UPDATE devices SET head = $2, event_count = event_count + $3, anchor = COALESCE(anchor, $4), last_seen_at = now(),
            client_version = COALESCE($5, client_version), backends = COALESCE($6, backends),
            first_event_ts = LEAST(first_event_ts, $7), last_event_ts = GREATEST(last_event_ts, $8)
         WHERE id = $1",
        &[&dev.id, &new_head, &n, &first_prev, &version, &backends, &lo, &hi],
    )
    .await?;
    let ip = limits::client_ip(&ext, &h, &st.config.trusted_proxies);
    let seen = networks::Seen {
        place: st.networks.find(ip),
        ip_hash: st.ip_key.as_ref().map(|k| networks::ip_hash(k, ip)),
        fingerprint: networks::fingerprint(&h),
        clock_skew: networks::clock_skew(&h),
    };
    networks::record(&tx, dev.id, &seen).await?;
    if let Some(skew) = seen.clock_skew {
        networks::clock(&tx, dev.id, skew).await?;
    }
    receipts::store(&tx, st.receipt_key.as_ref(), dev.id, &up.events, &seqs, now()).await?;

    // Taken before the rows a person's devices share (projects, commits, heartbeats): two uploads that each hold some of them
    // and wait for the other's would deadlock.
    let tz = credit::lock_user(&tx, dev.user_id).await?;
    let mut seen: HashMap<String, (f64, f64)> = HashMap::new();
    let moved = up.events.iter().zip(&rows).filter(|(_, r)| r.kind == "frame_project").filter_map(|(v, r)| {
        Some((v.get("to")?.as_str().and_then(project_id)?, v.get("at").and_then(Value::as_f64).filter(|a| a.is_finite())?.clamp(r.ts - FRAME_REACH, r.ts)))
    });
    for (p, ts) in rows.iter().filter_map(|r| Some((r.project.clone()?, r.ts))).chain(moved) {
        let e = seen.entry(p).or_insert((ts, ts));
        e.0 = e.0.min(ts);
        e.1 = e.1.max(ts);
    }
    for (p, (first, last)) in &seen {
        tx.execute(
            "INSERT INTO projects (user_id, id, repo_url, hidden, first_seen, last_seen)
             VALUES ($1, $2, $3, (SELECT hide_projects FROM users WHERE id = $1), $4, $5)
             ON CONFLICT (user_id, id) DO UPDATE SET first_seen = LEAST(projects.first_seen, EXCLUDED.first_seen),
                last_seen = GREATEST(projects.last_seen, EXCLUDED.last_seen)",
            &[&dev.user_id, p, &repo_url(p), first, last],
        )
        .await?;
    }
    for (v, r) in up.events.iter().zip(&rows).filter(|(_, r)| r.kind == "project_repo") {
        let url = v.get("url").and_then(Value::as_str).filter(|u| is_repo_link(u));
        let (Some(project), Some(url)) = (r.project.as_deref(), url) else { continue };
        // The newest address wins, whichever device's log gets here last.
        tx.execute(
            "UPDATE projects SET repo_url = $3 WHERE user_id = $1 AND id = $2 AND NOT EXISTS (
                SELECT 1 FROM events e JOIN devices d ON d.id = e.device_id
                WHERE d.user_id = $1 AND e.kind = 'project_repo' AND e.project = $2 AND e.ts > $4)",
            &[&dev.user_id, &project, &url, &r.ts],
        )
        .await?;
    }
    // First seen wins, except the device that made a commit replaces a sighting pulled onto another device that uploaded first.
    let date_limit = now() + GIT_DATE_SLACK;
    for (v, r) in up.events.iter().zip(&rows) {
        if r.kind != "commit" {
            continue;
        }
        let (Some(project), Some(sha)) = (r.project.as_deref(), v.get("sha").and_then(Value::as_str)) else { continue };
        let sha = sha.to_ascii_lowercase();
        if !(7..=64).contains(&sha.len()) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let num = |k: &str| v.get(k).and_then(Value::as_u64).map_or(0, |x| x.min(i32::MAX as u64) as i32);
        let via = v.get("via").and_then(Value::as_str).filter(|x| VIA.contains(x));
        tx.execute(
            "INSERT INTO commits (user_id, project, sha, ts, files, added, removed, device_id, authored_at, committed_at, via, changes, not_before)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
             ON CONFLICT (user_id, project, sha) DO UPDATE SET ts = EXCLUDED.ts, files = EXCLUDED.files, added = EXCLUDED.added,
                removed = EXCLUDED.removed, device_id = EXCLUDED.device_id, authored_at = EXCLUDED.authored_at,
                committed_at = EXCLUDED.committed_at, via = EXCLUDED.via, changes = EXCLUDED.changes, not_before = EXCLUDED.not_before,
                received_at = now()
             WHERE commits.via = 'arrived' AND EXCLUDED.via IS NOT NULL AND EXCLUDED.via <> 'arrived'",
            &[
                &dev.user_id,
                &project,
                &sha,
                &r.ts,
                &num("files"),
                &num("added"),
                &num("removed"),
                &dev.id,
                &git_date(v, "authored", date_limit),
                &git_date(v, "committed", date_limit),
                &via,
                &clean_changes(v),
                &v.get("not_before").and_then(Value::as_f64).filter(|t| *t > 0.0 && *t <= r.ts),
            ],
        )
        .await?;
    }
    store_heartbeats(&tx, dev.user_id, &up.events, &rows, limit).await?;
    store_frames(&tx, &dev, &up.events, &rows).await?;
    phases.mark("side_tables");

    let moves: Vec<(String, String, f64)> = up
        .events
        .iter()
        .zip(&rows)
        .filter(|(_, r)| r.kind == "project_alias")
        .filter_map(|(v, r)| Some((v.get("from")?.as_str().and_then(project_id)?, r.project.clone()?, r.ts)))
        .filter(|(from, to, _)| from != to)
        .collect();
    let have: i64 = if moves.is_empty() {
        0
    } else {
        tx.query_one("SELECT count(*) FROM project_links WHERE user_id = $1", &[&dev.user_id]).await?.get(0)
    };
    // A device sending thousands of moves is broken or hostile, and every refresh reads all of a user's links.
    let moves = &moves[..moves.len().min((aliases::MAX_LINKS - have).max(0) as usize)];
    // Before credit, which names a turn by these.
    let mut renamed = None;
    if !moves.is_empty() {
        aliases::link(&tx, dev.user_id, moves, "device").await?;
        let ids = aliases::refresh(&tx, dev.user_id).await?;
        renamed = (!ids.is_empty()).then_some((tz, ids));
    }
    credit::recompute_device(&tx, dev.id, dev.user_id, from, hi).await?;
    if let Some(at) = later {
        tx.execute("UPDATE devices SET recount_from = LEAST(COALESCE(recount_from, $2), $2) WHERE id = $1", &[&dev.id, &at]).await?;
    }
    if let Some((tz, ids)) = renamed {
        credit::rebuild_renamed(&tx, dev.user_id, tz, &ids).await?;
    }
    phases.mark("credit");
    tx.commit().await?;
    phases.mark("commit");
    if let Some(ms) = phases.slow() {
        tracing::warn!(device_id = dev.id, user_id = dev.user_id, events = n, ms = %format!("{ms:.1}"), steps = %phases, "slow upload");
    }
    live::publish(&st, dev.user_id);
    let receipt = receipts::issue(st.receipt_key.as_ref(), dev.id, now() as i64);
    Ok(([(receipts::HEADER, receipt)], Json(json!({ "accepted": n, "last_hash": new_head }))).into_response())
}

/// The frames a device kept, and what the person did to them there, for sharing. Credit reads the events themselves.
async fn store_frames(tx: &impl GenericClient, dev: &Device, events: &[Value], rows: &[Row]) -> Res<()> {
    let (mut pictures, mut ts, mut apps, mut projects) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let picture = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).filter(|p| frames::is_picture(p)).map(str::to_string);
    for (v, r) in events.iter().zip(rows).filter(|(_, r)| r.kind == "frame") {
        let Some(p) = picture(v, "picture") else { continue };
        pictures.push(p);
        ts.push(r.ts);
        apps.push(v.get("app").and_then(Value::as_str).unwrap_or("").chars().filter(|c| !c.is_control()).take(100).collect::<String>());
        projects.push(r.project.clone());
    }
    if !pictures.is_empty() {
        tx.execute(
            "INSERT INTO frames (user_id, device_id, picture, ts, app, project)
             SELECT $1, $2, * FROM UNNEST($3::text[], $4::float8[], $5::text[], $6::text[]) ON CONFLICT DO NOTHING",
            &[&dev.user_id, &dev.id, &pictures, &ts, &apps, &projects],
        )
        .await?;
    }
    for (v, r) in events.iter().zip(rows) {
        match r.kind.as_str() {
            "frame_deleted" => {
                let Some(p) = picture(v, "picture") else { continue };
                tx.execute(
                    "UPDATE frames SET deleted_at = now() WHERE user_id = $1 AND device_id = $2 AND picture = $3 AND deleted_at IS NULL",
                    &[&dev.user_id, &dev.id, &p],
                )
                .await?;
            }
            "frame_project" => {
                let Some(to) = v.get("to").and_then(Value::as_str).and_then(project_id) else { continue };
                let list: Vec<String> = v
                    .get("pictures")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).filter(|p| frames::is_picture(p)).map(str::to_string).collect())
                    .unwrap_or_default();
                tx.execute(
                    "UPDATE frames SET moved_to = $4 WHERE user_id = $1 AND device_id = $2 AND picture = ANY($3)",
                    &[&dev.user_id, &dev.id, &list, &to],
                )
                .await?;
            }
            _ => {}
        }
    }
    Ok(())
}

async fn store_heartbeats(tx: &impl GenericClient, user_id: i64, events: &[Value], rows: &[Row], limit: f64) -> Res<()> {
    let text = |v: &Value, k: &str| {
        let s: String = v.get(k)?.as_str()?.chars().filter(|c| !c.is_control()).take(200).collect();
        (!s.is_empty()).then_some(s)
    };
    let (mut time, mut entity, mut project, mut language, mut editor, mut category, mut write) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (v, r) in events.iter().zip(rows).filter(|(_, r)| r.kind == "heartbeat") {
        let Some(at) = v.get("at").and_then(Value::as_f64).filter(|t| t.is_finite() && *t > 0.0 && *t <= limit) else {
            continue;
        };
        time.push(at);
        entity.push(hash(&format!("{}\0{}", r.project.as_deref().unwrap_or(""), text(v, "path").unwrap_or_default())));
        project.push(r.project.clone());
        language.push(text(v, "language"));
        editor.push(text(v, "editor"));
        category.push(text(v, "category"));
        write.push(v.get("write").and_then(Value::as_bool).unwrap_or(false));
    }
    if !time.is_empty() {
        tx.execute(
            "INSERT INTO heartbeats (user_id, time, entity_hash, project, language, editor, category, is_write)
             SELECT $1, * FROM UNNEST($2::float8[], $3::text[], $4::text[], $5::text[], $6::text[], $7::text[], $8::bool[])
             ON CONFLICT DO NOTHING",
            &[&user_id, &time, &entity, &project, &language, &editor, &category, &write],
        )
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{clean_facts, repo_url};

    #[test]
    fn only_what_kairosd_would_send_is_kept_of_the_newer_facts() {
        let cleaned = |mut v: serde_json::Value| {
            clean_facts(&mut v);
            v
        };
        let good = json!({ "kind": "reader", "read": 1, "skipped": { "source:custom": 2, "thread:other": 1 }, "longest_pass": 7 });
        assert_eq!(cleaned(good.clone()), good);
        let bad = json!({ "kind": "reader", "read": 1, "longest_pass": "7",
            "skipped": { "source:custom:acme": 1, "thread:acme": 2, "source:exec": "3", "source:other": 0, "thread:subagent": -1 } });
        assert_eq!(cleaned(bad), json!({ "kind": "reader", "read": 1 }));
        assert_eq!(cleaned(json!({ "kind": "reader", "skipped": ["source:exec"], "longest_pass": -1 })), json!({ "kind": "reader" }));

        assert_eq!(cleaned(json!({ "kind": "wakatime_setup", "why": "parked" })), json!({ "kind": "wakatime_setup", "why": "parked" }));
        for why in [json!("/home/ada"), json!("unknown"), json!(3), json!({ "parked": 1 })] {
            assert_eq!(cleaned(json!({ "kind": "wakatime_setup", "why": why })), json!({ "kind": "wakatime_setup" }));
        }

        for name in ["code", "notepad++", "com.apple.dt.xcode"] {
            assert_eq!(cleaned(json!({ "kind": "focus", "editor": name })), json!({ "kind": "focus", "editor": name }));
        }
        for name in [json!("My Editor"), json!("/usr/bin/vim"), json!("a".repeat(49)), json!(""), json!(1), json!(null)] {
            assert_eq!(cleaned(json!({ "kind": "focus", "editor": name })), json!({ "kind": "focus" }));
        }

        let other = json!({ "kind": "heartbeat", "editor": "VS Code" });
        assert_eq!(cleaned(other.clone()), other);
        let asked = json!({ "kind": "answered", "why": "question" });
        assert_eq!(cleaned(asked.clone()), asked);
    }

    #[test]
    fn repo_urls() {
        assert_eq!(repo_url("obaym/kairos").as_deref(), Some("https://github.com/obaym/kairos"));
        assert_eq!(repo_url("gitlab.com/a/b").as_deref(), Some("https://gitlab.com/a/b"));
        assert_eq!(repo_url("my-folder"), None);
        assert_eq!(repo_url("a/b c"), None);
    }
}
