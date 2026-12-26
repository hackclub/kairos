use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::Infallible;

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::NaiveDate;
use kairos_core::credit::HEARTBEAT_LAG_SECS;
use kairos_core::{total_secs, union, Interval};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_postgres::Row;

use crate::{accounts, aliases};
use crate::auth::{User, USER_COLUMNS};
use crate::credit::{self, day_start, MAX_SPAN, RULE};
use crate::limits::{self, Bucket};
use crate::util::{bearer, err, now, Res};
use crate::St;

const HEARTBEAT_SPAN: f64 = 120.0;

#[derive(Deserialize, Default)]
pub struct RangeQ {
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub filter_by_project: Option<String>,
    pub project: Option<String>,
}

pub struct Span {
    pub start: f64,
    pub end: f64,
    pub project: Option<String>,
    pub class: String,
    pub device_id: i64,
}

pub async fn user_by_name(st: &St, username: &str) -> Res<Option<User>> {
    let c = st.pool.get().await?;
    let r = c
        .query_opt(&format!("SELECT {USER_COLUMNS} FROM users u WHERE u.username = $1"), &[&username.to_lowercase()])
        .await?;
    Ok(r.as_ref().map(User::from_row))
}

async fn visible(st: &St, h: &HeaderMap, ext: &axum::http::Extensions, username: &str) -> Res<(User, bool)> {
    let ip = limits::client_ip(ext, h, &st.config.trusted_proxies);
    limits::check(st, Bucket::Api, &limits::ip_key(ip))?;
    let u = user_by_name(st, username).await?.ok_or_else(|| err(StatusCode::NOT_FOUND, "no such user"))?;
    let owner = match bearer(h) {
        Some(key) => accounts::editor_key_user(st, &key).await? == Some(u.id),
        None => false,
    };
    if u.is_public || owner {
        return Ok((u, owner));
    }
    Err(err(StatusCode::NOT_FOUND, "no such user"))
}

pub async fn hidden_projects(st: &St, user_id: i64) -> Res<HashSet<String>> {
    let c = st.pool.get().await?;
    // A name only an editor plugin sent has no row to hide, so it goes by the setting that hides every project.
    let rows = c
        .query(
            "SELECT id FROM projects WHERE user_id = $1 AND hidden
             UNION SELECT h.project FROM heartbeats h JOIN users u ON u.id = h.user_id
             WHERE h.user_id = $1 AND u.hide_projects AND h.project IS NOT NULL
                AND NOT EXISTS (SELECT 1 FROM projects p WHERE p.user_id = $1 AND p.id = h.project)",
            &[&user_id],
        )
        .await?;
    Ok(rows.iter().map(|r| r.get(0)).collect())
}

pub fn range(q: &RangeQ, u: &User) -> (f64, f64) {
    let tz = u.tz();
    let parse = |d: &str| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok();
    let start = q.start_date.as_deref().and_then(parse).map_or(0.0, |d| day_start(tz, d));
    let end = q
        .end_date
        .as_deref()
        .and_then(parse)
        .and_then(|d| d.succ_opt())
        .map_or(now() + 86400.0, |d| day_start(tz, d));
    (start, end)
}

pub struct SpanGroup {
    pub device_id: i64,
    pub project: Option<String>,
    pub class: String,
    pub starts: Vec<f64>,
    pub ends: Vec<f64>,
}

pub struct CarvedGroups {
    pub groups: Vec<SpanGroup>,
    /// Pairwise-disjoint intervals `(start, end, group_idx)` sorted by `start`.
    pub spans: Vec<(f64, f64, usize)>,
}

impl CarvedGroups {
    pub fn into_spans(self) -> Vec<Span> {
        self.spans
            .into_iter()
            .map(|(start, end, g)| {
                let grp = &self.groups[g];
                Span { start, end, project: grp.project.clone(), class: grp.class.clone(), device_id: grp.device_id }
            })
            .collect()
    }

    pub fn merged_intervals(&self, keep: &[bool]) -> Vec<Interval> {
        let mut out: Vec<Interval> = Vec::new();
        for &(s, e, g) in &self.spans {
            if !keep[g] || e <= s {
                continue;
            }
            match out.last_mut() {
                Some(last) if s <= last.1 => last.1 = last.1.max(e),
                _ => out.push((s, e)),
            }
        }
        out
    }

