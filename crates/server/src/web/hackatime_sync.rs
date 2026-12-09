use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::Form;
use serde::Deserialize;

use super::settings::show;
use super::Ctx;
use crate::aliases;
use crate::auth::{oidc, Session, SignedIn};
use crate::hackatime_sync as sync;
use crate::util::{b64url, err, hash, random_bytes, Res};
use crate::St;

const FLOW_SECS: f64 = 600.0;
const SCOPE: &str = "profile read";

fn off() -> crate::util::AppError {
    err(StatusCode::NOT_FOUND, "not found")
}

// Admins only until the first real run against Hackatime.
pub fn open_to(st: &St, s: &Session) -> bool {
    st.hackatime_key.is_some() && s.user.is_admin()
}

fn back(what: &str) -> Response {
    Redirect::to(&format!("/settings?done={what}#hackatime")).into_response()
}

pub async fn connect(State(st): State<St>, SignedIn(s): SignedIn) -> Res<Response> {
    if !open_to(&st, &s) {
        return Err(off());
    }
    let state = b64url(&random_bytes::<32>()?);
    let verifier = b64url(&random_bytes::<32>()?);
    let c = st.pool.get().await?;
    c.execute("DELETE FROM hackatime_flows WHERE user_id = $1", &[&s.user.id]).await?;
    c.execute(
        "INSERT INTO hackatime_flows (state_hash, user_id, verifier, expires_at) VALUES ($1, $2, $3, now() + make_interval(secs => $4))",
        &[&hash(&state), &s.user.id, &verifier, &FLOW_SECS],
    )
    .await?;
    let mut url = reqwest::Url::parse(&format!("{}/oauth/authorize", st.config.hackatime_url)).map_err(anyhow::Error::from)?;
    url.query_pairs_mut()
        .append_pair("client_id", &st.config.hackatime_client_id)
        .append_pair("redirect_uri", &sync::redirect_uri(&st.config))
        .append_pair("response_type", "code")
        .append_pair("scope", SCOPE)
        .append_pair("state", &state)
        .append_pair("code_challenge", &oidc::challenge(&verifier))
        .append_pair("code_challenge_method", "S256");
    Ok(Redirect::to(url.as_str()).into_response())
}

#[derive(Deserialize)]
pub struct CallbackQ {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

pub async fn callback(State(st): State<St>, ctx: Ctx, SignedIn(s): SignedIn, Query(q): Query<CallbackQ>) -> Res<Response> {
    let Some(key) = st.hackatime_key.as_ref().filter(|_| open_to(&st, &s)) else { return Err(off()) };
    let bad = |status: StatusCode, msg: &str| show(&st, &ctx, &s, status, None, Some(msg.to_string()), None);
    let flow = match q.state.as_deref().filter(|v| !v.is_empty() && v.len() <= 128) {
        Some(state) => {
            st.pool
                .get()
                .await?
                .query_opt(
                    "DELETE FROM hackatime_flows WHERE state_hash = $1 AND user_id = $2 AND expires_at > now() RETURNING verifier",
                    &[&hash(state), &s.user.id],
                )
                .await?
        }
        None => None,
    };
    let Some(flow) = flow else {
        return bad(StatusCode::BAD_REQUEST, "That sign-in expired. Try Connect Hackatime again.").await;
    };
    if q.error.is_some() {
        return bad(StatusCode::BAD_REQUEST, "Hackatime sign-in was cancelled.").await;
    }
    let Some(code) = q.code.filter(|c| !c.is_empty() && c.len() <= 512) else {
        return bad(StatusCode::BAD_REQUEST, "Hackatime sign-in failed. Try again in a minute.").await;
    };
    let verifier: String = flow.get(0);
    let token = match sync::exchange(&st, &code, &verifier).await {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(error = format!("{e:#}"), "hackatime sign-in failed");
            return bad(StatusCode::BAD_GATEWAY, "Hackatime sign-in failed. Try again in a minute.").await;
        }
    };
    let hackatime_id = sync::me(&st, &token).await;
    let sealed = sync::seal(key, s.user.id, &token)?;
    st.pool
        .get()
        .await?
        .execute(
            "INSERT INTO hackatime_links (user_id, token_enc, hackatime_user_id) VALUES ($1, $2, $3)
             ON CONFLICT (user_id) DO UPDATE SET token_enc = EXCLUDED.token_enc, hackatime_user_id = EXCLUDED.hackatime_user_id,
                linked_at = now(), broken_at = NULL, last_error = NULL, checked_at = NULL",
            &[&s.user.id, &sealed, &hackatime_id],
        )
        .await?;
    Ok(back("hackatime_connected"))
}

