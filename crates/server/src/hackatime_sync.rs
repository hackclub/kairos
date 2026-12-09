//! Sends a person's credited time for chosen projects into their own Hackatime account as heartbeats of a project
//! named "kairos - <project>". Hackatime credits each project's beats on their own: the gap to the previous beat of
//! that project, at most 120 s, and 0 for the first. Beats are placed so that what Hackatime credits for them never
//! reaches outside time Kairos credited itself, so the total on Hackatime is never more than Kairos's own.

use std::collections::{BTreeSet, HashMap};

use anyhow::{anyhow, bail, Result};
use deadpool_postgres::GenericClient;
use kairos_core::union;
use reqwest::{RequestBuilder, Response, StatusCode};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use serde_json::{json, Value};

use crate::aliases;
use crate::api::stats::load_carved;
use crate::config::Config;
use crate::util::{clean, random_bytes};
use crate::web::pages::project_path;
use crate::St;

pub type Iv = (i64, i64);

pub const SETTLE: i64 = 6 * 3600;
const LATE: i64 = 7 * 86400;
const GAP: i64 = 120;
const STEP: i64 = 60;
const BATCH: usize = 100;
const PER_RUN: usize = 2000;
const NAME_MAX: usize = 200;
pub const PREFIX: &str = "kairos - ";
// Hackatime refuses beats outside 2001..2033.
const EPOCH_MIN: i64 = 1_000_000_000;
const USER_AGENT: &str = concat!("wakatime/kairos (kairos) kairos/", env!("CARGO_PKG_VERSION"), " kairos/", env!("CARGO_PKG_VERSION"));

pub fn key(secret: &str) -> [u8; 32] {
    blake3::derive_key("kairos 2026-12-09 hackatime token", secret.as_bytes())
}

fn aead(key: &[u8; 32]) -> Result<LessSafeKey> {
    Ok(LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, key).map_err(|_| anyhow!("bad key"))?))
}

/// A random nonce, then the sealed token. The user id is bound in, so a row can't be moved to another account.
pub fn seal(key: &[u8; 32], user_id: i64, token: &str) -> Result<Vec<u8>> {
    let nonce = random_bytes::<12>()?;
    let mut buf = token.as_bytes().to_vec();
    aead(key)?
        .seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(user_id.to_be_bytes()), &mut buf)
        .map_err(|_| anyhow!("sealing failed"))?;
    let mut out = nonce.to_vec();
    out.extend_from_slice(&buf);
    Ok(out)
}

pub fn open(key: &[u8; 32], user_id: i64, blob: &[u8]) -> Result<String> {
    if blob.len() < 12 + CHACHA20_POLY1305.tag_len() {
        bail!("sealed token is too short");
    }
    let (nonce, sealed) = blob.split_at(12);
    let mut buf = sealed.to_vec();
    let plain = aead(key)?
        .open_in_place(Nonce::try_assume_unique_for_key(nonce).map_err(|_| anyhow!("bad nonce"))?, Aad::from(user_id.to_be_bytes()), &mut buf)
        .map_err(|_| anyhow!("sealed token did not open"))?;
    Ok(String::from_utf8(plain.to_vec())?)
}

pub fn redirect_uri(cfg: &Config) -> String {
    format!("{}/settings/hackatime/callback", cfg.public_url)
}

pub fn name_for(project: &str) -> String {
    clean(&format!("{PREFIX}{project}"), NAME_MAX)
}

