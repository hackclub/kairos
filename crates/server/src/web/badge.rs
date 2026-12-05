use std::sync::LazyLock;

use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use chrono::Days;
use serde::Deserialize;

use super::{mark_rects, Ctx};
use crate::aliases;
use crate::api::stats::user_by_name;
use crate::credit::local_day;
use crate::util::{err, now, short, Res};
use crate::St;

pub const RANGES: [(&str, &str, u64, &str); 4] = [
    ("all", "All time", 0, "kairos"),
    ("month", "Last 30 days", 30, "kairos 30d"),
    ("week", "Last 7 days", 7, "kairos 7d"),
    ("today", "Today", 1, "kairos today"),
];

// Plex Mono 500 cut down to the characters a badge uses. A cut-down copy may not use the reserved name "Plex" (OFL),
// so it is renamed Kairos Badge Mono. New label text needs its letters added to the cut.
static FONT: LazyLock<String> = LazyLock::new(|| base64::engine::general_purpose::STANDARD.encode(include_bytes!("../../static/fonts/badge-mono.woff")));

#[derive(Deserialize)]
pub struct BadgeQ { project: Option<String>, range: Option<String> }

pub fn draw(label: &str, value: &str) -> String {
    let [edge, left, ink, right, val] = ["#41387a", "#1d1633", "#a39cf0", "#2a2250", "#eeeaff"];
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('\'', "&#39;");
    let (lt, vt) = (label.chars().count() as f64 * 7.8, value.chars().count() as f64 * 7.8);
    let (a, b, font, mark) = (esc(label), esc(value), FONT.as_str(), mark_rects());
    let (d, w) = (47.0 + lt, 76.0 + lt + vt);
    let (iw, lw, rx, rw, vx) = (w - 6.0, d - 3.0, d + 3.0, w - d - 6.0, d + 13.0);
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='{w:.1}' height='30' role='img' aria-label='{a}: {b}'><title>{a}: {b}</title>\
         <style>@font-face{{font-family:k;src:url(data:font/woff;base64,{font})}}text{{font:500 13px k,'IBM Plex Mono',ui-monospace,monospace}}</style>\
         <g shape-rendering='crispEdges'><rect x='3' width='{iw:.1}' height='30' fill='{edge}'/><rect y='3' width='{w:.1}' height='24' fill='{edge}'/>\
         <rect x='3' y='3' width='{lw:.1}' height='24' fill='{left}'/><rect x='{rx:.1}' y='3' width='{rw:.1}' height='24' fill='{right}'/>\
         <rect x='3' y='3' width='{lw:.1}' height='2' fill='#fff' opacity='.16'/><rect x='3' y='25' width='{lw:.1}' height='2' fill='{edge}' opacity='.3'/>\
         <rect x='{d:.1}' y='3' width='3' height='24' fill='{edge}'/><g transform='translate(10 6) scale(2)' fill='{ink}'>{mark}</g></g>\
         <text x='36' y='19.5' fill='{ink}' textLength='{lt:.1}'>{a}</text><text x='{vx:.1}' y='19.5' fill='{val}' textLength='{vt:.1}'>{b}</text></svg>"
    )
}

pub async fn svg(State(st): State<St>, ctx: Ctx, Path(username): Path<String>, Query(q): Query<BadgeQ>) -> Res<Response> {
    let not_found = || err(StatusCode::NOT_FOUND, "no such badge");
    let u = user_by_name(&st, &username).await?.ok_or_else(not_found)?;
    let own = ctx.session.as_ref().is_some_and(|s| s.user.id == u.id);
    let c = st.pool.get().await?;
    let project = match q.project.filter(|p| !p.is_empty()) {
        Some(p) => Some(aliases::canonical(&aliases::map(&c, u.id).await?, &p).to_string()),
        None => None,
    };
    let hidden: bool = match &project {
        Some(p) => c.query_opt("SELECT hidden FROM projects WHERE user_id = $1 AND id = $2", &[&u.id, p]).await?.ok_or_else(not_found)?.get(0),
        None => false,
    };
    if (hidden || !u.is_public) && !own {
        return Err(not_found());
    }
    let (_, _, days, label) = RANGES.into_iter().find(|r| Some(r.0) == q.range.as_deref()).unwrap_or(RANGES[0]);
    let from = local_day(u.tz(), now()).checked_sub_days(Days::new(days.saturating_sub(1))).filter(|_| days > 0);
    let secs: f64 = c
        .query_one(
            "SELECT COALESCE(sum(seconds), 0)::float8 FROM user_days WHERE user_id = $1 AND ($2::date IS NULL OR day >= $2) AND class <> 'agent' AND ($3::text IS NULL OR project = $3)",
            &[&u.id, &from, &project],
        )
        .await?
        .get(0);
    let cache = if u.is_public && !hidden { "public, max-age=300" } else { "private, no-store" };
    let csp = "default-src 'none'; style-src 'unsafe-inline'; font-src data:";
    let svg = draw(label, &short(secs));
    Ok(([(header::CONTENT_TYPE, "image/svg+xml"), (header::CACHE_CONTROL, cache), (header::CONTENT_SECURITY_POLICY, csp)], svg).into_response())
}