#[derive(Deserialize)]
pub struct CsrfOnly {
    csrf: String,
}

pub async fn disconnect(State(st): State<St>, SignedIn(s): SignedIn, Form(f): Form<CsrfOnly>) -> Res<Response> {
    s.check_csrf(&f.csrf)?;
    st.pool.get().await?.execute("DELETE FROM hackatime_links WHERE user_id = $1", &[&s.user.id]).await?;
    Ok(back("hackatime_disconnected"))
}

#[derive(Deserialize)]
pub struct ToggleForm {
    csrf: String,
    project: String,
    on: String,
    #[serde(default)]
    next: String,
}

/// The first time a project is turned on its Hackatime name is fixed; later this only flips `enabled`.
pub async fn toggle(State(st): State<St>, ctx: Ctx, SignedIn(s): SignedIn, Form(f): Form<ToggleForm>) -> Res<Response> {
    s.check_csrf(&f.csrf)?;
    if !open_to(&st, &s) {
        return Err(off());
    }
    let bad = |msg: &str| show(&st, &ctx, &s, StatusCode::BAD_REQUEST, None, Some(msg.to_string()), None);
    let on = f.on == "1";
    if f.project.trim().is_empty() {
        return bad("Only projects can be sent to Hackatime.").await;
    }
    let mut c = st.pool.get().await?;
    let tx = c.transaction().await?;
    let map = aliases::map(&tx, s.user.id).await?;
    let canonical = aliases::canonical(&map, &f.project).to_string();
    let known = tx.query_opt("SELECT 1 FROM projects WHERE user_id = $1 AND id = $2", &[&s.user.id, &canonical]).await?.is_some();
    if !known {
        drop(tx);
        drop(c);
        return bad("That project can't be sent to Hackatime.").await;
    }
    let existing: Vec<String> = tx
        .query("SELECT project FROM hackatime_sync WHERE user_id = $1", &[&s.user.id])
        .await?
        .iter()
        .map(|r| r.get::<_, String>(0))
        .filter(|p| aliases::canonical(&map, p) == canonical)
        .collect();
    if on {
        let working = match sync::link(&tx, s.user.id).await? {
            Some(l) => !l.broken,
            None => false,
        };
        if !working {
            drop(tx);
            drop(c);
            return bad("Connect Hackatime first.").await;
        }
        if existing.is_empty() {
            tx.execute(
                "INSERT INTO hackatime_sync (user_id, project, name, enabled, enabled_at) VALUES ($1, $2, $3, TRUE, now())
                 ON CONFLICT (user_id, project) DO UPDATE SET enabled = TRUE",
                &[&s.user.id, &canonical, &sync::name_for(&canonical)],
            )
            .await?;
        }
    }
    tx.execute("UPDATE hackatime_sync SET enabled = $3 WHERE user_id = $1 AND project = ANY($2)", &[&s.user.id, &existing, &on]).await?;
    tx.commit().await?;
    let what = if on { "hackatime_on" } else { "hackatime_off" };
    if f.next.is_empty() {
        return Ok(Redirect::to(&format!("/settings?done={what}#projects")).into_response());
    }
    Ok(Redirect::to(&crate::auth::safe_next(Some(&f.next))).into_response())
}