fn merged(mut v: Vec<Iv>) -> Vec<Iv> {
    v.sort_unstable();
    let mut out: Vec<Iv> = Vec::new();
    for (s, e) in v {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out
}

fn minus(target: &[Iv], taken: &[Iv]) -> Vec<Iv> {
    let taken = merged(taken.to_vec());
    let mut out = Vec::new();
    for &(s, e) in target {
        let mut cur = s;
        for &(ts, te) in &taken[taken.partition_point(|t| t.1 <= s)..] {
            if ts >= e {
                break;
            }
            if ts > cur {
                out.push((cur, ts));
            }
            cur = cur.max(te);
        }
        if cur < e {
            out.push((cur, e));
        }
    }
    out
}

/// Credited seconds of the spans inside [lo, hi], each interval rounded inward to whole seconds.
pub fn target_of(spans: impl IntoIterator<Item = (f64, f64)>, lo: i64, hi: i64) -> Vec<Iv> {
    let clipped = spans.into_iter().map(|(s, e)| (s.max(lo as f64), e.min(hi as f64))).filter(|(s, e)| e > s).collect();
    union(clipped)
        .into_iter()
        .map(|(s, e)| (s.ceil() as i64, e.floor() as i64))
        .filter(|(s, e)| e > s)
        .collect()
}

/// What each beat can at most be credited with: the gap to the one before it up to 120 s, the first beat counted as if
/// it had a gap that long (an earlier beat sent later only shortens it). `beats` is sorted and has no repeats.
pub fn cover(beats: &[i64]) -> Vec<Iv> {
    let mut prev: Option<i64> = None;
    beats
        .iter()
        .map(|&b| {
            let len = prev.map_or(GAP, |p| (b - p).min(GAP));
            prev = Some(b);
            (b - len, b)
        })
        .collect()
}

/// The beats to send now, ascending. `own` are the beats already sent for this Hackatime project and `others` what the
/// person's other Hackatime projects from Kairos already cover. Every beat placed is credited inside a stretch of
/// `target` that nothing covers yet.
pub fn plan(target: &[Iv], own: &[i64], others: &[Iv]) -> Vec<i64> {
    let mut taken = cover(own);
    taken.extend_from_slice(others);
    let mut have: BTreeSet<i64> = own.iter().copied().collect();
    let mut out = Vec::new();
    for (s, e) in minus(target, &taken) {
        let anchored = have.range(..=s).next_back() == Some(&s);
        let mut t = if anchored {
            s + STEP
        } else if e - s < GAP {
            continue;
        } else {
            s + GAP
        };
        while t < e {
            if have.insert(t) {
                out.push(t);
            }
            t += STEP;
        }
        if have.insert(e) {
            out.push(e);
        }
    }
    out
}

pub struct Link {
    pub hackatime_user_id: Option<i64>,
    pub broken: bool,
}

pub async fn link(c: &impl GenericClient, user_id: i64) -> Result<Option<Link>> {
    Ok(c.query_opt("SELECT hackatime_user_id, broken_at IS NOT NULL FROM hackatime_links WHERE user_id = $1", &[&user_id])
        .await?
        .map(|r| Link { hackatime_user_id: r.get(0), broken: r.get(1) }))
}

pub struct SyncRow {
    pub project: String,
    pub name: String,
    pub enabled: bool,
    pub caught_up: bool,
    pub sent: f64,
}

/// Each sync row with the seconds Hackatime credits for the beats sent so far.
pub async fn syncs(c: &impl GenericClient, user_id: i64) -> Result<Vec<SyncRow>> {
    let rows = c
        .query(
            "SELECT s.project, s.name, s.enabled, s.caught_up, COALESCE(b.secs, 0)::float8
             FROM hackatime_sync s LEFT JOIN (
                SELECT project, sum(gap) AS secs FROM (
                    SELECT project, LEAST(COALESCE(ts - lag(ts) OVER (PARTITION BY project ORDER BY ts), 0), 120) AS gap
                    FROM hackatime_beats WHERE user_id = $1
                ) g GROUP BY project
             ) b ON b.project = s.project
             WHERE s.user_id = $1 ORDER BY s.enabled_at, s.project",
            &[&user_id],
        )
        .await?;
    Ok(rows.iter().map(|r| SyncRow { project: r.get(0), name: r.get(1), enabled: r.get(2), caught_up: r.get(3), sent: r.get(4) }).collect())
}

/// What Hackatime credits `new` with next to `own`: the gap to the beat before each, at most 120 s.
fn gained(own: &[i64], new: &[i64]) -> i64 {
    let all: BTreeSet<i64> = own.iter().chain(new).copied().collect();
    new.iter().map(|t| all.range(..*t).next_back().map_or(0, |p| (t - p).min(GAP))).sum()
}

pub struct Status {
    pub name: String,
    pub enabled: bool,
    pub caught_up: bool,
    pub sent: f64,
    /// Seconds that aren't on Hackatime yet, and about when the last of them gets there.
    pub waiting: Option<(f64, i64)>,
}

/// How a project stands on Hackatime, from the row that sends it (or the first one that did).
pub async fn status(st: &St, user_id: i64, username: &str, canonical: &str, now: f64) -> Result<Option<Status>> {
    let c = st.pool.get().await?;
    let map = aliases::map(&c, user_id).await?;
    let rows = syncs(&c, user_id).await?;
    drop(c);
    let mine: Vec<&SyncRow> = rows.iter().filter(|r| aliases::canonical(&map, &r.project) == canonical).collect();
    let Some(row) = mine.iter().find(|r| r.enabled).or(mine.first()) else { return Ok(None) };
    let mut waiting = None;
    if row.enabled && row.caught_up {
        let now = now.floor() as i64;
        if let Some(p) = plan_user(st, user_id, username, now).await?.into_iter().find(|p| p.project == row.project && p.seconds > 0) {
            // Each beat goes on the first pass after it settles.
            let at = p.beats.last().map_or(now, |t| t + SETTLE).max(now) + 300;
            waiting = Some((p.seconds as f64, at));
        }
    }
    Ok(Some(Status { name: row.name.clone(), enabled: row.enabled, caught_up: row.caught_up, sent: row.sent, waiting }))
}

enum Fail {
    Refused(u16),
    /// Busy or down: the rest of the pass waits for the next one.
    Busy,
    Other(anyhow::Error),
}

impl From<anyhow::Error> for Fail {
    fn from(e: anyhow::Error) -> Fail {
        Fail::Other(e)
    }
}

async fn answer(req: RequestBuilder) -> Result<Value, Fail> {
    let res: Response = req.send().await.map_err(|e| if e.is_connect() || e.is_timeout() { Fail::Busy } else { Fail::Other(e.without_url().into()) })?;
    let status = res.status();
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(Fail::Refused(status.as_u16())),
        s if s == StatusCode::TOO_MANY_REQUESTS || s.is_server_error() => Err(Fail::Busy),
        s if !s.is_success() => Err(Fail::Other(anyhow!("hackatime answered {s}"))),
        _ => res.json().await.map_err(|e| Fail::Other(e.without_url().into())),
    }
}

