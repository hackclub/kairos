//! Sends a person's credited time for chosen projects into their own Hackatime account as heartbeats of a project
//! named "kairos - <project>". Hackatime credits each project's beats on their own: the gap to the previous beat of
//! that project, at most 120 s, and 0 for the first. So it can't credit a few seconds that stand alone: small pieces of
//! credit add up and go out together close to where they were earned, inside the same local day. A day on Hackatime
//! never gets more than Kairos credited it.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{anyhow, bail, Result};
use chrono_tz::Tz;
use deadpool_postgres::GenericClient;
use kairos_core::union;
use reqwest::{RequestBuilder, Response, StatusCode};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use serde_json::{json, Value};

use crate::aliases;
use crate::api::stats::load_carved;
use crate::config::Config;
use crate::credit::{day_start, local_day};
use crate::flags::{self, Audience, Flag};
use crate::util::{clean, random_bytes};
use crate::web::pages::project_path;
use crate::St;

pub type Iv = (i64, i64);
/// An interval in fractional seconds, the way Kairos credits time.
pub type Span = (f64, f64);

pub const SETTLE: i64 = 6 * 3600;
const LATE: i64 = 7 * 86400;
const GAP: i64 = 120;
const STEP: i64 = 60;
const BATCH: usize = 100;
const PER_RUN: usize = 2000;
const NAME_MAX: usize = 200;
const BACKOFF_BASE: f64 = 600.0;
// Well under LATE (7 days), so beats from a failing streak still send once it works again.
const BACKOFF_MAX: f64 = 4.0 * 3600.0;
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

