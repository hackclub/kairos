//! Frames, experimental and opt-in. Devices keep small pictures of making apps' windows on the computer and send only
//! each picture's hash, how much the window changed and where the pointer went, as `frame` events. Pictures of the
//! projects a person shares are copied to storage so programs they join can see them.

use anyhow::Result;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use deadpool_postgres::GenericClient;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::device;
use crate::flags::{self, Flag};
use crate::limits::{self, Bucket};
use crate::r2::frame_key;
use crate::util::{err, now, Res};
use crate::St;

pub const MAX_APPS: usize = 50;
const MAX_APP_LEN: usize = 100;
pub const MAX_SHARE: usize = 50;
pub const MAX_PICTURE: usize = 2 * 1024 * 1024;
/// Devices keep pictures 30 days by their own calendar, so nothing older is asked for.
const WANT_SECS: f64 = 32.0 * 86_400.0;
const WANT_MAX: i64 = 100;

/// The project a frame counts for, through merges: the one the person put it in, else the one it was taken in. Needs
/// `frames f` and `users u`.
pub const SHARED: &str = "LEFT JOIN project_aliases a ON a.user_id = f.user_id AND a.alias = COALESCE(f.moved_to, f.project)";
const IS_SHARED: &str = "COALESCE(COALESCE(a.canonical, f.moved_to, f.project) = ANY(u.frame_share) AND u.frames_on, FALSE)";

pub struct Settings {
    pub on: bool,
    pub apps: Vec<String>,
    pub share: Vec<String>,
    /// Projects with frames, newest first, and how many each has.
    pub projects: Vec<(String, i64)>,
}

pub async fn settings(c: &impl GenericClient, user_id: i64) -> Result<Settings> {
    let r = c.query_one("SELECT frames_on, frame_apps, frame_share FROM users WHERE id = $1", &[&user_id]).await?;
    let mut projects = c
        .query(
            &format!(
                "SELECT COALESCE(a.canonical, f.moved_to, f.project) p, count(*) FROM frames f {SHARED}
                 WHERE f.user_id = $1 AND f.deleted_at IS NULL AND COALESCE(f.moved_to, f.project) IS NOT NULL
                 GROUP BY 1 ORDER BY max(f.ts) DESC LIMIT 50"
            ),
            &[&user_id],
        )
        .await?
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect::<Vec<(String, i64)>>();
    let share: Vec<String> = r.get(2);
    let unseen: Vec<(String, i64)> = share.iter().filter(|s| !projects.iter().any(|(p, _)| p == *s)).map(|s| (s.clone(), 0)).collect();
    projects.extend(unseen);
    Ok(Settings { on: r.get(0), apps: r.get(1), share, projects })
}

pub fn is_picture(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Program names the way devices match them: lowercase, no `.exe`, spaces as dashes. Anything else is dropped.
pub fn clean_apps(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.split(['\n', ',']) {
        let lower = line.trim().to_lowercase().replace(' ', "-");
        let name = lower.strip_suffix(".exe").unwrap_or(&lower).to_string();
        let fine = !name.is_empty() && name.len() <= MAX_APP_LEN && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b));
        if fine && !out.contains(&name) && out.len() < MAX_APPS {
            out.push(name);
        }
    }
    out
}

/// Whether the person's devices should keep frames, the apps they added, the projects they share and which of this
/// device's pictures storage still wants. Off for everyone the flag leaves out.
pub async fn state(State(st): State<St>, h: HeaderMap) -> Res<Json<Value>> {
    let dev = device::auth(&st, &h).await?;
    let audience = flags::audience(&st.pool, Flag::Frames).await?;
    let c = st.pool.get().await?;
    let r = c.query_one("SELECT frames_on, frame_apps, role, frame_share FROM users WHERE id = $1", &[&dev.user_id]).await?;
    let allowed = audience.allows_role(r.get(2));
    let (on, apps, mut share): (bool, Vec<String>, Vec<String>) = (r.get(0), r.get(1), r.get(3));
    if !(allowed && on) {
        return Ok(Json(json!({ "on": false })));
    }
    let want: Vec<String> = if st.r2.is_some() && !share.is_empty() {
        c.query(
            &format!(
                "SELECT f.picture FROM frames f JOIN users u ON u.id = f.user_id {SHARED}
                 WHERE f.device_id = $1 AND f.ts > $2 AND f.deleted_at IS NULL AND f.gone_at IS NULL AND f.stored_at IS NULL
                    AND {IS_SHARED}
                 ORDER BY f.ts DESC LIMIT {WANT_MAX}"
            ),
            &[&dev.id, &(now() - WANT_SECS)],
        )
        .await?
        .iter()
        .map(|r| r.get(0))
        .collect()
    } else {
        Vec::new()
    };
    // Devices know a merged project by its old names.
    for r in c.query("SELECT alias FROM project_aliases WHERE user_id = $1 AND canonical = ANY($2) ORDER BY alias", &[&dev.user_id, &share]).await? {
        share.push(r.get(0));
    }
    Ok(Json(json!({ "on": true, "apps": apps, "share": share, "want": want })))
}