fn fail_text(f: Fail) -> anyhow::Error {
    match f {
        Fail::Refused(code) => anyhow!("hackatime answered {code}"),
        Fail::Busy => anyhow!("hackatime is busy or down"),
        Fail::Other(e) => e,
    }
}

pub async fn exchange(st: &St, code: &str, verifier: &str) -> Result<String> {
    let redirect = redirect_uri(&st.config);
    let body = answer(
        st.http
            .post(format!("{}/oauth/token", st.config.hackatime_url))
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", redirect.as_str()),
                ("client_id", st.config.hackatime_client_id.as_str()),
                ("code_verifier", verifier),
            ]),
    )
    .await
    .map_err(fail_text)?;
    body.get("access_token").and_then(Value::as_str).map(str::to_string).ok_or_else(|| anyhow!("hackatime sent no access token"))
}

/// Hackatime's id for the person, when it will say. Nothing else of the profile is read.
pub async fn me(st: &St, token: &str) -> Option<i64> {
    let body = answer(st.http.get(format!("{}/api/v1/authenticated/me", st.config.hackatime_url)).bearer_auth(token)).await.ok()?;
    body.get("id").and_then(Value::as_i64)
}

async fn api_key(st: &St, token: &str) -> Result<String, Fail> {
    let body = answer(st.http.get(format!("{}/api/v1/authenticated/api_keys", st.config.hackatime_url)).bearer_auth(token)).await?;
    match body.get("token").and_then(Value::as_str) {
        Some(k) if !k.is_empty() => Ok(k.to_string()),
        _ => Err(Fail::Other(anyhow!("hackatime sent no api key"))),
    }
}