    pub fn group_seconds(&self, keep: &[bool]) -> Vec<f64> {
        let mut secs = vec![0.0f64; self.groups.len()];
        for &(s, e, g) in &self.spans {
            if keep[g] && e > s {
                secs[g] += e - s;
            }
        }
        secs
    }
}

pub struct TotalGroup {
    pub project: Option<String>,
    pub class: String,
    pub seconds: f64,
    pub first: f64,
    pub last: f64,
}

/// Fast aggregate path when all spans in `[start, end)` are pairwise disjoint (checked via `lag(end_ts)`).
/// Returns `Ok(None)` if any two spans overlap, so the caller falls back to `load_carved_groups`.
pub async fn load_carved_totals(st: &St, user_id: i64, start: f64, end: f64) -> Res<Option<Vec<TotalGroup>>> {
    let c = st.pool.get().await?;
    let (aliases, rows) = tokio::try_join!(
        async { aliases::map(&c, user_id).await },
        async {
            c.query(
                "SELECT project, class,
                        sum(e - s)::float8,
                        min(s)::float8,
                        max(e)::float8,
                        bool_and(prev_end IS NULL OR start_ts >= prev_end)
                 FROM (
                     SELECT project, class, start_ts,
                            greatest(start_ts, $2)::float8 AS s,
                            least(end_ts, $3)::float8 AS e,
                            lag(end_ts) OVER (ORDER BY start_ts) AS prev_end
                     FROM spans
                     WHERE user_id = $1 AND start_ts >= $4 AND start_ts < $3 AND end_ts > $2 AND end_ts > start_ts
                 ) t
                 WHERE e > s
                 GROUP BY project, class",
                &[&user_id, &start, &end, &(start - MAX_SPAN)],
            )
            .await
            .map_err(anyhow::Error::from)
        }
    )?;
    if rows.iter().any(|r| !r.get::<_, bool>(5)) {
        return Ok(None);
    }
    let mut merged: BTreeMap<(Option<String>, String), (f64, f64, f64)> = BTreeMap::new();
    for r in &rows {
        let project: Option<String> = r.get(0);
        let project = project.map(|p| aliases.get(&p).cloned().unwrap_or(p));
        let class: String = r.get(1);
        let secs: f64 = r.get(2);
        let first: f64 = r.get(3);
        let last: f64 = r.get(4);
        merged
            .entry((project, class))
            .and_modify(|v| {
                v.0 += secs;
                v.1 = v.1.min(first);
                v.2 = v.2.max(last);
            })
            .or_insert((secs, first, last));
    }
    Ok(Some(
        merged
            .into_iter()
            .map(|((project, class), (seconds, first, last))| TotalGroup { project, class, seconds, first, last })
            .collect(),
    ))
}

pub async fn load_span_groups(st: &St, user_id: i64, start: f64, end: f64) -> Res<Vec<SpanGroup>> {
    let c = st.pool.get().await?;
    let (aliases, rows) = tokio::try_join!(
        async { aliases::map(&c, user_id).await },
        async {
            c.query(
                "SELECT device_id, project, class, array_agg(start_ts), array_agg(end_ts) FROM spans
                 WHERE user_id = $1 AND start_ts >= $2 AND start_ts < $3 AND end_ts > $4
                 GROUP BY device_id, project, class",
                &[&user_id, &(start - MAX_SPAN), &end, &start],
            )
            .await
            .map_err(anyhow::Error::from)
        }
    )?;
    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        let device_id: i64 = r.get(0);
        let project: Option<String> = r.get(1);
        let project = project.map(|p| aliases.get(&p).cloned().unwrap_or(p));
        let class: String = r.get(2);
        let mut starts: Vec<f64> = r.get(3);
        let mut ends: Vec<f64> = r.get(4);
        let mut write = 0usize;
        for i in 0..starts.len().min(ends.len()) {
            let s = starts[i].max(start);
            let e = ends[i].min(end);
            if e > s {
                starts[write] = s;
                ends[write] = e;
                write += 1;
            }
        }
        starts.truncate(write);
        ends.truncate(write);
        if !starts.is_empty() {
            out.push(SpanGroup { device_id, project, class, starts, ends });
        }
    }
    Ok(out)
}