/// A picture of a shared project, from the device that kept it. Its name is its blake3, so it can't be swapped.
pub async fn store(State(st): State<St>, h: HeaderMap, Path(picture): Path<String>, body: Bytes) -> Res<StatusCode> {
    let dev = device::auth(&st, &h).await?;
    limits::check(&st, Bucket::Frames, &dev.token_hash)?;
    let Some(r2) = &st.r2 else {
        return Err(err(StatusCode::SERVICE_UNAVAILABLE, "this server doesn't store frames"));
    };
    if !is_picture(&picture) {
        return Err(err(StatusCode::BAD_REQUEST, "not a picture name"));
    }
    let audience = flags::audience(&st.pool, Flag::Frames).await?;
    let c = st.pool.get().await?;
    let r = c
        .query_opt(
            &format!(
                "SELECT f.deleted_at IS NOT NULL, f.stored_at IS NOT NULL, {IS_SHARED}, u.role FROM frames f
                 JOIN users u ON u.id = f.user_id {SHARED}
                 WHERE f.user_id = $1 AND f.picture = $2 AND f.device_id = $3"
            ),
            &[&dev.user_id, &picture, &dev.id],
        )
        .await?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "no frame with that picture from this device yet"))?;
    let (deleted, stored, shared): (bool, bool, bool) = (r.get(0), r.get(1), r.get(2));
    if deleted {
        return Err(err(StatusCode::CONFLICT, "that frame was deleted"));
    }
    if !shared || !audience.allows_role(r.get(3)) {
        return Err(err(StatusCode::FORBIDDEN, "that frame's project isn't shared"));
    }
    if stored {
        return Ok(StatusCode::OK);
    }
    if blake3::hash(&body).to_hex().as_str() != picture || !body.starts_with(&[0xff, 0xd8, 0xff]) {
        return Err(err(StatusCode::UNPROCESSABLE_ENTITY, "that isn't the picture"));
    }
    // Storage can take long, and there are few connections.
    drop(c);
    let size = body.len() as i32;
    if let Err(e) = r2.put(&frame_key(dev.user_id, &picture), body.to_vec(), "image/jpeg").await {
        tracing::warn!(error = format!("{e:#}"), "storing a frame failed");
        return Err(err(StatusCode::BAD_GATEWAY, "storage didn't take the picture, try again later"));
    }
    let kept = st
        .pool
        .get()
        .await?
        .execute("UPDATE frames SET stored_at = now(), size = $3 WHERE user_id = $1 AND picture = $2", &[&dev.user_id, &picture, &size])
        .await?;
    // The device went while the picture was on its way, and with it the row the cleanup would have found.
    if kept == 0 {
        r2.delete(&frame_key(dev.user_id, &picture)).await.ok();
        return Err(err(StatusCode::NOT_FOUND, "that frame is gone"));
    }
    Ok(StatusCode::CREATED)
}

#[derive(Deserialize)]
pub struct Gone {
    pictures: Vec<String>,
}

/// Pictures storage wanted that the device doesn't have anymore, so it stops asking.
pub async fn gone(State(st): State<St>, h: HeaderMap, Json(g): Json<Gone>) -> Res<StatusCode> {
    let dev = device::auth(&st, &h).await?;
    limits::check(&st, Bucket::Frames, &dev.token_hash)?;
    let pictures: Vec<String> = g.pictures.into_iter().filter(|p| is_picture(p)).take(WANT_MAX as usize).collect();
    let c = st.pool.get().await?;
    c.execute(
        "UPDATE frames SET gone_at = now() WHERE user_id = $1 AND device_id = $2 AND picture = ANY($3) AND gone_at IS NULL",
        &[&dev.user_id, &dev.id, &pictures],
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Removes the copies of frames deleted on the device, and of rows that went with their device or account. Copies stay
/// when the person stops sharing or turns frames off.
pub async fn cleanup(st: &St) -> Result<usize> {
    let Some(r2) = &st.r2 else { return Ok(0) };
    let c = st.pool.get().await?;
    let stale = c
        .query(
            "SELECT user_id, picture FROM frames WHERE stored_at IS NOT NULL AND deleted_at IS NOT NULL LIMIT 500",
            &[],
        )
        .await?;
    let mut n = 0;
    for r in &stale {
        let (user_id, picture): (i64, String) = (r.get(0), r.get(1));
        r2.delete(&frame_key(user_id, &picture)).await?;
        c.execute("UPDATE frames SET stored_at = NULL, size = NULL WHERE user_id = $1 AND picture = $2", &[&user_id, &picture]).await?;
        n += 1;
    }
    for r in c.query("SELECT key FROM frame_trash ORDER BY at LIMIT 500", &[]).await? {
        let key: String = r.get(0);
        r2.delete(&key).await?;
        c.execute("DELETE FROM frame_trash WHERE key = $1", &[&key]).await?;
        n += 1;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apps_are_cleaned_like_devices_match_them() {
        assert_eq!(clean_apps(" SolveSpace.exe \nClip Studio, krita\nkrita\n\nbad/name\n"), vec!["solvespace", "clip-studio", "krita"]);
        let many: String = (0..80).map(|i| format!("app{i}\n")).collect();
        assert_eq!(clean_apps(&many).len(), MAX_APPS);
        assert!(clean_apps(&"a".repeat(MAX_APP_LEN + 1)).is_empty());
    }
}
