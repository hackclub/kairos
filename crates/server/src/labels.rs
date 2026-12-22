//! Prompt labels, experimental and opt-in. Devices label prompts with plain rules and send only the labels
//! (go-ahead, question) while the person has them on. They never count toward time.

use anyhow::Result;
use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use deadpool_postgres::GenericClient;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::device;
use crate::limits::{self, Bucket};
use crate::tokens::{clean_harness, clean_text, count};
use crate::util::{err, now, AppError, Res};
use crate::St;

const MAX_ROWS: usize = 1000;
// Devices keep 30 days; anything much older than that is not a resend.
const MAX_AGE_SECS: f64 = 40.0 * 86400.0;
const MONTH_SECS: f64 = 30.0 * 86400.0;

#[derive(Deserialize)]
pub struct Upload {
    labels: Vec<LabelIn>,
}

#[derive(Deserialize)]
struct LabelIn {
    hash: String,
    ts: f64,
    harness: Option<String>,
    project: Option<String>,
    v: u32,
    go: bool,
    question: bool,
}

pub async fn on(c: &impl GenericClient, user_id: i64) -> Result<bool> {
    Ok(c.query_one("SELECT labels_on FROM users WHERE id = $1", &[&user_id]).await?.get(0))
}

pub async fn godot_addon_on(c: &impl GenericClient, user_id: i64) -> Result<bool> {
    Ok(c.query_one("SELECT godot_addon_on FROM users WHERE id = $1", &[&user_id]).await?.get(0))
}

pub async fn remote_on(c: &impl GenericClient, user_id: i64) -> Result<bool> {
    Ok(c.query_one("SELECT remote_on FROM users WHERE id = $1", &[&user_id]).await?.get(0))
}

/// What a device is told about the settings it follows, and whether prompt labels are on.
async fn flags(c: &impl GenericClient, user_id: i64) -> Result<(Value, bool)> {
    let r = c.query_one("SELECT labels_on, godot_addon_on, remote_on FROM users WHERE id = $1", &[&user_id]).await?;
    let (labels, godot, remote): (bool, bool, bool) = (r.get(0), r.get(1), r.get(2));
    Ok((json!({ "on": labels, "godot_addon_on": godot, "remote_on": remote }), labels))
}

pub async fn any(c: &impl GenericClient, user_id: i64) -> Result<bool> {
    Ok(c.query_opt("SELECT 1 FROM prompt_labels WHERE user_id = $1 LIMIT 1", &[&user_id]).await?.is_some())
}

/// What the person's devices follow from settings.
pub async fn state(State(st): State<St>, h: HeaderMap) -> Res<Json<Value>> {
    let dev = device::auth(&st, &h).await?;
    let c = st.pool.get().await?;
    Ok(Json(flags(&c, dev.user_id).await?.0))
}

struct Row {
    hash: String,
    ts: f64,
    harness: String,
    project: String,
    v: i16,
    go: bool,
    question: bool,
}

/// Rows that can't be stored are dropped, not refused: the rest still count.
fn accepted(labels: Vec<LabelIn>, now: f64) -> Vec<Row> {
    labels
        .into_iter()
        .filter(|l| {
            (1..=kairos_core::labels::VERSION).contains(&l.v)
                && !l.hash.is_empty()
                && l.hash.len() <= 128
                && l.hash.bytes().all(|b| b.is_ascii_alphanumeric())
                && l.ts.is_finite()
                && l.ts > now - MAX_AGE_SECS
                && l.ts < now + 3600.0
                && !(l.go && l.question)
        })
        .map(|l| Row {
            harness: l.harness.as_deref().and_then(clean_harness).unwrap_or_default(),
            project: l.project.as_deref().map(|p| clean_text(p, 200)).unwrap_or_default(),
            v: l.v as i16,
            hash: l.hash,
            ts: l.ts,
            go: l.go,
            question: l.question,
        })
        .collect()
}

/// Checks the token and the rate limit before the body is read.
pub struct Uploader(device::Device);

impl FromRequestParts<St> for Uploader {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, st: &St) -> Result<Self, Self::Rejection> {
        let dev = device::auth(st, &parts.headers).await?;
        limits::check(st, Bucket::Events, &format!("labels:{}", dev.token_hash))?;
        Ok(Uploader(dev))
    }
}

