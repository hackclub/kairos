//! kairosd's local API: how tracking is going, pausing it, and the frames.

use std::time::Duration;

use anyhow::{anyhow, Result};
use chrono::NaiveDate;
use kairos_core::account;
use kairos_core::paths::{self, API_PORT};
use reqwest::blocking::{Client, RequestBuilder};
use serde::de::DeserializeOwned;
use serde::Deserialize;

pub const NOT_RUNNING: &str = "Kairos isn't running";
const NO_ANSWER: &str = "Kairos didn't answer";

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

/// kairosd's own calls behind the frames page, at the address only this person can read. `X-Kairos-Client` alone would
/// also let in the other people who use the device.
pub struct Frames {
    http: Client,
    page: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Frame {
    pub ts: f64,
    pub app: String,
    /// None when nothing had changed.
    pub picture: Option<String>,
    pub project: Option<String>,
    #[serde(default)]
    pub shared: bool,
    pub change: Option<f64>,
    pub front: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct FramesDay {
    pub frames: Vec<Frame>,
    pub projects: Vec<String>,
}

impl Frames {
    pub fn new() -> Result<Frames> {
        // The first look at a day goes through a month of logs for the project list.
        let http = Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(30)).build()?;
        // Read each time: the address changes when kairosd starts again.
        let page = paths::frames_page(&paths::data_dir()).ok_or_else(|| anyhow!(NOT_RUNNING))?;
        Ok(Frames { http, page })
    }

    /// Newest first.
    pub fn days(&self) -> Result<Vec<NaiveDate>> {
        #[derive(Deserialize)]
        struct Day {
            day: NaiveDate,
        }
        let days: Vec<Day> = self.answer(self.http.get(format!("{}days", self.page)))?;
        Ok(days.into_iter().map(|d| d.day).collect())
    }

    pub fn day(&self, day: NaiveDate) -> Result<FramesDay> {
        self.answer(self.http.get(format!("{}day/{day}", self.page)))
    }

    /// The file that got no frames in the last minutes, for sharing its name with one in a skipped folder.
    pub fn skipped(&self) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct Skipped {
            file: Option<String>,
        }
        self.answer(self.http.get(format!("{}skipped", self.page))).map(|s: Skipped| s.file)
    }

    pub fn delete(&self, day: NaiveDate, picture: &str) -> Result<()> {
        self.change("delete", serde_json::json!({ "day": day, "picture": picture }))
    }

    pub fn put(&self, day: NaiveDate, pictures: &[String], project: &str) -> Result<()> {
        self.change("project", serde_json::json!({ "day": day, "pictures": pictures, "project": project }))
    }

    fn change(&self, call: &str, body: serde_json::Value) -> Result<()> {
        self.answer(self.http.post(format!("{}{call}", self.page)).json(&body)).map(|_: serde_json::Value| ())
    }

    fn answer<T: DeserializeOwned>(&self, call: RequestBuilder) -> Result<T> {
        #[derive(Deserialize)]
        struct Refused {
            error: String,
        }
        // reqwest's own words have the address in them.
        let res = call.send().map_err(|e| anyhow!(if e.is_connect() { NOT_RUNNING } else { NO_ANSWER }))?;
        if !res.status().is_success() {
            return Err(res.json().map_or_else(|_| anyhow!(NO_ANSWER), |r: Refused| anyhow!(r.error)));
        }
        res.json().map_err(|_| anyhow!(NO_ANSWER))
    }
}
