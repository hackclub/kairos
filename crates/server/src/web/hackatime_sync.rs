use askama::Template;
use axum::extract::{Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::Form;
use deadpool_postgres::GenericClient;
use serde::Deserialize;

use super::settings::show;
use super::{render, Base, Ctx};
use crate::aliases;
use crate::auth::{oidc, safe_next, Session, SignedIn};
use crate::flags::{self, Flag};
use crate::hackatime_sync as sync;
use crate::util::{b64url, err, hash, random_bytes, Res};
use crate::St;

const FLOW_SECS: f64 = 600.0;
const SCOPE: &str = "profile read";
const NO_SLACK: &str = "Hackatime needs a Slack account. Join the Hack Club Slack, sign in to Kairos again, then connect Hackatime.";
const NOT_YOURS: &str = "That Hackatime account is on another Slack account. Sign in to Hackatime with the Slack account you use here.";

fn off() -> crate::util::AppError {
    err(StatusCode::NOT_FOUND, "not found")
}

pub async fn open_to(st: &St, s: &Session) -> Res<bool> {
    Ok(st.hackatime_key.is_some() && flags::enabled_for(&st.pool, Flag::HackatimeSync, &s.user).await?)
}

fn back(what: &str) -> Response {
    Redirect::to(&format!("/settings?done={what}#hackatime")).into_response()
}

#[derive(Template)]
#[template(path = "hackatime_handoff.html")]
struct Handoff {
    base: Base,
    to: String,
}

/// A new Hackatime sign-in that turns `project` on once it's done and comes back to `next`. Returns Hackatime's page.
async fn begin(st: &St, user_id: i64, project: Option<&str>, next: Option<&str>) -> Res<String> {
    let state = b64url(&random_bytes::<32>()?);
    let verifier = b64url(&random_bytes::<32>()?);
    let c = st.pool.get().await?;
    c.execute("DELETE FROM hackatime_flows WHERE user_id = $1", &[&user_id]).await?;
    c.execute(
        "INSERT INTO hackatime_flows (state_hash, user_id, verifier, expires_at, project, next)
         VALUES ($1, $2, $3, now() + make_interval(secs => $4), $5, $6)",
        &[&hash(&state), &user_id, &verifier, &FLOW_SECS, &project, &next],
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
    Ok(url.into())
}

pub async fn connect(State(st): State<St>, SignedIn(s): SignedIn) -> Res<Response> {
    if !open_to(&st, &s).await? {
        return Err(off());
    }
    Ok(Redirect::to(&begin(&st, s.user.id, None, None).await?).into_response())
}

#[derive(Deserialize)]
pub struct CallbackQ {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

pub async fn callback(State(st): State<St>, ctx: Ctx, SignedIn(s): SignedIn, Query(q): Query<CallbackQ>) -> Res<Response> {
    let key = match st.hackatime_key.as_ref() {
        Some(key) if open_to(&st, &s).await? => key,
        _ => return Err(off()),
    };
    let bad = |status: StatusCode, msg: &str| show(&st, &ctx, &s, status, None, Some(msg.to_string()), None);
    let flow = match q.state.as_deref().filter(|v| !v.is_empty() && v.len() <= 128) {
        Some(state) => {
            st.pool
                .get()
                .await?
                .query_opt(
                    "DELETE FROM hackatime_flows WHERE state_hash = $1 AND user_id = $2 AND expires_at > now() RETURNING verifier, project, next",
                    &[&hash(state), &s.user.id],
                )
                .await?
        }
        None => None,
    };
    let Some(flow) = flow else {
        return bad(StatusCode::BAD_REQUEST, "That sign-in expired. Try again.").await;
    };
    if q.error.is_some() {
        return bad(StatusCode::BAD_REQUEST, "Hackatime sign-in was cancelled.").await;
    }
    let Some(code) = q.code.filter(|c| !c.is_empty() && c.len() <= 512) else {
        return bad(StatusCode::BAD_REQUEST, "Hackatime sign-in failed. Try again in a minute.").await;
    };
    let (verifier, project, next): (String, Option<String>, Option<String>) = (flow.get(0), flow.get(1), flow.get(2));
    let signed_in = async {
        let token = sync::exchange(&st, &code, &verifier).await?;
        let account = sync::me(&st, &token).await?;
        anyhow::Ok((token, account))
    };
    let (token, account) = match signed_in.await {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(error = format!("{e:#}"), "hackatime sign-in failed");
            return bad(StatusCode::BAD_GATEWAY, "Hackatime sign-in failed. Try again in a minute.").await;
        }
    };
    let sealed = sync::seal(key, s.user.id, &token)?;
    let mut c = st.pool.get().await?;
    let tx = c.transaction().await?;
    let slack_id: Option<String> = tx.query_one("SELECT slack_id FROM users WHERE id = $1", &[&s.user.id]).await?.get(0);
    let taken = tx.query_opt("SELECT 1 FROM hackatime_links WHERE hackatime_user_id = $1 AND user_id <> $2", &[&account.id, &s.user.id]).await?.is_some();
    let refused = match &slack_id {
        None => Some(NO_SLACK),
        Some(_) if slack_id != account.slack_id || taken => Some(NOT_YOURS),
        Some(_) => None,
    };
    if let Some(msg) = refused {
        drop(tx);
        drop(c);
        return bad(StatusCode::BAD_REQUEST, msg).await;
    }
    tx.execute(
        "INSERT INTO hackatime_links (user_id, token_enc, hackatime_user_id) VALUES ($1, $2, $3)
         ON CONFLICT (user_id) DO UPDATE SET token_enc = EXCLUDED.token_enc, hackatime_user_id = EXCLUDED.hackatime_user_id,
            linked_at = now(), broken_at = NULL, last_error = NULL, checked_at = NULL",
        &[&s.user.id, &sealed, &account.id],
    )
    .await?;
    if let Some(p) = &project {
        if let Some(canonical) = known(&tx, s.user.id, p).await? {
            set(&tx, s.user.id, &canonical, true).await?;
        }
    }
    tx.commit().await?;
    st.hackatime_backoff.clear(s.user.id);
    match next {
        Some(n) => Ok(Redirect::to(&safe_next(Some(&n))).into_response()),
        None => Ok(back("hackatime_connected")),
    }
}

#[derive(Deserialize)]
pub struct CsrfOnly {
    csrf: String,
}

pub async fn disconnect(State(st): State<St>, SignedIn(s): SignedIn, Form(f): Form<CsrfOnly>) -> Res<Response> {
    s.check_csrf(&f.csrf)?;
    st.pool.get().await?.execute("DELETE FROM hackatime_links WHERE user_id = $1", &[&s.user.id]).await?;
    st.hackatime_backoff.clear(s.user.id);
    Ok(back("hackatime_disconnected"))
}

/// The project's id now, when it's one of the person's projects.
async fn known(c: &impl GenericClient, user_id: i64, project: &str) -> Res<Option<String>> {
    let map = aliases::map(c, user_id).await?;
    let canonical = aliases::canonical(&map, project).to_string();
    Ok(c.query_opt("SELECT 1 FROM projects WHERE user_id = $1 AND id = $2", &[&user_id, &canonical]).await?.map(|_| canonical))
}

/// The first time a project is turned on its Hackatime name is fixed; later this only flips `enabled` on every row that
/// resolves to the project now.
async fn set(c: &impl GenericClient, user_id: i64, canonical: &str, on: bool) -> Res<()> {
    let map = aliases::map(c, user_id).await?;
    let existing: Vec<String> = c
        .query("SELECT project FROM hackatime_sync WHERE user_id = $1", &[&user_id])
        .await?
        .iter()
        .map(|r| r.get::<_, String>(0))
        .filter(|p| aliases::canonical(&map, p) == canonical)
        .collect();
    if on && existing.is_empty() {
        c.execute(
            "INSERT INTO hackatime_sync (user_id, project, name, enabled, enabled_at) VALUES ($1, $2, $3, TRUE, now())
             ON CONFLICT (user_id, project) DO UPDATE SET enabled = TRUE",
            &[&user_id, &canonical, &sync::name_for(canonical)],
        )
        .await?;
    }
    c.execute("UPDATE hackatime_sync SET enabled = $3 WHERE user_id = $1 AND project = ANY($2)", &[&user_id, &existing, &on]).await?;
    Ok(())
}

#[derive(Deserialize)]
pub struct ToggleForm {
    csrf: String,
    project: String,
    on: String,
    #[serde(default)]
    next: String,
}

/// Turning a project on without a working Hackatime sign-in signs in first and turns it on once that's done.
pub async fn toggle(State(st): State<St>, ctx: Ctx, SignedIn(s): SignedIn, Form(f): Form<ToggleForm>) -> Res<Response> {
    s.check_csrf(&f.csrf)?;
    if !open_to(&st, &s).await? {
        return Err(off());
    }
    let on = f.on == "1";
    let next = (!f.next.is_empty()).then(|| safe_next(Some(&f.next)));
    let mut c = st.pool.get().await?;
    let tx = c.transaction().await?;
    let Some(canonical) = known(&tx, s.user.id, f.project.trim()).await? else {
        drop(tx);
        drop(c);
        return show(&st, &ctx, &s, StatusCode::BAD_REQUEST, None, Some("That project can't be sent to Hackatime.".into()), None).await;
    };
    if on && !sync::link(&tx, s.user.id).await?.is_some_and(|l| !l.broken) {
        drop(tx);
        drop(c);
        let to = begin(&st, s.user.id, Some(&canonical), Some(next.as_deref().unwrap_or("/settings#hackatime"))).await?;
        // A page that moves on, not a redirect: Chrome holds a form's redirects to its form-action, which Hackatime is off.
        let mut res = render(&Handoff { base: Base::new(&st, &ctx, "Hackatime · Kairos"), to })?;
        res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return Ok(res);
    }
    set(&tx, s.user.id, &canonical, on).await?;
    tx.commit().await?;
    st.hackatime_backoff.clear(s.user.id);
    match next {
        Some(n) => Ok(Redirect::to(&n).into_response()),
        None => Ok(Redirect::to(&format!("/settings?done={}#projects", if on { "hackatime_on" } else { "hackatime_off" })).into_response()),
    }
}
