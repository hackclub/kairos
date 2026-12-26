use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use kairos_core::sources::Health;
use serde::Serialize;

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Signin {
    #[default]
    Idle,
    Waiting { code: String },
    Failed { reason: String },
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Status {
    pub version: &'static str,
    pub focus: &'static str,
    pub idle: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_error: Option<String>,
    pub today_secs: f64,
    /// Most time first, for the tray.
    #[serde(skip)]
    pub today_projects: Vec<(String, f64)>,
    pub paused_until: Option<f64>,
    pub username: Option<String>,
    pub server: Option<String>,
    pub last_upload: Option<f64>,
    pub upload_error: Option<String>,
    /// Tries that failed since the last upload that went through, and when the first of them was.
    pub upload_failures: u32,
    pub upload_failing_since: Option<f64>,
    /// What each harness reader went through since kairosd started.
    pub readers: BTreeMap<&'static str, Health>,
    /// Servers Kairos leaves alone, and why.
    pub left_alone: BTreeMap<String, String>,
    pub token_rejected: bool,
    pub update: Option<String>,
    /// When the server last said this is the newest version.
    pub newest_at: Option<f64>,
    pub signin: Signin,
    /// The tray offers the frames page while frames are on.
    #[serde(skip)]
    pub frames: bool,
    /// kairos-app is installed next to kairosd.
    #[serde(skip)]
    pub app: bool,
}

pub type Shared = Arc<RwLock<Status>>;

pub fn shared() -> Shared {
    Arc::new(RwLock::new(Status { version: env!("CARGO_PKG_VERSION"), ..Status::default() }))
}

pub fn set(s: &Shared, f: impl FnOnce(&mut Status)) {
    if let Ok(mut g) = s.write() {
        f(&mut g);
    }
}