/// Which of `beats` Hackatime took. Leaving out any of a stretch's beats still credits only inside that stretch.
async fn push(st: &St, api_key: &str, beats: &[Value]) -> Result<Vec<bool>, Fail> {
    let body = answer(
        st.http
            .post(format!("{}/api/hackatime/v1/users/current/heartbeats.bulk", st.config.hackatime_url))
            .bearer_auth(api_key)
            .json(&json!({ "heartbeats": beats })),
    )
    .await?;
    let answers = body.get("responses").and_then(Value::as_array).ok_or_else(|| Fail::Other(anyhow!("hackatime sent no responses")))?;
    if answers.len() != beats.len() {
        return Err(Fail::Other(anyhow!("hackatime answered {} of {} beats", answers.len(), beats.len())));
    }
    Ok(answers.iter().map(|a| a.get(1).and_then(Value::as_i64).is_some_and(|s| (200..300).contains(&s))).collect())
}

struct Planned {
    project: String,
    entity: String,
    name: String,
    beats: Vec<i64>,
    seconds: i64,
    caught_up: bool,
}

async fn beats_since(c: &impl GenericClient, user_id: i64, project: &str, since: i64) -> Result<Vec<i64>> {
    let rows = c
        .query(
            "SELECT ts FROM hackatime_beats WHERE user_id = $1 AND project = $2
               AND ts >= (SELECT COALESCE(max(ts), $3) FROM hackatime_beats WHERE user_id = $1 AND project = $2 AND ts < $3)
             ORDER BY ts",
            &[&user_id, &project, &since],
        )
        .await?;
    Ok(rows.iter().map(|r| r.get(0)).collect())
}

/// What to send for each project that is on. Of the on rows that resolve to one project now, only the earliest sends.
/// A row sends everything it has until one pass gets through all of it, and after that the last week.
async fn plan_user(st: &St, user_id: i64, username: &str, cutoff: i64) -> Result<Vec<Planned>> {
    let c = st.pool.get().await?;
    let rows: Vec<(String, String, bool, bool)> = c
        .query("SELECT project, name, enabled, caught_up FROM hackatime_sync WHERE user_id = $1 ORDER BY enabled_at, project", &[&user_id])
        .await?
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
        .collect();
    let map = aliases::map(&c, user_id).await?;
    let canonical = |p: &str| aliases::canonical(&map, p).to_string();
    let mut senders: Vec<(&(String, String, bool, bool), String)> = Vec::new();
    for r in rows.iter().filter(|r| r.2) {
        let canon = canonical(&r.0);
        if !senders.iter().any(|s| s.1 == canon) {
            senders.push((r, canon));
        }
    }
    struct Work {
        project: String,
        name: String,
        canonical: String,
        since: i64,
        own: Vec<i64>,
        others: Vec<Iv>,
        caught_up: bool,
    }
    let mut work = Vec::new();
    for (row, canon) in senders {
        let since = (if row.3 { cutoff - LATE } else { 0 }).max(EPOCH_MIN);
        if since >= cutoff {
            continue;
        }
        let own = beats_since(&c, user_id, &row.0, since).await?;
        let mut others = Vec::new();
        // All of them, not only the ones that resolve here now: an unmerge moves time another one already sent.
        for sib in rows.iter().filter(|s| s.0 != row.0) {
            others.extend(cover(&beats_since(&c, user_id, &sib.0, since).await?));
        }
        work.push(Work { project: row.0.clone(), name: row.1.clone(), canonical: canon, since, own, others, caught_up: row.3 });
    }
    drop(c);
    let Some(from) = work.iter().map(|w| w.since).min() else { return Ok(Vec::new()) };
    let spans = load_carved(st, user_id, from as f64, cutoff as f64).await.map_err(|e| anyhow!("loading spans: {}", e.status))?;
    let mut out = Vec::new();
    for w in work {
        let mine = spans.iter().filter(|s| s.project.as_deref() == Some(w.canonical.as_str())).map(|s| (s.start, s.end));
        let beats = plan(&target_of(mine, w.since, cutoff), &w.own, &w.others);
        if !beats.is_empty() || !w.caught_up {
            let entity = format!("{}{}", st.config.public_url, project_path(username, &w.canonical));
            let seconds = gained(&w.own, &beats);
            out.push(Planned { project: w.project, entity, name: w.name, beats, seconds, caught_up: w.caught_up });
        }
    }
    Ok(out)
}

