//! kairosd's local API: how tracking is going, and pausing it.

use std::time::Duration;

use anyhow::Result;
use kairos_core::account;
use kairos_core::paths::{self, API_PORT};
use reqwest::blocking::Client;
use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Status {
    #[serde(default)]
    pub version: String,
    pub update: Option<String>,
    pub newest_at: Option<f64>,
    pub paused_until: Option<f64>,
    pub username: Option<String>,
    #[serde(default)]
    pub token_rejected: bool,
    #[serde(default)]
    pub signin: Signin,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Signin {
    #[default]
    Idle,
    Waiting { code: String },
    Failed { reason: String },
}

impl Status {
    pub fn signed_out(&self) -> bool {
        self.username.is_none() || self.token_rejected
    }
}

const NOTICES: Duration = Duration::from_secs(90);

#[derive(Clone)]
pub struct Api {
    http: Client,
    base: String,
}

impl Api {
    pub fn new() -> Result<Api> {
        let http = Client::builder().no_proxy().timeout(Duration::from_secs(2)).build()?;
        Ok(Api { http, base: format!("http://127.0.0.1:{API_PORT}/v1") })
    }

    pub fn status(&self) -> Result<Status> {
        let mut status: Status = self.http.get(format!("{}/status", self.base)).send()?.error_for_status()?.json()?;
        // kairosd takes up to a minute to notice a sign-in or a sign-out.
        let dir = paths::data_dir();
        status.username = account::load(&dir).map(|a| a.username);
        let signed_in = std::fs::metadata(account::path(&dir)).and_then(|m| m.modified()).ok();
        status.token_rejected &= signed_in.and_then(|t| t.elapsed().ok()).is_none_or(|age| age > NOTICES);
        Ok(status)
    }

    pub fn pause(&self, length: Pause) -> Result<()> {
        let body = match length {
            Pause::Minutes(m) => serde_json::json!({ "minutes": m }),
            Pause::Tomorrow => serde_json::json!({ "until": "tomorrow" }),
        };
        self.post("pause", body)
    }

    pub fn resume(&self) -> Result<()> {
        self.post("resume", serde_json::json!({}))
    }

    fn post(&self, call: &str, body: serde_json::Value) -> Result<()> {
        self.http.post(format!("{}/{call}", self.base)).header("X-Kairos-Client", "cli").json(&body).send()?.error_for_status()?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Pause {
    Minutes(u32),
    Tomorrow,
}