/// Credited time of the spans inside [lo, hi], fractions of a second kept.
pub fn target_of(spans: impl IntoIterator<Item = Span>, lo: i64, hi: i64) -> Vec<Span> {
    let clipped = spans.into_iter().map(|(s, e)| (s.max(lo as f64), e.min(hi as f64))).filter(|(s, e)| e > s).collect();
    union(clipped)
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

/// The whole seconds in `iv`.
fn secs(iv: &[Span]) -> i64 {
    iv.iter().map(|(s, e)| e - s).sum::<f64>().floor() as i64
}

/// The local day `t` falls in, as [start, end).
fn day_of(tz: Tz, t: i64) -> Iv {
    let d = local_day(tz, t as f64);
    let start = day_start(tz, d) as i64;
    (start, d.succ_opt().map_or(start + 86_400, |n| day_start(tz, n) as i64))
}

/// `iv` cut where local days end, by day.
pub fn split(tz: Tz, iv: &[Span]) -> BTreeMap<Iv, Vec<Span>> {
    let mut out: BTreeMap<Iv, Vec<Span>> = BTreeMap::new();
    for &(mut s, e) in iv {
        while s < e {
            let day = day_of(tz, s.floor() as i64);
            let cut = e.min(day.1 as f64);
            out.entry(day).or_default().push((s, cut));
            s = cut;
        }
    }
    out
}

/// What `beats` cover each local day, by day start.
pub fn covered_by_day(tz: Tz, beats: &[i64]) -> HashMap<i64, i64> {
    let covers: Vec<Span> = cover(beats).into_iter().map(|(s, e)| (s as f64, e as f64)).collect();
    split(tz, &covers).into_iter().map(|(day, list)| (day.0, secs(&list))).collect()
}

/// A block in whole seconds, from the whole second at or after its start less what rounding took off the blocks before it
/// (`carry`) to the whole second at or below its end. Returns it and what rounding took off up to and including it.
fn round((s, e): Span, carry: f64) -> (Iv, f64) {
    let iv = ((s - carry).ceil() as i64, e.floor() as i64);
    (iv, carry + (e - s) - (iv.1 - iv.0) as f64)
}

/// Where a day's credit goes on Hackatime, which can't credit less than two minutes that stand alone. Pieces add up as
/// they come: one less than two minutes after the last block joins it, otherwise they go out once they reach two
/// minutes, ending where the last of them ends. When the day is over, what's left joins its last block. Every block ends
/// by the end of the pieces it holds.
///
/// Fractions of a second add up in the pool and are only rounded away on the blocks: each block hands what rounding took
/// off it to the next one, which starts that much earlier (the blocks are at least two minutes apart). What rounding has
/// taken off up to any block stays under two seconds, so a finished day's blocks add up to its credit less two seconds,
/// and never to more. A block's start doesn't move as its last piece grows, only its end does.
pub fn blocks(pieces: &[Span], complete: bool) -> Vec<Iv> {
    let gap = GAP as f64;
    let mut out: Vec<Span> = Vec::new();
    let mut carry = 0.0;
    let mut pool = 0.0;
    for &(s, e) in pieces {
        pool += e - s;
        if let Some(last) = out.last_mut().filter(|l| s - l.1 < gap) {
            last.1 += pool;
            pool = 0.0;
            continue;
        }
        let next = out.last().map_or(0.0, |&b| round(b, carry).1);
        let (start, end) = ((e - pool - next).ceil() as i64, e.floor() as i64);
        if end - start >= GAP {
            carry = next;
            out.push((e - pool, e));
            pool = 0.0;
        }
    }
    if complete {
        if let Some(last) = out.last_mut() {
            last.1 += pool;
        }
    }
    let mut carry = 0.0;
    out.into_iter()
        .map(|b| {
            let (iv, left) = round(b, carry);
            carry = left;
            iv
        })
        .collect()
}

/// A project's new beats, day by day (`days` are local days with Kairos's pieces in them). A day gets at most what Kairos
/// credited it less what the project's names already cover there (`have`), and at most what the day has `left` across
/// all of the person's synced projects, so time another project already sent (before an unmerge) doesn't go again.
/// `others` is what the project's other names cover.
pub fn plan_days(days: &[(Iv, Vec<Span>)], cutoff: i64, own: &[i64], others: &[Iv], have: &HashMap<i64, i64>, left: &mut HashMap<i64, i64>) -> Vec<i64> {
    let mut known: BTreeSet<i64> = own.iter().copied().collect();
    let mut out = Vec::new();
    for (day, mine) in days {
        // Hackatime counts a beat on the day of its time, and a day's end is the next one's start.
        let mine: Vec<Span> = mine.iter().map(|&(s, e)| (s, e.min((day.1 - 1) as f64))).filter(|(s, e)| e > s).collect();
        let room = left.get(&day.0).copied().unwrap_or(0);
        let mut budget = (secs(&mine) - have.get(&day.0).copied().unwrap_or(0)).min(room);
        if budget <= 0 {
            continue;
        }
        let list: Vec<i64> = known.iter().copied().collect();
        let mut spent = 0;
        for t in plan(&blocks(&mine, day.1 <= cutoff), &list, others) {
            let g = known.range(..t).next_back().map_or(GAP, |p| (t - p).min(GAP));
            if g > budget {
                break;
            }
            budget -= g;
            spent += g;
            known.insert(t);
            out.push(t);
        }
        if let Some(l) = left.get_mut(&day.0) {
            *l -= spent;
        }
    }
    out.sort_unstable();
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
pub async fn status(st: &St, user_id: i64, username: &str, tz: Tz, canonical: &str, now: f64) -> Result<Option<Status>> {
    let c = st.pool.get().await?;
    let map = aliases::map(&c, user_id).await?;
    let rows = syncs(&c, user_id).await?;
    drop(c);
    let mine: Vec<&SyncRow> = rows.iter().filter(|r| aliases::canonical(&map, &r.project) == canonical).collect();
    let Some(row) = mine.iter().find(|r| r.enabled).or(mine.first()) else { return Ok(None) };
    let mut waiting = None;
    if row.enabled && row.caught_up {
        let now = now.floor() as i64;
        if let Some(p) = plan_user(st, user_id, username, tz, now).await?.into_iter().find(|p| p.project == row.project && p.seconds > 0) {
            // A beat goes on the first pass after it settles, and what a day has left once the day is over and settled.
            let last = p.beats.last().copied().unwrap_or(now);
            let day_end = day_of(tz, last).1;
            let at = (if day_end <= now { day_end } else { last } + SETTLE).max(now) + 300;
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

pub struct Account {
    pub id: i64,
    pub slack_id: Option<String>,
}

/// Whose Hackatime account the token is for. Nothing else of the profile is read.
pub async fn me(st: &St, token: &str) -> Result<Account> {
    let body = answer(st.http.get(format!("{}/api/v1/authenticated/me", st.config.hackatime_url)).bearer_auth(token)).await.map_err(fail_text)?;
    let id = body.get("id").and_then(Value::as_i64).ok_or_else(|| anyhow!("hackatime sent no account id"))?;
    Ok(Account { id, slack_id: body.get("slack_id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string) })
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
async fn plan_user(st: &St, user_id: i64, username: &str, tz: Tz, cutoff: i64) -> Result<Vec<Planned>> {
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
    // Whole days, so a day's budget never splits.
    let since_of = |caught_up: bool| (if caught_up { day_of(tz, cutoff - LATE).0 } else { 0 }).max(EPOCH_MIN);
    let Some(from) = senders.iter().map(|(r, _)| since_of(r.3)).min().filter(|f| *f < cutoff) else { return Ok(Vec::new()) };
    let mut beats: HashMap<String, Vec<i64>> = HashMap::new();
    for r in &rows {
        beats.insert(r.0.clone(), beats_since(&c, user_id, &r.0, from).await?);
    }
    drop(c);
    let spans = load_carved(st, user_id, from as f64, cutoff as f64).await.map_err(|e| anyhow!("loading spans: {}", e.status))?;
    let mut pieces: HashMap<String, Vec<(Iv, Vec<Span>)>> = HashMap::new();
    for canon in rows.iter().map(|r| canonical(&r.0)).collect::<BTreeSet<_>>() {
        let mine = spans.iter().filter(|s| s.project.as_deref() == Some(canon.as_str())).map(|s| (s.start, s.end));
        let days = split(tz, &target_of(mine, from, cutoff)).into_iter().collect();
        pieces.insert(canon, days);
    }
    let mut left: HashMap<i64, i64> = HashMap::new();
    for (day, list) in pieces.values().flatten() {
        *left.entry(day.0).or_default() += secs(list);
    }
    let mut covered: HashMap<&str, HashMap<i64, i64>> = HashMap::new();
    for r in &rows {
        let by_day = covered_by_day(tz, &beats[&r.0]);
        for (day, secs) in &by_day {
            if let Some(l) = left.get_mut(day) {
                *l -= secs;
            }
        }
        covered.insert(r.0.as_str(), by_day);
    }
    let mut out = Vec::new();
    for (row, canon) in senders {
        let since = since_of(row.3);
        let days: Vec<(Iv, Vec<Span>)> = pieces[&canon].iter().filter(|(d, _)| d.0 >= since).cloned().collect();
        let names: Vec<&str> = rows.iter().filter(|s| s.0 != row.0 && canonical(&s.0) == canon).map(|s| s.0.as_str()).collect();
        let others: Vec<Iv> = names.iter().flat_map(|n| cover(&beats[*n])).collect();
        let mut have = covered[row.0.as_str()].clone();
        for n in &names {
            for (day, secs) in &covered[n] {
                *have.entry(*day).or_default() += secs;
            }
        }
        let own = &beats[&row.0];
        let fresh = plan_days(&days, cutoff, own, &others, &have, &mut left);
        if !fresh.is_empty() || !row.3 {
            let entity = format!("{}{}", st.config.public_url, project_path(username, &canon));
            let seconds = gained(own, &fresh);
            out.push(Planned { project: row.0.clone(), entity, name: row.1.clone(), beats: fresh, seconds, caught_up: row.3 });
        }
    }
    Ok(out)
}

async fn send(st: &St, user_id: i64, username: &str, tz: Tz, token: &str, cutoff: i64) -> Result<usize, Fail> {
    let mut planned = plan_user(st, user_id, username, tz, cutoff).await?;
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

async fn sync_user(st: &St, user_id: i64, username: &str, tz: Tz, token: &str, cutoff: i64) -> Result<Step> {
    let sent = match send(st, user_id, username, tz, token, cutoff).await {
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

#[derive(Default)]
pub struct Backoff(std::sync::Mutex<HashMap<i64, (u32, f64)>>);

impl Backoff {
    fn wait_for(failures: u32) -> f64 {
        let mult = 1u64 << failures.saturating_sub(1).min(10);
        (BACKOFF_BASE * mult as f64).min(BACKOFF_MAX)
    }

    fn ready(&self, user_id: i64, now: f64) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).get(&user_id).is_none_or(|&(_, next_at)| now >= next_at)
    }

    fn fail(&self, user_id: i64, now: f64) -> Option<f64> {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(user_id).or_insert((0, 0.0));
        entry.0 = entry.0.saturating_add(1);
        let wait = Self::wait_for(entry.0);
        entry.1 = now + wait;
        (entry.0 == 1).then_some(wait)
    }

    pub fn clear(&self, user_id: i64) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).remove(&user_id);
    }
}

/// One pass over everyone signed in to Hackatime, sending what has settled by `now`. Returns the beats sent.
pub async fn run(st: &St, now: f64) -> Result<usize> {
    let Some(key) = st.hackatime_key.as_ref() else { return Ok(0) };
    let started = std::time::Instant::now();
    let audience = flags::audience(&st.pool, Flag::HackatimeSync).await?;
    if audience == Audience::Off {
        return Ok(0);
    }
    let everyone = audience == Audience::Everyone;
    let cutoff = now.floor() as i64 - SETTLE;
    let users = st
        .pool
        .get()
        .await?
        .query(
            "SELECT l.user_id, l.token_enc, u.username, u.timezone FROM hackatime_links l JOIN users u ON u.id = l.user_id
             WHERE l.broken_at IS NULL AND EXISTS (SELECT 1 FROM hackatime_sync s WHERE s.user_id = l.user_id AND s.enabled)
               AND ($1 OR u.role IN ('admin', 'superadmin')) ORDER BY l.user_id",
            &[&everyone],
        )
        .await?;
    let mut sent = 0;
    for r in users {
        let (user_id, enc, username): (i64, Vec<u8>, String) = (r.get(0), r.get(1), r.get(2));
        if !st.hackatime_backoff.ready(user_id, now) {
            continue;
        }
        let tz: Tz = r.get::<_, String>(3).parse().unwrap_or(chrono_tz::UTC);
        let Ok(token) = open(key, user_id, &enc) else {
            if let Some(wait) = st.hackatime_backoff.fail(user_id, now) {
                tracing::warn!(user_id, retry_secs = wait as i64, "a stored hackatime token did not open");
            }
            continue;
        };
        match sync_user(st, user_id, &username, tz, &token, cutoff).await {
            Ok(Step::Done(n)) => {
                st.hackatime_backoff.clear(user_id);
                sent += n;
            }
            Ok(Step::Busy) => break,
            Err(e) => {
                if let Some(wait) = st.hackatime_backoff.fail(user_id, now) {
                    tracing::warn!(user_id, retry_secs = wait as i64, error = format!("{e:#}"), "hackatime sync failed");
                }
            }
        }
    }
    if let Some(ms) = crate::util::slow_since(started) {
        tracing::warn!(beats = sent, ms = %format!("{ms:.1}"), "slow hackatime sync pass");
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

    /// The old whole-second target: each merged interval rounded inward.
    fn rounded_in(spans: &[Span], lo: i64, hi: i64) -> Vec<Iv> {
        target_of(spans.iter().copied(), lo, hi).into_iter().map(|(s, e)| (s.ceil() as i64, e.floor() as i64)).filter(|(s, e)| e > s).collect()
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
    fn spans_merge_and_clip_and_keep_their_fractions() {
        assert_eq!(target_of([(100.4, 200.9), (200.9, 300.0)], 0, 1000), vec![(100.4, 300.0)]);
        assert_eq!(target_of([(100.0, 200.0)], 150, 1000), vec![(150.0, 200.0)]);
        assert_eq!(target_of([(100.0, 200.0)], 0, 150), vec![(100.0, 150.0)]);
        assert_eq!(target_of([(100.2, 100.8)], 0, 1000), vec![(100.2, 100.8)]);
        assert_eq!(target_of([(0.0, 10.4), (10.6, 20.0)], 0, 100), vec![(0.0, 10.4), (10.6, 20.0)]);
        assert_eq!(target_of([(100.0, 100.0), (50.0, 40.0)], 0, 1000), vec![]);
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
            let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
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
                let all: Vec<Span> = spans.iter().map(|&(s, e)| (s as f64, e as f64)).collect();
                let target = rounded_in(&all, since, cutoff);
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
                let whole = rounded_in(&all, 0, cutoff);
                let credits = credited(&sent);
                assert!(credits.iter().all(|c| inside(&whole, *c)), "seed {seed}: credited {credits:?} outside {whole:?}");
                assert!(total(&credits) <= total(&whole), "seed {seed}: more credited than Kairos has");
            }
        }
    }

    #[test]
    fn small_pieces_add_up_into_blocks_that_stay_in_their_day() {
        assert_eq!(blocks(&[(0.0, 60.0), (100.0, 160.0)], false), vec![(40, 160)]);
        assert_eq!(blocks(&[(0.0, 60.0), (100.0, 160.0), (200.0, 210.0)], false), vec![(40, 170)], "a piece soon after a block joins it");
        assert_eq!(blocks(&[(0.0, 150.0), (1000.0, 1010.0)], false), vec![(0, 150)], "a lone bit waits for the day to end");
        assert_eq!(blocks(&[(0.0, 150.0), (1000.0, 1010.0)], true), vec![(0, 160)]);
        assert_eq!(blocks(&[(0.0, 50.0), (1000.0, 1050.0)], true), vec![], "a day with less than two minutes in all sends nothing");
    }

    #[test]
    fn a_choppy_day_goes_out_whole_once_it_is_over() {
        let pieces: Vec<Span> = (0..60).map(|i| (1000.0 + i as f64 * 60.0, 1006.0 + i as f64 * 60.0)).collect();
        let days = vec![((0, 86_400), pieces.clone())];
        let mut left = HashMap::from([(0, 360)]);
        let sent = plan_days(&days, 86_400, &[], &[], &HashMap::new(), &mut left);
        assert_eq!(total(&credited(&sent)), 360 - 120, "all of it but the first two minutes ever");
        assert_eq!(left[&0], 0);
    }

    #[test]
    fn a_day_on_hackatime_gets_what_kairos_credited_it_to_within_a_few_seconds_and_never_more() {
        let base = 1_780_272_000;
        let fraction = |rng: &mut Rng| rng.next(1000) as f64 / 1000.0;
        for seed in 1..150u64 {
            let tz = if seed % 2 == 0 { chrono_tz::UTC } else { chrono_tz::Asia::Kolkata };
            let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            let mut spans: Vec<Span> = Vec::new();
            let mut t = base;
            while t < base + 4 * 86_400 {
                let pause = if rng.next(6) == 0 { 6 * 3600 } else { 300 };
                t += rng.next(pause) + 1;
                let long = rng.next(8) == 0;
                let len = rng.next(if long { 3600 } else { 40 });
                let start = t as f64 + fraction(&mut rng);
                spans.push((start, start + len as f64 + fraction(&mut rng)));
                t += len + 1;
            }
            let pieces_at = |cutoff: i64| split(tz, &target_of(spans.iter().copied(), base, cutoff));
            let mut sent: Vec<i64> = Vec::new();
            let mut cutoff = base;
            for pass in 0.. {
                let last = cutoff > base + 6 * 86_400;
                cutoff += rng.next(4 * 3600) + 60;
                let days: Vec<(Iv, Vec<Span>)> = pieces_at(cutoff).into_iter().collect();
                let have = covered_by_day(tz, &sent);
                let mut left: HashMap<i64, i64> = days.iter().map(|(d, l)| (d.0, secs(l) - have.get(&d.0).copied().unwrap_or(0))).collect();
                let mut fresh = plan_days(&days, cutoff, &sent, &[], &have, &mut left);
                assert!(fresh.iter().all(|t| *t <= cutoff && !sent.contains(t)), "seed {seed} pass {pass}: a beat sent twice or past the cutoff");
                if !last && rng.next(3) == 0 {
                    fresh.truncate(rng.next(fresh.len() as i64 + 1) as usize);
                }
                sent.extend(fresh);
                sent.sort_unstable();
                let kairos: HashMap<i64, f64> = pieces_at(cutoff).into_iter().map(|(d, l)| (d.0, l.iter().map(|(s, e)| e - s).sum())).collect();
                let mut hackatime: HashMap<i64, i64> = HashMap::new();
                for (s, e) in credited(&sent) {
                    let day = day_of(tz, e);
                    assert!(s >= day.0, "seed {seed} pass {pass}: credit at {e} reaches into the day before");
                    *hackatime.entry(day.0).or_default() += e - s;
                }
                for (day, secs) in &hackatime {
                    let credit = kairos.get(day).copied().unwrap_or(0.0);
                    assert!(*secs as f64 <= credit, "seed {seed} pass {pass}: {secs} on Hackatime for a day Kairos credited {credit} {kairos:?}");
                }
                if last {
                    let first = sent.first().map(|t| day_of(tz, *t).0);
                    for (day, credit) in &kairos {
                        // Under two minutes sends nothing, and a little over can still round to under.
                        if *credit < (GAP + 3) as f64 {
                            continue;
                        }
                        let short = credit - hackatime.get(day).copied().unwrap_or(0) as f64;
                        let allowed = 3.0 + if Some(*day) == first { GAP as f64 } else { 0.0 };
                        assert!(short < allowed, "seed {seed}: day {day} is {short} short of the {credit} Kairos credited it");
                    }
                    let whole: i64 = kairos.values().filter(|s| **s >= GAP as f64).map(|s| s.floor() as i64).sum();
                    let got: i64 = hackatime.values().sum();
                    assert!(got >= whole - GAP - kairos.len() as i64, "seed {seed}: {got} of {whole} went out");
                    break;
                }
            }
        }
    }

    #[test]
    fn a_choppy_day_of_fractions_loses_two_seconds_at_most() {
        let base = 1_780_272_000;
        let cutoff = base + 86_400;
        let spans: Vec<(f64, f64)> = (0..600).map(|i| (base as f64 + 100.3 + i as f64 * 130.0, base as f64 + 107.9 + i as f64 * 130.0)).collect();
        let days: Vec<_> = split(chrono_tz::UTC, &target_of(spans.iter().copied(), base, cutoff)).into_iter().collect();
        let mut left = HashMap::from([(base, 4560)]);
        let sent = plan_days(&days, cutoff, &[], &[], &HashMap::new(), &mut left);
        let got = total(&cover(&sent));
        assert!((4558..=4560).contains(&got), "{got} of 4560 went out");
    }

    #[test]
    fn rounding_hands_what_it_takes_to_the_next_block() {
        // Each block is 120.6 s: whole seconds alone would send 119 or 120 of it.
        let day: Vec<Span> = (0..3).map(|i| (1000.4 + i as f64 * 1000.0, 1121.0 + i as f64 * 1000.0)).collect();
        let got = blocks(&day, true);
        assert_eq!(got.iter().map(|(s, e)| e - s).sum::<i64>(), 361);
        assert!(got.windows(2).all(|w| w[0].1 < w[1].0), "blocks stay apart");
    }

    #[test]
    fn a_blocks_start_stays_as_its_last_piece_grows() {
        let more = |end: f64| blocks(&[(1000.3, 1040.2), (1100.0, 1100.0 + 80.0), (3000.5, end)], false);
        let first = more(3010.7);
        for end in [3030.1, 3050.9, 3100.4, 4000.0] {
            let later = more(end);
            assert_eq!(later[..first.len()].iter().map(|b| b.0).collect::<Vec<_>>(), first.iter().map(|b| b.0).collect::<Vec<_>>());
            assert!(later.iter().zip(&first).all(|(l, f)| l.1 >= f.1));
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

    #[test]
    fn backoff_waits_longer_and_warns_once_per_streak() {
        let b = Backoff::default();
        assert!(b.ready(1, 0.0));
        let mut t = 1000.0;
        let expected = [600.0, 1200.0, 2400.0, 4800.0, 9600.0, 14_400.0, 14_400.0];
        for (i, &wait) in expected.iter().enumerate() {
            let warned = b.fail(1, t);
            assert_eq!(warned, (i == 0).then_some(wait), "failure {}", i + 1);
            assert!(!b.ready(1, t + wait - 1.0), "failure {} waits {wait}s", i + 1);
            assert!(b.ready(1, t + wait), "failure {} retries at {wait}s", i + 1);
            assert!(b.ready(2, t), "other people keep their own schedule");
            t += wait;
        }
        b.clear(1);
        assert!(b.ready(1, t));
        assert_eq!(b.fail(1, t), Some(600.0));
    }
}