async fn send(st: &St, user_id: i64, username: &str, token: &str, cutoff: i64) -> Result<usize, Fail> {
    let mut planned = plan_user(st, user_id, username, cutoff).await?;
    let mut left = PER_RUN;
    let mut finished = Vec::new();
    for p in &mut planned {
        if !p.caught_up && p.beats.len() <= left {
            finished.push(p.project.clone());
        }
        p.beats.truncate(left);
        left -= p.beats.len();
    }
    let all: Vec<(usize, i64)> = planned.iter().enumerate().flat_map(|(i, p)| p.beats.iter().map(move |t| (i, *t))).collect();
    let key = if all.is_empty() { String::new() } else { api_key(st, token).await? };
    for batch in all.chunks(BATCH) {
        let beats: Vec<Value> = batch
            .iter()
            .map(|&(i, t)| {
                let p = &planned[i];
                json!({ "time": t, "project": p.name, "entity": p.entity, "type": "app", "category": "kairos", "is_write": false, "user_agent": USER_AGENT })
            })
            .collect();
        let took = push(st, &key, &beats).await?;
        let kept: Vec<&(usize, i64)> = batch.iter().zip(&took).filter(|(_, ok)| **ok).map(|(b, _)| b).collect();
        if kept.len() < batch.len() {
            tracing::warn!(user_id, refused = batch.len() - kept.len(), "hackatime refused some beats");
        }
        let projects: Vec<&str> = kept.iter().map(|&&(i, _)| planned[i].project.as_str()).collect();
        let times: Vec<i64> = kept.iter().map(|b| b.1).collect();
        st.pool
            .get()
            .await
            .map_err(anyhow::Error::from)?
            .execute(
                "INSERT INTO hackatime_beats (user_id, project, ts) SELECT $1, p, t FROM UNNEST($2::text[], $3::bigint[]) AS x(p, t) ON CONFLICT DO NOTHING",
                &[&user_id, &projects, &times],
            )
            .await
            .map_err(anyhow::Error::from)?;
    }
    if !finished.is_empty() {
        st.pool
            .get()
            .await
            .map_err(anyhow::Error::from)?
            .execute("UPDATE hackatime_sync SET caught_up = TRUE WHERE user_id = $1 AND project = ANY($2)", &[&user_id, &finished])
            .await
            .map_err(anyhow::Error::from)?;
    }
    Ok(all.len())
}

async fn broken(st: &St, user_id: i64, code: u16) -> Result<()> {
    st.pool
        .get()
        .await?
        .execute("UPDATE hackatime_links SET broken_at = now(), last_error = $2 WHERE user_id = $1", &[&user_id, &format!("Hackatime answered {code}")])
        .await?;
    Ok(())
}