pub fn carve_groups(mut groups: Vec<SpanGroup>) -> CarvedGroups {
    let total: usize = groups.iter().map(|g| g.starts.len()).sum();
    let mut items: Vec<(f64, f64, usize)> = Vec::with_capacity(total);
    for (idx, g) in groups.iter_mut().enumerate() {
        let starts = std::mem::take(&mut g.starts);
        let ends = std::mem::take(&mut g.ends);
        for (s, e) in starts.into_iter().zip(ends) {
            if e > s {
                items.push((s, e, idx));
            }
        }
    }
    let spans = credit::carve_indexed(
        items,
        |g| credit::credit_rank_str(&groups[g].class),
        |g| groups[g].device_id,
        |g| groups[g].project.as_deref(),
    );
    CarvedGroups { groups, spans }
}

pub async fn load_carved_groups(st: &St, user_id: i64, start: f64, end: f64) -> Res<CarvedGroups> {
    let mut phases = crate::util::Phases::new();
    let groups = load_span_groups(st, user_id, start, end).await?;
    phases.mark("read_spans");
    let read: usize = groups.iter().map(|g| g.starts.len()).sum();
    let out = if read > 4096 {
        tokio::task::spawn_blocking(move || carve_groups(groups)).await.map_err(anyhow::Error::from)?
    } else {
        carve_groups(groups)
    };
    phases.mark("carve");
    if let Some(ms) = phases.slow() {
        tracing::warn!(user_id, spans = read, carved = out.spans.len(), ms = %format!("{ms:.1}"), steps = %phases, "slow carved read");
    }
    Ok(out)
}

pub async fn load_spans(st: &St, user_id: i64, start: f64, end: f64) -> Res<Vec<Span>> {
    let groups = load_span_groups(st, user_id, start, end).await?;
    let total: usize = groups.iter().map(|g| g.starts.len()).sum();
    let mut items: Vec<(f64, f64, usize)> = Vec::with_capacity(total);
    for (idx, g) in groups.iter().enumerate() {
        for (&s, &e) in g.starts.iter().zip(&g.ends) {
            items.push((s, e, idx));
        }
    }
    items.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    Ok(items
        .into_iter()
        .map(|(start, end, idx)| {
            let g = &groups[idx];
            Span { start, end, project: g.project.clone(), class: g.class.clone(), device_id: g.device_id }
        })
        .collect())
}

/// Carves already-loaded spans so each second goes to one project across all of the user's devices.
pub fn carve_spans(spans: Vec<Span>) -> Vec<Span> {
    let pieces: Vec<(i64, credit::Piece)> = spans
        .into_iter()
        .filter(|s| s.end > s.start)
        .map(|s| (s.device_id, credit::Piece { start: s.start, end: s.end, project: s.project, class: s.class }))
        .collect();
    credit::carve(pieces, credit::credit_rank)
        .into_iter()
        .map(|(device_id, p)| Span { start: p.start, end: p.end, project: p.project, class: p.class, device_id })
        .collect()
}

/// Each second goes to one project across all of the user's devices, as `user_days` has it.
pub async fn load_carved(st: &St, user_id: i64, start: f64, end: f64) -> Res<Vec<Span>> {
    Ok(load_carved_groups(st, user_id, start, end).await?.into_spans())
}

pub struct Piece {
    pub span: Span,
    pub rule: String,
}

pub struct AgentRun {
    pub start: f64,
    pub end: f64,
    pub project: Option<String>,
    pub device_id: i64,
}

