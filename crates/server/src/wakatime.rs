use axum::body::Bytes;
use axum::extract::{FromRequestParts, Query, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::util::{bearer, err, hash, Res};
use crate::St;

#[derive(Deserialize)]
pub struct KeyQ {
    api_key: Option<String>,
}

/// Checks the editor key and the rate limit before the body is read.
pub struct Editor(i64);

impl FromRequestParts<St> for Editor {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, st: &St) -> Result<Self, Self::Rejection> {
        let Query(q) = Query::<KeyQ>::from_request_parts(parts, st).await.map_err(IntoResponse::into_response)?;
        user_id(st, &parts.headers, &q).await.map(Editor).map_err(IntoResponse::into_response)
    }
}

async fn user_id(st: &St, h: &HeaderMap, q: &KeyQ) -> Res<i64> {
    let key = bearer(h).or_else(|| q.api_key.clone()).ok_or_else(|| err(StatusCode::UNAUTHORIZED, "missing api key"))?;
    crate::limits::check(st, crate::limits::Bucket::Heartbeats, &hash(&key))?;
    crate::accounts::editor_key_user(st, &key).await?.ok_or_else(|| err(StatusCode::UNAUTHORIZED, "unknown api key"))
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).map(|x| x.chars().filter(|c| *c != '\0').take(200).collect()).filter(|x: &String| !x.is_empty())
}

/// wakatime-cli sends 10 at once and the browser plugin 25; more than this is a plugin gone wrong. The same as on the device.
const MAX_HEARTBEATS: usize = 1000;

async fn store(st: &St, uid: i64, ua: Option<&str>, beats: &[Value]) -> Res<Vec<(Value, u16)>> {
    let ed = ua.and_then(kairos_core::wakatime::editor);
    let mut out = Vec::with_capacity(beats.len());
    let (mut times, mut entities, mut projects, mut languages, mut branches, mut categories, mut writes) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (i, b) in beats.iter().enumerate() {
        if i >= MAX_HEARTBEATS {
            out.push((json!({ "error": "too many heartbeats in one request" }), 400));
            continue;
        }
        let Some(time) = b.get("time").and_then(Value::as_f64).filter(|t| t.is_finite() && *t > 0.0) else {
            out.push((json!({ "error": "missing time" }), 400));
            continue;
        };
        out.push((json!({ "data": { "id": format!("{uid}-{time}"), "time": time } }), 201));
        if kairos_core::wakatime::from_agent(b) {
            continue;
        }
        times.push(time);
        entities.push(hash(&s(b, "entity").unwrap_or_default()));
        projects.push(s(b, "project"));
        languages.push(s(b, "language"));
        branches.push(s(b, "branch"));
        categories.push(s(b, "category"));
        writes.push(b.get("is_write").and_then(Value::as_bool).unwrap_or(false));
    }
    if !times.is_empty() {
        let c = st.pool.get().await?;
        c.execute(
            "INSERT INTO heartbeats (user_id, editor, time, entity_hash, project, language, branch, category, is_write)
             SELECT $1, $2, * FROM UNNEST($3::float8[], $4::text[], $5::text[], $6::text[], $7::text[], $8::text[], $9::bool[])
             ON CONFLICT DO NOTHING",
            &[&uid, &ed, &times, &entities, &projects, &languages, &branches, &categories, &writes],
        )
        .await?;
    }
    Ok(out)
}

fn parse(body: &Bytes) -> Res<Value> {
    serde_json::from_slice(body).map_err(|_| err(StatusCode::BAD_REQUEST, "invalid json"))
}

pub async fn one(State(st): State<St>, h: HeaderMap, Editor(uid): Editor, body: Bytes) -> Res<Response> {
    let v = parse(&body)?;
    let beats = match v {
        Value::Array(a) => a,
        v => vec![v],
    };
    let ua = h.get(header::USER_AGENT).and_then(|v| v.to_str().ok());
    let mut res = store(&st, uid, ua, &beats).await?;
    let (body, code) = res.pop().unwrap_or((json!({}), 201));
    Ok((StatusCode::from_u16(code).unwrap_or(StatusCode::CREATED), Json(body)).into_response())
}

pub async fn bulk(State(st): State<St>, h: HeaderMap, Editor(uid): Editor, body: Bytes) -> Res<Response> {
    let v = parse(&body)?;
    let beats = match v {
        Value::Array(a) => a,
        v => vec![v],
    };
    let ua = h.get(header::USER_AGENT).and_then(|v| v.to_str().ok());
    let res = store(&st, uid, ua, &beats).await?;
    let responses: Vec<Value> = res.into_iter().map(|(b, c)| json!([b, c])).collect();
    Ok((StatusCode::ACCEPTED, Json(json!({ "responses": responses }))).into_response())
}