/// At most once an hour: what Hackatime says each synced project adds up to.
async fn report(st: &St, user_id: i64, token: &str) -> Result<(), Fail> {
    let (due, names) = {
        let c = st.pool.get().await.map_err(anyhow::Error::from)?;
        let due = c
            .execute(
                "UPDATE hackatime_links SET checked_at = now() WHERE user_id = $1 AND (checked_at IS NULL OR checked_at < now() - interval '1 hour')",
                &[&user_id],
            )
            .await
            .map_err(anyhow::Error::from)?
            == 1;
        let names: Vec<String> = c
            .query("SELECT name FROM hackatime_sync WHERE user_id = $1", &[&user_id])
            .await
            .map_err(anyhow::Error::from)?
            .iter()
            .map(|r| r.get(0))
            .collect();
        (due, names)
    };
    if !due {
        return Ok(());
    }
    let body = answer(st.http.get(format!("{}/api/v1/authenticated/projects", st.config.hackatime_url)).bearer_auth(token)).await?;
    let seen: HashMap<&str, f64> = body
        .get("projects")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|p| Some((p.get("name")?.as_str()?, p.get("total_seconds")?.as_f64()?))).collect())
        .unwrap_or_default();
    let c = st.pool.get().await.map_err(anyhow::Error::from)?;
    for name in names {
        if let Some(secs) = seen.get(name.as_str()) {
            c.execute("UPDATE hackatime_sync SET reported_seconds = $3, reported_at = now() WHERE user_id = $1 AND name = $2", &[&user_id, &name, secs])
                .await
                .map_err(anyhow::Error::from)?;
        }
    }
    Ok(())
}

enum Step {
    Done(usize),
    Busy,
}

async fn sync_user(st: &St, user_id: i64, username: &str, token: &str, cutoff: i64) -> Result<Step> {
    let sent = match send(st, user_id, username, token, cutoff).await {
        Ok(n) => n,
        Err(Fail::Refused(code)) => {
            broken(st, user_id, code).await?;
            return Ok(Step::Done(0));
        }
        Err(Fail::Busy) => return Ok(Step::Busy),
        Err(Fail::Other(e)) => return Err(e),
    };
    match report(st, user_id, token).await {
        Ok(()) => {}
        Err(Fail::Refused(code)) => broken(st, user_id, code).await?,
        Err(Fail::Busy) => return Ok(Step::Busy),
        Err(Fail::Other(e)) => return Err(e),
    }
    Ok(Step::Done(sent))
}