pub async fn load_pieces(st: &St, user_id: i64, start: f64, end: f64) -> Res<Vec<Piece>> {
    let c = st.pool.get().await?;
    let (aliases, rows) = tokio::try_join!(
        async { aliases::map(&c, user_id).await },
        async {
            c.query(
                "SELECT device_id, start_ts, end_ts, project, class, rule FROM spans
                 WHERE user_id = $1 AND start_ts >= $2 AND start_ts < $3 AND end_ts > $4
                 ORDER BY device_id, start_ts, end_ts",
                &[&user_id, &(start - MAX_SPAN), &end, &start],
            )
            .await
            .map_err(anyhow::Error::from)
        }
    )?;
    // Uploads re-credit from the settle point, so a long session is stored as many spans that touch end to start.
    // Joining exactly touching pieces of one device, class, project and rule leaves every union and total unchanged.
    let mut joined: Vec<Piece> = Vec::with_capacity(rows.len());
    for r in &rows {
        let device_id: i64 = r.get(0);
        let s: f64 = r.get(1);
        let e: f64 = r.get(2);
        let raw_project: Option<String> = r.get(3);
        let project = raw_project.map(|p| aliases.get(&p).cloned().unwrap_or(p));
        let class: String = r.get(4);
        let rule: String = r.get(5);
        match joined.last_mut() {
            Some(last)
                if last.span.device_id == device_id
                    && last.span.end == s
                    && last.span.class == class
                    && last.rule == rule
                    && last.span.project == project =>
            {
                last.span.end = last.span.end.max(e);
            }
            _ => joined.push(Piece { span: Span { start: s, end: e, project, class, device_id }, rule }),
        }
    }
    for p in &mut joined {
        p.span.start = p.span.start.max(start);
        p.span.end = p.span.end.min(end);
    }
    joined.retain(|p| p.span.end > p.span.start);
    joined.sort_by(|a, b| a.span.start.total_cmp(&b.span.start));
    Ok(joined)
}

pub async fn load_agent_runs(st: &St, user_id: i64, start: f64, end: f64) -> Res<Vec<AgentRun>> {
    let c = st.pool.get().await?;
    let (aliases, rows) = tokio::try_join!(
        async { aliases::map(&c, user_id).await },
        async {
            c.query(
                "SELECT device_id, start_ts, end_ts, project FROM agent_spans
                 WHERE user_id = $1 AND start_ts >= $2 AND start_ts < $3 AND end_ts > $4
                 ORDER BY device_id, start_ts, end_ts",
                &[&user_id, &(start - MAX_SPAN), &end, &start],
            )
            .await
            .map_err(anyhow::Error::from)
        }
    )?;
    let mut joined: Vec<AgentRun> = Vec::with_capacity(rows.len());
    for r in &rows {
        let device_id: i64 = r.get(0);
        let s: f64 = r.get(1);
        let e: f64 = r.get(2);
        let raw_project: Option<String> = r.get(3);
        let project = raw_project.map(|p| aliases.get(&p).cloned().unwrap_or(p));
        match joined.last_mut() {
            Some(last) if last.device_id == device_id && last.end == s && last.project == project => {
                last.end = last.end.max(e);
            }
            _ => joined.push(AgentRun { start: s, end: e, project, device_id }),
        }
    }
    for a in &mut joined {
        a.start = a.start.max(start);
        a.end = a.end.min(end);
    }
    joined.retain(|a| a.end > a.start);
    joined.sort_by(|a, b| a.start.total_cmp(&b.start));
    Ok(joined)
}

fn overlap(a: &[Interval], s: f64, e: f64) -> f64 {
    let i = a.partition_point(|x| x.1 <= s);
    a[i..].iter().take_while(|x| x.0 < e).map(|x| x.1.min(e) - x.0.max(s)).filter(|d| *d > 0.0).sum()
}

/// Editor heartbeats never add time: they label credited time with a language.
pub async fn languages(st: &St, user_id: i64, credited: &[Interval], start: f64, end: f64) -> Res<Vec<(String, f64)>> {
    let c = st.pool.get().await?;
    let hb = c
        .query(
            "SELECT time, language FROM heartbeats WHERE user_id = $1 AND time >= $2 AND time < $3 AND language IS NOT NULL ORDER BY time",
            &[&user_id, &(start - HEARTBEAT_SPAN), &end],
        )
        .await?;
    Ok(labelled(&hb, credited))
}

