use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use askama::Template;
use axum::extract::{Query, State};
use axum::response::Response;
use chrono::{Days, Utc};
use serde::Deserialize;
use tokio::sync::Mutex;
use tokio::time::Instant;

use super::{avatar, render, Base, Ctx};
use crate::credit::local_day;
use crate::leaderboard::{self, Entry, Kind, Period};
use crate::live::streak_label;
use crate::streak::{self, DAY_SECONDS, MAX_DAYS};
use crate::util::{short, Res};
use crate::St;

const TTL: Duration = Duration::from_secs(60);
const LIMIT: i64 = 100;
const TABS: [(Period, &str, &str, &str); 4] = [
    (Period::Today, "", "Today", r#"<rect x="4" y="0" width="1" height="1"/><rect x="1" y="1" width="1" height="1"/><rect x="7" y="1" width="1" height="1"/><rect x="3" y="2" width="3" height="1"/><rect x="2" y="3" width="5" height="3"/><rect x="0" y="4" width="1" height="1"/><rect x="8" y="4" width="1" height="1"/><rect x="3" y="6" width="3" height="1"/><rect x="1" y="7" width="1" height="1"/><rect x="7" y="7" width="1" height="1"/><rect x="4" y="8" width="1" height="1"/>"#),
    (Period::Week, "week", "Last 7 days", r#"<rect x="0" y="1" width="9" height="2"/><rect x="0" y="3" width="1" height="6"/><rect x="8" y="3" width="1" height="6"/><rect x="0" y="8" width="9" height="1"/><rect x="2" y="0" width="1" height="2"/><rect x="6" y="0" width="1" height="2"/><rect x="2" y="5" width="5" height="1"/>"#),
    (Period::Month, "month", "Last 30 days", r#"<rect x="0" y="1" width="9" height="2"/><rect x="0" y="3" width="1" height="6"/><rect x="8" y="3" width="1" height="6"/><rect x="0" y="8" width="9" height="1"/><rect x="2" y="0" width="1" height="2"/><rect x="6" y="0" width="1" height="2"/><rect x="2" y="4" width="1" height="1"/><rect x="4" y="4" width="1" height="1"/><rect x="6" y="4" width="1" height="1"/><rect x="2" y="6" width="1" height="1"/><rect x="4" y="6" width="1" height="1"/><rect x="6" y="6" width="1" height="1"/>"#),
    (Period::All, "all", "All time", r#"<rect x="1" y="2" width="2" height="1"/><rect x="6" y="2" width="2" height="1"/><rect x="0" y="3" width="1" height="3"/><rect x="3" y="3" width="1" height="1"/><rect x="5" y="3" width="1" height="1"/><rect x="8" y="3" width="1" height="3"/><rect x="4" y="4" width="1" height="1"/><rect x="3" y="5" width="1" height="1"/><rect x="5" y="5" width="1" height="1"/><rect x="1" y="6" width="2" height="1"/><rect x="6" y="6" width="2" height="1"/>"#),
];
const KINDS: [(Kind, &str, &str, &str, &str); 4] = [
    (Kind::Focus, "", "All focus", "Every kind of focus time", r#"<rect x="2" y="0" width="5" height="1"/><rect x="1" y="1" width="1" height="1"/><rect x="7" y="1" width="1" height="1"/><rect x="0" y="2" width="1" height="5"/><rect x="8" y="2" width="1" height="5"/><rect x="1" y="7" width="1" height="1"/><rect x="7" y="7" width="1" height="1"/><rect x="2" y="8" width="5" height="1"/><rect x="4" y="2" width="1" height="2"/><rect x="4" y="4" width="3" height="1"/>"#),
    (Kind::Total, "total", "Total time", "Focus time plus time your agents ran on their own", r#"<rect x="0" y="0" width="9" height="1"/><rect x="1" y="1" width="1" height="1"/><rect x="7" y="1" width="1" height="1"/><rect x="2" y="2" width="1" height="1"/><rect x="6" y="2" width="1" height="1"/><rect x="3" y="3" width="1" height="1"/><rect x="5" y="3" width="1" height="1"/><rect x="4" y="4" width="1" height="1"/><rect x="3" y="5" width="1" height="1"/><rect x="5" y="5" width="1" height="1"/><rect x="2" y="6" width="1" height="1"/><rect x="4" y="6" width="1" height="1"/><rect x="6" y="6" width="1" height="1"/><rect x="1" y="7" width="1" height="1"/><rect x="3" y="7" width="3" height="1"/><rect x="7" y="7" width="1" height="1"/><rect x="0" y="8" width="9" height="1"/>"#),
    (Kind::Ai, "ai", "With AI", "Writing prompts and reading replies", r#"<rect x="4" y="0" width="1" height="9"/><rect x="3" y="2" width="3" height="5"/><rect x="2" y="3" width="5" height="3"/><rect x="0" y="4" width="9" height="1"/>"#),
    (Kind::Hands, "hands", "Hands-on", "Editing code, the terminal and tests", r#"<rect x="0" y="1" width="9" height="1"/><rect x="0" y="7" width="9" height="1"/><rect x="0" y="2" width="1" height="5"/><rect x="8" y="2" width="1" height="5"/><rect x="2" y="3" width="1" height="1"/><rect x="4" y="3" width="1" height="1"/><rect x="6" y="3" width="1" height="1"/><rect x="2" y="5" width="5" height="1"/>"#),
];

pub struct Tab {
    href: String,
    label: &'static str,
    hint: &'static str,
    icon: &'static str,
    on: bool,
    menu: Vec<Tab>,
}

fn href(period: &str, kind: &str) -> String {
    let q: Vec<String> = [("period", period), ("kind", kind)].iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| format!("{k}={v}")).collect();
    if q.is_empty() {
        "/leaderboards".into()
    } else {
        format!("/leaderboards?{}", q.join("&"))
    }
}

pub struct Line {
    pub rank: u32,
    pub username: String,
    pub name: String,
    pub avatar: String,
    pub time: String,
    pub streak: String,
}

pub struct Boards(Vec<Vec<Line>>);

impl Boards {
    pub fn pick(&self, period: Period, kind: Kind) -> &[Line] {
        &self.0[kind as usize * Period::ALL.len() + period as usize]
    }
}

/// Kept for a minute so a crowd refreshing costs one set of queries.
#[derive(Default)]
pub struct Cache(Mutex<Option<(Instant, Arc<Boards>)>>);

impl Cache {
    pub async fn get(&self, st: &St) -> Res<Arc<Boards>> {
        let mut slot = self.0.lock().await;
        if let Some((at, boards)) = &*slot {
            if at.elapsed() < TTL {
                return Ok(boards.clone());
            }
        }
        let boards = Arc::new(compute(st).await?);
        *slot = Some((Instant::now(), boards.clone()));
        Ok(boards)
    }
}

async fn compute(st: &St) -> Res<Boards> {
    let c = st.pool.get().await?;
    let mut lists = Vec::new();
    for k in Kind::ALL {
        for p in Period::ALL {
            lists.push(leaderboard::top(&c, p, k, LIMIT).await?);
        }
    }
    let ids: Vec<i64> = lists.iter().flatten().map(|e| e.user_id).collect::<HashSet<_>>().into_iter().collect();

    let zones: HashMap<i64, chrono_tz::Tz> = c
        .query("SELECT id, timezone FROM users WHERE id = ANY($1)", &[&ids])
        .await?
        .iter()
        .map(|r| (r.get(0), r.get::<_, String>(1).parse().unwrap_or(chrono_tz::UTC)))
        .collect();
    // Two days of slack cover every timezone.
    let from = Utc::now().date_naive().checked_sub_days(Days::new(MAX_DAYS + 2)).unwrap_or(chrono::NaiveDate::MIN);
    let mut qualifying: HashMap<i64, HashSet<chrono::NaiveDate>> = HashMap::new();
    for r in c
        .query(
            "SELECT user_id, day FROM user_days WHERE user_id = ANY($1) AND day >= $2 AND class <> 'agent'
             GROUP BY user_id, day HAVING sum(seconds) >= $3",
            &[&ids, &from, &DAY_SECONDS],
        )
        .await?
    {
        qualifying.entry(r.get(0)).or_default().insert(r.get(1));
    }
    let t = crate::util::now();
    let streaks: HashMap<i64, u32> = ids
        .iter()
        .map(|id| {
            let tz = zones.get(id).copied().unwrap_or(chrono_tz::UTC);
            (*id, qualifying.get(id).map_or(0, |days| streak::count(days, local_day(tz, t))))
        })
        .collect();

    let lines = |list: Vec<Entry>| -> Vec<Line> {
        list.into_iter()
            .map(|e| Line {
                rank: e.rank,
                name: e.display_name.clone().unwrap_or_else(|| e.username.clone()),
                avatar: avatar(&e.username),
                time: short(e.seconds),
                streak: streak_label(streaks.get(&e.user_id).copied().unwrap_or(0)),
                username: e.username,
            })
            .collect()
    };
    Ok(Boards(lists.into_iter().map(lines).collect()))
}

#[derive(Deserialize)]
pub struct PeriodQ {
    period: Option<String>,
    kind: Option<String>,
}

#[derive(Template)]
#[template(path = "leaderboards.html")]
struct Page {
    base: Base,
    navs: [(&'static str, Vec<Tab>); 2],
    period: Period,
    kind: Kind,
    boards: Arc<Boards>,
}

pub async fn page(State(st): State<St>, ctx: Ctx, Query(q): Query<PeriodQ>) -> Res<Response> {
    let period = q.period.as_deref().and_then(Period::parse).unwrap_or(Period::Today);
    let kind = q.kind.as_deref().and_then(Kind::parse).unwrap_or(Kind::Focus);
    let pk = TABS.iter().find(|t| t.0 == period).map_or("", |t| t.1);
    let kk = KINDS.iter().find(|t| t.0 == kind).map_or("", |t| t.1);
    let tabs = TABS.iter().map(|&(p, key, label, icon)| Tab { href: href(key, kk), label, hint: "", icon, on: p == period, menu: vec![] }).collect();
    let mut kinds: Vec<Tab> = KINDS.iter().map(|&(k, key, label, hint, icon)| Tab { href: href(pk, key), label, hint, icon, on: k == kind, menu: vec![] }).collect();
    let menu: Vec<Tab> = kinds.drain(..2).collect();
    let shown = menu.iter().find(|t| t.on).unwrap_or(&menu[0]);
    let (label, hint, icon, on) = (shown.label, shown.hint, shown.icon, shown.on);
    kinds.insert(0, Tab { href: String::new(), label, hint, icon, on, menu });
    let boards = st.boards.get(&st).await?;
    let base = Base::new(&st, &ctx, "Leaderboards · Kairos").share(
        "Who put in the most focus time on Kairos today, over the last 7 and 30 days, and of all time, from people with public profiles.",
        "/leaderboards",
        "website",
    );
    render(&Page { base, navs: [("Period", tabs), ("Time type", kinds)], period, kind, boards })
}