/// One pass over everyone signed in to Hackatime, sending what has settled by `now`. Returns the beats sent.
pub async fn run(st: &St, now: f64) -> Result<usize> {
    let Some(key) = st.hackatime_key.as_ref() else { return Ok(0) };
    let cutoff = now.floor() as i64 - SETTLE;
    let users = st
        .pool
        .get()
        .await?
        .query(
            "SELECT l.user_id, l.token_enc, u.username FROM hackatime_links l JOIN users u ON u.id = l.user_id
             WHERE l.broken_at IS NULL AND EXISTS (SELECT 1 FROM hackatime_sync s WHERE s.user_id = l.user_id AND s.enabled) ORDER BY l.user_id",
            &[],
        )
        .await?;
    let mut sent = 0;
    for r in users {
        let (user_id, enc, username): (i64, Vec<u8>, String) = (r.get(0), r.get(1), r.get(2));
        let Ok(token) = open(key, user_id, &enc) else {
            tracing::warn!(user_id, "a stored hackatime token did not open");
            continue;
        };
        match sync_user(st, user_id, &username, &token, cutoff).await {
            Ok(Step::Done(n)) => sent += n,
            Ok(Step::Busy) => break,
            Err(e) => tracing::warn!(user_id, error = format!("{e:#}"), "hackatime sync failed"),
        }
    }
    Ok(sent)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What Hackatime credits for a project's beats: the gap to the one before, at most 120 s, and nothing for the first.
    fn credited(beats: &[i64]) -> Vec<Iv> {
        let mut sorted = beats.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        sorted.windows(2).map(|w| (w[1] - (w[1] - w[0]).min(GAP), w[1])).collect()
    }

    fn total(iv: &[Iv]) -> i64 {
        iv.iter().map(|(s, e)| e - s).sum()
    }

    fn inside(target: &[Iv], (s, e): Iv) -> bool {
        e <= s || target.iter().any(|&(ts, te)| ts <= s && e <= te)
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self, n: i64) -> i64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as i64
        }
    }

    #[test]
    fn only_credit_whose_project_is_final_is_sent() {
        use kairos_core::credit::{FILL_SECS, TURN_MAX_SECS};
        assert!(SETTLE as f64 >= FILL_SECS.max(TURN_MAX_SECS) + crate::credit::SETTLE, "a beat sent can't move to another project");
    }

    #[test]
    fn what_new_beats_add_follows_the_gap_to_the_one_before() {
        assert_eq!(gained(&[], &[1120, 1180, 1240]), 120);
        assert_eq!(gained(&[1000], &[1060, 1500]), 60 + 120);
        assert_eq!(gained(&[1000, 2000], &[1500]), 120, "a beat before an old one counts only its own gap");
    }

    #[test]
    fn a_name_is_prefixed_and_capped() {
        assert_eq!(name_for("obaym/kairos"), "kairos - obaym/kairos");
        assert_eq!(name_for(&"x".repeat(500)).chars().count(), NAME_MAX);
    }

    #[test]
    fn tokens_open_only_for_their_account() {
        let k = key("a test key that is long enough to use");
        let sealed = seal(&k, 7, "tok-secret").unwrap();
        assert!(!sealed.windows(10).any(|w| w == b"tok-secret"));
        assert_eq!(open(&k, 7, &sealed).unwrap(), "tok-secret");
        assert!(open(&k, 8, &sealed).is_err());
        assert!(open(&key("another key that is long enough to use"), 7, &sealed).is_err());
        let mut flipped = sealed.clone();
        *flipped.last_mut().unwrap() ^= 1;
        assert!(open(&k, 7, &flipped).is_err());
        assert!(open(&k, 7, &sealed[..20]).is_err());
        assert_ne!(sealed, seal(&k, 7, "tok-secret").unwrap(), "a fresh nonce each time");
    }

    #[test]
    fn spans_round_inward_and_clip() {
        assert_eq!(target_of([(100.4, 200.9), (200.9, 300.0)], 0, 1000), vec![(101, 300)]);
        assert_eq!(target_of([(100.0, 200.0)], 150, 1000), vec![(150, 200)]);
        assert_eq!(target_of([(100.0, 200.0)], 0, 150), vec![(100, 150)]);
        assert_eq!(target_of([(100.2, 100.8)], 0, 1000), vec![]);
        assert_eq!(target_of([(0.0, 10.4), (10.6, 20.0)], 0, 100), vec![(0, 10), (11, 20)]);
    }

    #[test]
    fn covers_follow_the_gap_to_the_beat_before() {
        assert_eq!(cover(&[1000, 1060, 1300]), vec![(880, 1000), (1000, 1060), (1180, 1300)]);
        assert_eq!(cover(&[]), vec![]);
    }

    #[test]
    fn a_first_span_starts_two_minutes_in() {
        assert_eq!(plan(&[(1000, 1300)], &[], &[]), vec![1120, 1180, 1240, 1300]);
        assert_eq!(plan(&[(1000, 1130)], &[], &[]), vec![1120, 1130]);
        assert_eq!(plan(&[(1000, 1119)], &[], &[]), Vec::<i64>::new());
    }

    #[test]
    fn a_span_after_an_earlier_one_gets_all_of_its_length() {
        let first = plan(&[(1000, 1300)], &[], &[]);
        let next = plan(&[(1000, 1300), (5000, 5500)], &first, &[]);
        assert_eq!(next[0], 5120);
        assert_eq!(*next.last().unwrap(), 5500);
        let all: Vec<i64> = first.iter().chain(&next).copied().collect();
        assert_eq!(total(&credited(&all)), (1300 - 1120) + 500);
    }

    #[test]
    fn an_extended_span_continues_from_its_last_beat() {
        let first = plan(&[(1000, 1300)], &[], &[]);
        let more = plan(&[(1000, 1500)], &first, &[]);
        assert_eq!(more, vec![1360, 1420, 1480, 1500]);
        assert!(plan(&[(1000, 1500)], &[first, more].concat(), &[]).is_empty(), "nothing is sent twice");
    }

    #[test]
    fn a_late_span_inside_the_window_fills_in() {
        let sent = plan(&[(10_000, 10_300)], &[], &[]);
        let filled = plan(&[(5000, 5200), (10_000, 10_300)], &sent, &[]);
        assert_eq!(filled, vec![5120, 5180, 5200]);
    }

    #[test]
    fn other_names_of_the_same_project_are_not_sent_again() {
        let other = cover(&[1120, 1180, 1240, 1300]);
        assert!(plan(&[(1000, 1300)], &[], &other).is_empty());
        assert_eq!(plan(&[(1000, 1500)], &[], &other), vec![1420, 1480, 1500]);
    }

    #[test]
    fn what_hackatime_credits_never_leaves_the_target() {
        for seed in 1..200u64 {
            let mut rng = Rng(seed * 0x9e37_79b9_7f4a_7c15 | 1);
            let mut spans: Vec<(i64, i64)> = Vec::new();
            let mut sent: Vec<i64> = Vec::new();
            let mut cutoff = 1_700_000_000;
            for _ in 0..12 {
                cutoff += rng.next(3 * 86400) + 600;
                for _ in 0..rng.next(4) + 1 {
                    let start = cutoff - rng.next(2 * 86400) - 100;
                    spans.push((start, start + 30 + rng.next(4000)));
                }
                if !spans.is_empty() && rng.next(3) == 0 {
                    let i = rng.next(spans.len() as i64) as usize;
                    spans[i].1 = (spans[i].1 + rng.next(900)).min(cutoff);
                }
                let since = if sent.is_empty() { 0 } else { cutoff - LATE };
                let mut own: Vec<i64> = sent.iter().copied().filter(|t| *t >= since).collect();
                if let Some(p) = sent.iter().copied().filter(|t| *t < since).max() {
                    own.insert(0, p);
                }
                let target = target_of(spans.iter().map(|&(s, e)| (s as f64, e as f64)), since, cutoff);
                let fresh = plan(&target, &own, &[]);
                assert!(fresh.iter().all(|t| !sent.contains(t)), "seed {seed}: a beat was sent twice");
                assert!(fresh.windows(2).all(|w| w[0] < w[1]), "seed {seed}: beats are ascending");
                assert!(fresh.iter().all(|t| target.iter().any(|&(s, e)| s <= *t && *t <= e)), "seed {seed}: a beat outside the target");
                let mut fresh = fresh;
                if rng.next(4) == 0 {
                    fresh.truncate(rng.next(fresh.len() as i64 + 1) as usize);
                }
                sent.extend(fresh);
                sent.sort_unstable();
                let whole = target_of(spans.iter().map(|&(s, e)| (s as f64, e as f64)), 0, cutoff);
                let credits = credited(&sent);
                assert!(credits.iter().all(|c| inside(&whole, *c)), "seed {seed}: credited {credits:?} outside {whole:?}");
                assert!(total(&credits) <= total(&whole), "seed {seed}: more credited than Kairos has");
            }
        }
    }

    #[test]
    fn a_long_simple_span_is_sent_in_full_once_something_came_before_it() {
        let mut sent = plan(&[(10_000, 10_600)], &[], &[]);
        let more = plan(&[(10_000, 10_600), (20_000, 20_000 + 5 * 3600)], &sent, &[]);
        sent.extend(more);
        assert_eq!(total(&credited(&sent)), (600 - 120) + 5 * 3600);
    }

    #[test]
    fn extending_in_small_steps_credits_the_same_as_all_at_once() {
        let mut sent = plan(&[(0, 600)], &[], &[]);
        let mut end = 100;
        let mut rng = Rng(7);
        for _ in 0..50 {
            end += rng.next(500) + 1;
            let more = plan(&[(0, 600), (1000, 1000 + end)], &sent, &[]);
            sent.extend(more);
            sent.sort_unstable();
        }
        let whole = [(0, 600), (1000, 1000 + end)];
        assert!(credited(&sent).iter().all(|c| inside(&whole, *c)));
        assert_eq!(total(&credited(&sent)), (600 - 120) + end);
    }
}