/// Credited time on each of the project's files, by the editor heartbeats that name them. One in another project ends a file's time.
pub async fn files(st: &St, user_id: i64, project: &str, credited: &[Interval], start: f64, end: f64) -> Res<Vec<(String, f64)>> {
    let c = st.pool.get().await?;
    // No upper bound on ts: heartbeats the editor queued offline arrive long after `at`.
    let hb = c
        .query(
            "SELECT at, path FROM (
                 SELECT CASE WHEN jsonb_typeof(e.body->'at') = 'number' THEN (e.body->>'at')::float8 END AS at,
                        CASE WHEN COALESCE(a.canonical, e.project) = $2 THEN NULLIF(e.body->>'path', '') END AS path
                 FROM events e JOIN devices d ON d.id = e.device_id
                 LEFT JOIN project_aliases a ON a.user_id = d.user_id AND a.alias = e.project
                 WHERE d.user_id = $1 AND e.kind = 'heartbeat' AND e.ts >= $3) h
             WHERE at >= $4 AND at < $5 ORDER BY at",
            &[&user_id, &project, &(start - HEARTBEAT_SPAN - HEARTBEAT_LAG_SECS), &(start - HEARTBEAT_SPAN), &end],
        )
        .await?;
    Ok(labelled(&hb, credited))
}

/// `hb` is (time, label) in order. Each label gets the credited time up to the next heartbeat, at most HEARTBEAT_SPAN.
fn labelled(hb: &[Row], credited: &[Interval]) -> Vec<(String, f64)> {
    let mut labels: HashMap<String, f64> = HashMap::new();
    for (i, r) in hb.iter().enumerate() {
        let Some(label) = r.get::<_, Option<String>>(1) else { continue };
        let t: f64 = r.get(0);
        let next = hb.get(i + 1).map_or(t + HEARTBEAT_SPAN, |n| n.get::<_, f64>(0));
        let secs = overlap(credited, t, next.min(t + HEARTBEAT_SPAN));
        if secs > 0.0 {
            *labels.entry(label).or_default() += secs;
        }
    }
    let mut out: Vec<(String, f64)> = labels.into_iter().collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1));
    out
}

pub struct Summary {
    pub total: f64,
    pub projects: Vec<(String, f64)>,
    pub classes: Vec<(String, f64)>,
    pub languages: Vec<(String, f64)>,
}

pub fn by<K: Ord + Clone>(spans: &[&Span], key: impl Fn(&Span) -> K) -> Vec<(K, f64)> {
    let mut groups: BTreeMap<K, Vec<Interval>> = BTreeMap::new();
    for s in spans {
        groups.entry(key(s)).or_default().push((s.start, s.end));
    }
    let mut out: Vec<(K, f64)> = groups
        .into_iter()
        .map(|(k, iv)| {
            let secs = if iv.windows(2).all(|w| w[0].1 <= w[1].0) {
                iv.iter().map(|&(s, e)| (e - s).max(0.0)).sum()
            } else {
                total_secs(&union(iv))
            };
            (k, secs)
        })
        .collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1));
    out
}

/// Project time only (Other is left out, as programs count it), hidden projects removed for
/// anyone but the owner.
pub async fn summarize(st: &St, u: &User, start: f64, end: f64, filter: &[String], hidden: &HashSet<String>) -> Res<Summary> {
    let carved = load_carved_groups(st, u.id, start, end).await?;
    let keep: Vec<bool> = carved
        .groups
        .iter()
        .map(|g| {
            g.project.as_ref().is_some_and(|p| !hidden.contains(p) && (filter.is_empty() || filter.contains(p)))
        })
        .collect();
    let credited = carved.merged_intervals(&keep);
    let secs = carved.group_seconds(&keep);
    let mut proj_map: BTreeMap<String, f64> = BTreeMap::new();
    let mut cls_map: BTreeMap<String, f64> = BTreeMap::new();
    for (g, &s) in carved.groups.iter().zip(&secs) {
        if s > 0.0 {
            *proj_map.entry(g.project.clone().unwrap_or_default()).or_default() += s;
            *cls_map.entry(g.class.clone()).or_default() += s;
        }
    }
    let mut projects: Vec<(String, f64)> = proj_map.into_iter().collect();
    projects.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mut classes: Vec<(String, f64)> = cls_map.into_iter().collect();
    classes.sort_by(|a, b| b.1.total_cmp(&a.1));
    Ok(Summary {
        total: total_secs(&credited),
        projects,
        classes,
        languages: languages(st, u.id, &credited, start, end).await?,
    })
}

