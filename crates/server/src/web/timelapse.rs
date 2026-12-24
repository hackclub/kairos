//! The timelapse link programs get for a person's shared frames of one project: a page that plays them, and each
//! picture by `?pic=`. The link is signed with the server key, so it can be handed around and keeps working; frames
//! the person deletes drop out of it.

use std::collections::HashMap;

use askama::Template;
use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use deadpool_postgres::GenericClient;

use super::{render, Base, Ctx};
use crate::frames::{is_picture, SHARED};
use crate::r2::frame_key;
use crate::util::{err, urlenc, Res};
use crate::St;

const MAX_SHOWN: i64 = 2000;

fn key(secret: &str) -> [u8; 32] {
    blake3::derive_key("kairos 2026-12-17 frames timelapse link", secret.as_bytes())
}

fn mac(key: &[u8; 32], user_id: i64, project: &str) -> String {
    blake3::keyed_hash(key, format!("{user_id}\0{project}").as_bytes()).to_hex()[..32].to_string()
}

/// The link to `project`'s shared frames, None without a server key.
pub fn url(st: &St, user_id: i64, project: &str) -> Option<String> {
    let key = key(st.config.server_key.as_deref()?);
    let path: Vec<String> = project.split('/').map(urlenc).collect();
    Some(format!("{}/timelapse/{user_id}/{}/{}", st.config.public_url, mac(&key, user_id, project), path.join("/")))
}

pub struct Shown {
    pub picture: String,
    pub ts: f64,
    pub app: String,
}

const KEPT: &str = "f.user_id = $1 AND f.stored_at IS NOT NULL AND f.deleted_at IS NULL";
const COUNTS_FOR: &str = "COALESCE(a.canonical, f.moved_to, f.project)";

/// The stored, kept frames that count for `project` (through merges) after `after`, oldest first. `limit` of them, and any more
/// of the last one's time, so the next `after` skips none.
pub async fn shown(c: &impl GenericClient, user_id: i64, project: &str, after: f64, limit: i64) -> anyhow::Result<Vec<Shown>> {
    let rows = c
        .query(
            &format!("SELECT f.picture, f.ts, f.app FROM frames f {SHARED} WHERE {KEPT} AND {COUNTS_FOR} = $2 AND f.ts > $3 ORDER BY f.ts FETCH FIRST $4 ROWS WITH TIES"),
            &[&user_id, &project, &after, &limit],
        )
        .await?;
    Ok(rows.iter().map(|r| Shown { picture: r.get(0), ts: r.get(1), app: r.get(2) }).collect())
}

/// At most `most` of them, spread evenly from the first, and how many there are in all.
async fn spread(c: &impl GenericClient, user_id: i64, project: &str, most: i64) -> anyhow::Result<(Vec<Shown>, i64)> {
    let rows = c
        .query(
            &format!(
                "SELECT picture, ts, app, n FROM (
                     SELECT f.picture, f.ts, f.app, row_number() OVER (ORDER BY f.ts) - 1 i, count(*) OVER () n
                     FROM frames f {SHARED} WHERE {KEPT} AND {COUNTS_FOR} = $2) s
                 WHERE i % GREATEST(1, ceil(n::float8 / $3)::bigint) = 0 ORDER BY ts"
            ),
            &[&user_id, &project, &(most as f64)],
        )
        .await?;
    let total = rows.first().map_or(0, |r| r.get(3));
    Ok((rows.iter().map(|r| Shown { picture: r.get(0), ts: r.get(1), app: r.get(2) }).collect(), total))
}

/// How many stored, kept frames each project has.
pub async fn counts(c: &impl GenericClient, user_id: i64) -> anyhow::Result<HashMap<String, i64>> {
    let rows = c
        .query(&format!("SELECT {COUNTS_FOR}, count(*) FROM frames f {SHARED} WHERE {KEPT} AND {COUNTS_FOR} IS NOT NULL GROUP BY 1"), &[&user_id])
        .await?;
    Ok(rows.iter().map(|r| (r.get(0), r.get(1))).collect())
}

#[derive(Template)]
#[template(path = "timelapse.html")]
struct Page {
    base: Base,
    project: String,
    username: String,
    frames: Vec<Shown>,
    total: usize,
}

pub async fn page(
    State(st): State<St>,
    ctx: Ctx,
    Path((user_id, given, project)): Path<(i64, String, String)>,
    Query(q): Query<HashMap<String, String>>,
) -> Res<Response> {
    let missing = || err(StatusCode::NOT_FOUND, "no such timelapse");
    let key = st.config.server_key.as_deref().map(key).ok_or_else(missing)?;
    if !constant_eq(&mac(&key, user_id, &project), &given) {
        return Err(missing());
    }
    let c = st.pool.get().await?;
    if let Some(pic) = q.get("pic") {
        let r2 = st.r2.as_ref().ok_or_else(missing)?;
        let sql = format!("SELECT 1 FROM frames f {SHARED} WHERE {KEPT} AND {COUNTS_FOR} = $2 AND f.picture = $3 LIMIT 1");
        if !is_picture(pic) || c.query_opt(&sql, &[&user_id, &project, pic]).await?.is_none() {
            return Err(missing());
        }
        drop(c);
        let jpg = r2.get(&frame_key(user_id, pic)).await?.ok_or_else(missing)?;
        return Ok(([(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "private, max-age=3600")], jpg).into_response());
    }
    let (frames, total) = spread(&c, user_id, &project, MAX_SHOWN).await?;
    let username: String = c.query_opt("SELECT username FROM users WHERE id = $1", &[&user_id]).await?.ok_or_else(missing)?.get(0);
    let base = Base::new(&st, &ctx, &format!("{project} · Kairos Frames"));
    render(&Page { base, project, username, frames, total: usize::try_from(total).unwrap_or(0) })
}

fn constant_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_differ_per_person_project_and_key() {
        let (a, b) = (key("one secret that is long enough to use"), key("another secret that is long enough"));
        assert_ne!(mac(&a, 1, "ada/ship"), mac(&a, 2, "ada/ship"));
        assert_ne!(mac(&a, 1, "ada/ship"), mac(&a, 1, "ada/sketch"));
        assert_ne!(mac(&a, 1, "ada/ship"), mac(&b, 1, "ada/ship"));
        assert!(constant_eq(&mac(&a, 1, "x"), &mac(&a, 1, "x")) && !constant_eq("ab", "abc"));
    }
}