pub async fn upload(State(st): State<St>, Uploader(dev): Uploader, Json(up): Json<Upload>) -> Res<Json<Value>> {
    if up.labels.len() > MAX_ROWS {
        return Err(err(StatusCode::PAYLOAD_TOO_LARGE, "at most 1000 labels per request"));
    }
    let c = st.pool.get().await?;
    let (flags, labels_on) = flags(&c, dev.user_id).await?;
    if !labels_on {
        return Ok(Json(flags));
    }
    let rows = accepted(up.labels, now());
    let hash: Vec<&str> = rows.iter().map(|r| r.hash.as_str()).collect();
    let ts: Vec<f64> = rows.iter().map(|r| r.ts).collect();
    let harness: Vec<&str> = rows.iter().map(|r| r.harness.as_str()).collect();
    let project: Vec<&str> = rows.iter().map(|r| r.project.as_str()).collect();
    let v: Vec<i16> = rows.iter().map(|r| r.v).collect();
    let go: Vec<bool> = rows.iter().map(|r| r.go).collect();
    let question: Vec<bool> = rows.iter().map(|r| r.question).collect();
    c.execute(
        "INSERT INTO prompt_labels (user_id, device_id, hash, ts, harness, project, v, go, question)
         SELECT $1, $2, h, t, ha, p, v, g, q
         FROM unnest($3::text[], $4::float8[], $5::text[], $6::text[], $7::int2[], $8::bool[], $9::bool[]) AS x(h, t, ha, p, v, g, q)
         ON CONFLICT (device_id, hash) DO NOTHING",
        &[&dev.user_id, &dev.id, &hash, &ts, &harness, &project, &v, &go, &question],
    )
    .await?;
    Ok(Json(flags))
}

pub struct Stat {
    pub label: &'static str,
    pub value: String,
    pub note: String,
}

pub struct View {
    pub on: bool,
    pub stats: Vec<Stat>,
    pub empty: bool,
}

fn share(n: i64, of: i64) -> String {
    if of == 0 {
        return "0%".into();
    }
    format!("{}%", (n as f64 / of as f64 * 100.0).round() as i64)
}

fn stat(label: &'static str, n: i64, all: i64, what: &str) -> Stat {
    if n == 0 {
        return Stat { label, value: "0%".into(), note: "None yet.".into() };
    }
    let prompts = if n == 1 { "prompt" } else { "prompts" };
    Stat { label, value: format!("{} or more", share(n, all)), note: format!("At least {} {prompts} {what}.", count(n)) }
}

/// The last 30 days. The rules miss more than they catch, so the counts are "at least". Only labels of prompts the
/// device uploaded count, and a copied prompt (a fork, a reopened thread, a second device) once, the way credit counts it.
pub async fn view(c: &impl GenericClient, user_id: i64) -> Result<View> {
    let r = c
        .query_one(
            "SELECT count(*), count(*) FILTER (WHERE go), count(*) FILTER (WHERE question) FROM (
                 SELECT DISTINCT ON (l.ts, e.body->'words', e.body->'shape', e.body->>'harness') l.go, l.question
                 FROM prompt_labels l
                 JOIN events e ON e.device_id = l.device_id AND e.kind = 'prompt' AND e.ts = l.ts AND e.body->>'hash' = l.hash
                 WHERE l.user_id = $1 AND l.ts >= $2
             ) x",
            &[&user_id, &(now() - MONTH_SECS)],
        )
        .await?;
    let (all, go, question): (i64, i64, i64) = (r.get(0), r.get(1), r.get(2));
    let stats = vec![
        Stat { label: "Prompts", value: count(all), note: "Labeled in the last 30 days.".into() },
        stat("Questions", question, all, "asked your agent to explain something"),
        stat("Go-aheads", go, all, "told your agent to keep going"),
    ];
    Ok(View { on: on(c, user_id).await?, stats, empty: all == 0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn l(hash: &str, ts: f64, v: u32, go: bool, question: bool) -> LabelIn {
        LabelIn { hash: hash.into(), ts, harness: Some("claude".into()), project: Some("app".into()), v, go, question }
    }

    #[test]
    fn rows_that_cannot_be_right_are_dropped() {
        let now = 2_000_000_000.0;
        let rows = accepted(
            vec![
                l("abc123", now - 60.0, 1, true, false),
                l("old", now - MAX_AGE_SECS - 1.0, 1, false, true),
                l("future", now + 7200.0, 1, false, false),
                l("v9", now, 9, false, false),
                l("both", now, 1, true, true),
                l("not hex!", now, 1, false, false),
                l("", now, 1, false, false),
            ],
            now,
        );
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].hash.as_str(), rows[0].harness.as_str(), rows[0].project.as_str(), rows[0].go), ("abc123", "claude", "app", true));
    }

    #[test]
    fn one_is_a_prompt_and_none_is_none_yet() {
        let one = stat("Questions", 1, 3, "asked your agent to explain something");
        assert_eq!((one.value.as_str(), one.note.as_str()), ("33% or more", "At least 1 prompt asked your agent to explain something."));
        let two = stat("Go-aheads", 2, 3, "told your agent to keep going");
        assert_eq!(two.note, "At least 2 prompts told your agent to keep going.");
        let none = stat("Go-aheads", 0, 3, "told your agent to keep going");
        assert_eq!((none.value.as_str(), none.note.as_str()), ("0%", "None yet."));
    }

    #[test]
    fn shares_round_and_never_divide_by_zero() {
        assert_eq!(share(0, 0), "0%");
        assert_eq!(share(1, 3), "33%");
        assert_eq!(share(2, 3), "67%");
    }
}