pub async fn spans(
    State(st): State<St>,
    h: HeaderMap,
    ext: axum::http::Extensions,
    Path(username): Path<String>,
    Query(q): Query<RangeQ>,
) -> Res<Response> {
    let (u, owner) = visible(&st, &h, &ext, &username).await?;
    if !owner {
        return Err(err(StatusCode::FORBIDDEN, "spans are only shown to their owner for now"));
    }
    let (start, end) = range(&q, &u);
    let project = match q.project.as_deref() {
        Some(p) => Some(aliases::canonical(&aliases::map(&st.pool.get().await?, u.id).await?, p).to_string()),
        None => None,
    };
    let (groups, count_rows) = tokio::try_join!(
        load_span_groups(&st, u.id, start, end),
        async {
            let c = st.pool.get().await?;
            let rows = if let Some(proj) = project.as_deref() {
                c.query(
                    "SELECT e.kind, COUNT(*) FROM events e JOIN devices d ON d.id = e.device_id
                     LEFT JOIN project_aliases a ON a.user_id = d.user_id AND a.alias = e.project
                     WHERE d.user_id = $1 AND e.ts >= $2 AND e.ts < $3 AND COALESCE(a.canonical, e.project) = $4 GROUP BY e.kind",
                    &[&u.id, &start, &end, &proj],
                )
                .await?
            } else {
                c.query(
                    "SELECT e.kind, COUNT(*) FROM events e JOIN devices d ON d.id = e.device_id
                     WHERE d.user_id = $1 AND e.ts >= $2 AND e.ts < $3 GROUP BY e.kind",
                    &[&u.id, &start, &end],
                )
                .await?
            };
            Ok(rows)
        }
    )?;
    let counts: serde_json::Map<String, Value> = count_rows.iter().map(|r| (r.get::<_, String>(0), json!(r.get::<_, i64>(1)))).collect();
    let counts_json = serde_json::to_string(&counts)?;
    let rule_json = serde_json::to_string(RULE.name())?;
    let (tx, rx) = mpsc::channel::<Bytes>(8);
    tokio::spawn(async move {
        use std::fmt::Write as _;
        let mut suffixes: Vec<String> = Vec::with_capacity(groups.len());
        let mut items: Vec<(f64, f64, usize)> = Vec::new();
        for g in groups {
            if project.is_some() && g.project != project {
                continue;
            }
            let idx = suffixes.len();
            let proj_json = serde_json::to_string(&g.project).unwrap_or_else(|_| "null".into());
            let cls_json = serde_json::to_string(&g.class).unwrap_or_else(|_| "\"\"".into());
            suffixes.push(format!(",\"project\":{proj_json},\"class\":{cls_json},\"device_id\":{}}}", g.device_id));
            items.reserve(g.starts.len());
            for (s, e) in g.starts.into_iter().zip(g.ends) {
                items.push((s, e, idx));
            }
        }
        items.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        const CHUNK: usize = 64 * 1024;
        let mut buf = String::with_capacity(CHUNK + 1024);
        let _ = write!(&mut buf, "{{\"rule\":{rule_json},\"spans\":[");
        let mut first = true;
        for (s, e, idx) in items {
            if !first {
                buf.push(',');
            }
            first = false;
            let _ = write!(&mut buf, "{{\"start\":{s},\"end\":{e}");
            buf.push_str(&suffixes[idx]);
            if buf.len() >= CHUNK {
                let chunk = Bytes::from(std::mem::replace(&mut buf, String::with_capacity(CHUNK + 1024)));
                if tx.send(chunk).await.is_err() {
                    return;
                }
            }
        }
        let _ = write!(&mut buf, "],\"event_counts\":{counts_json}}}");
        let _ = tx.send(Bytes::from(buf)).await;
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|b| (Ok::<Bytes, Infallible>(b), rx)) });
    Ok(([(header::CONTENT_TYPE, "application/json")], Body::from_stream(stream)).into_response())
}
