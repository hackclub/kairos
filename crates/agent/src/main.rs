#![cfg_attr(windows, windows_subsystem = "windows")]

mod api;
mod beats;
mod blocked;
mod browser;
mod classify;
mod diag;
mod exclusions;
mod focus;
mod frames;
mod git;
mod godot;
mod http;
#[cfg(unix)]
mod ingest;
mod instance;
mod labels;
mod late;
mod log;
mod logs;
mod platform;
#[cfg(all(test, target_os = "linux"))]
mod perf;
mod ports;
mod machine;
mod off;
mod project_ids;
mod recorder;
mod relay;
mod remote;
mod sessions;
mod shadow;
mod slow;
mod status;
mod stop;
mod stuck;
mod tokens;
mod tray;
mod update;
mod upload;
mod vscode;
mod wakatime;
mod watch;
mod watchdog;
mod wsl;
mod wsl_editor;

use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use kairos_core::account;
use kairos_core::event::Event;
use kairos_core::paths;

use crate::browser::BrowserState;
use crate::diag::diag;
use crate::exclusions::Excluded;
use crate::platform::{Backends, Sinks};
use crate::recorder::Recorder;
use crate::sessions::Sessions;
use crate::shadow::Shadow;

pub enum Msg {
    Event(Event),
    Hook(Event),
    PresenceReady,
    /// Sent right after `PresenceReady` by backends that report `Input`, so a recorder never writes made-up input bits for one that doesn't.
    InputReady,
    /// The unix second of an input, sent at most about once a second.
    Input(f64),
    /// Sent after `InputReady` by backends that also tell key presses and injected input apart, which they then report
    /// like `Input`.
    InputKinds { keys: bool, injected: bool },
    Keys(f64),
    Injected(f64),
    PresenceLost,
    Resumed,
    Idled,
    Pause(f64),
    Resume,
    Backends(Backends),
    /// kairosd is about to stop: write what the minute so far holds, then answer.
    Stop(mpsc::Sender<()>),
    /// The person quit from the tray: like `Stop`, and the log says so.
    Quit(mpsc::Sender<()>),
}

impl Msg {
    pub fn name(&self) -> &'static str {
        match self {
            Msg::Event(e) | Msg::Hook(e) => e.kind.name(),
            Msg::PresenceReady => "presence_ready",
            Msg::InputReady | Msg::InputKinds { .. } | Msg::Input(_) | Msg::Keys(_) | Msg::Injected(_) => "input",
            Msg::PresenceLost => "presence_lost",
            Msg::Resumed | Msg::Resume => "resume",
            Msg::Idled => "idled",
            Msg::Pause(_) => "pause",
            Msg::Backends(_) => "backends",
            Msg::Stop(_) => "stop",
            Msg::Quit(_) => "quit",
        }
    }
}

pub fn now() -> f64 {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    (d.as_secs_f64() * 1000.0).round() / 1000.0
}

fn run(replace: Option<u32>) -> Result<()> {
    let dir = paths::data_dir();
    let private = paths::make_private(&dir);
    diag::init(&dir);
    if let Err(e) = private {
        diag!("kairosd: warning: could not make {} private to you: {e}", dir.display());
    }
    let wait = match replace {
        Some(pid) => {
            diag!("kairosd: taking over from {pid}");
            Duration::from_secs(30)
        }
        None => Duration::from_secs(2),
    };
    let Some(instance) = instance::acquire_within(&dir, wait)? else {
        if update::supervised() == Some("launchd") {
            diag!("kairosd: already running, waiting in case that one ends");
            std::process::exit(watchdog::stand_by(&dir));
        }
        diag!("kairosd: already running, exiting");
        return Ok(());
    };
    instance::hold(instance);
    off::init(&dir);
    // Started from a terminal, kairosd would keep that terminal's folder (often a project) as its own, and Windows
    // won't delete or rename a folder a running process is in. The updater passes it on, so it lasted until a reboot.
    if dir.is_absolute() {
        let _ = std::env::set_current_dir(&dir);
    }
    watchdog::clear_quit(&dir);
    update::begin(&dir);
    kairos_core::sources::opencode::remove_copies();
    // After begin: a kairosd that rolls back exits there, and must not leave a watchdog of the version it took out.
    watchdog::spawn(&dir);
    if let Err(e) = kairos_core::secret::load(&dir) {
        diag!("kairosd: warning: prompts go without a hash: {e:#}");
    }
    let status = status::shared();
    if let Some(acct) = account::load(&dir) {
        status::set(&status, |s| {
            s.username = Some(acct.username);
            s.server = Some(acct.server);
        });
    }
    let browser = Arc::new(BrowserState::default());
    let excluded = Arc::new(Excluded::new(dir.clone()));
    let (tx, rx) = mpsc::channel::<Msg>();
    blocked::init(tx.clone());
    remote::init(status.clone());
    stop::init(tx.clone());
    #[cfg(unix)]
    {
        ingest::listen(paths::socket_path(), replace.is_some(), tx.clone())?;
        ingest::drain_spool(&paths::spool_path(), &tx);
    }
    let hooks = std::env::var_os("KAIROS_HOOKS").is_some();

    let (wtx, wrx) = mpsc::channel();
    let (gtx, grx) = mpsc::channel();
    git::spawn(grx, gtx.clone(), tx.clone(), dir.clone(), excluded.clone());
    watch::spawn(wrx, wtx.clone(), tx.clone(), dir.clone(), gtx, excluded.clone());
    let sessions = Arc::new(Sessions::load(dir.join("sessions.json")));
    kairos_core::project::load_editor_folders(dir.join(kairos_core::project::EDITOR_FOLDERS_FILE));
    let shadow = Arc::new(Shadow::new()?);
    let bound = Arc::new(AtomicBool::new(false));
    kairos_core::sources::watch_changes();
    labels::init(&dir);
    frames::init(&dir);
    logs::spawn(tx.clone(), wtx.clone(), dir.join("sources.json"), excluded.clone(), sessions.clone(), shadow.clone(), status.clone());
    late::spawn(dir.clone(), tx.clone());
    upload::spawn(dir.clone(), status.clone(), tx.clone());
    machine::spawn(tx.clone());
    exclusions::report(excluded.clone(), tx.clone());
    tokens::spawn(dir.clone(), excluded.clone());
    let godot = godot::spawn(dir.clone());
    labels::spawn(dir.clone(), godot.clone());
    frames::spawn(dir.clone(), status.clone(), tx.clone());
    update::spawn(dir.clone(), status.clone());
    update::add_plugins_later(dir.clone());
    let relay = Arc::new(relay::spawn(dir.clone()));
    wakatime::keep(dir.clone(), bound.clone());
    wsl_editor::spawn(dir.clone());
    shadow::spawn(shadow.clone(), dir.clone(), bound.clone(), tx.clone());
    let (ftx, frx) = mpsc::channel();
    focus::spawn(frx, tx.clone(), wtx.clone(), browser.clone(), excluded.clone(), godot);
    let backends = platform::spawn(Sinks { foreground: ftx, events: tx.clone() });
    let upstream_of = dir.clone();
    let waka = api::Wakatime { shadow, sessions, bound, upstream: Box::new(move || kairos_core::wakatime::upstream(&upstream_of)) };
    api::spawn(api::Ctx::new(paths::API_PORT, dir.clone(), status.clone(), browser, excluded, tx.clone(), relay, waka), paths::API_PORT);
    stuck::spawn(dir.clone());
    diag!("kairosd: started, log dir {}", dir.display());

    let mut recorder = Recorder::open(&dir, status.clone(), hooks)?;
    recorder.tell(wtx);
    thread::Builder::new().name("recorder".into()).spawn(move || {
        let code = match recorder.run(backends, rx) {
            Ok(()) => 0,
            Err(e) => {
                diag!("kairosd: {e:#}");
                1
            }
        };
        std::process::exit(code)
    })?;
    // The tray owns the main thread (macOS and Windows need it there) and is not needed for
    // tracking: if it can't start, the recorder carries on and this thread just waits.
    if let Err(e) = tray::run(status, tx, dir) {
        diag!("kairosd: running without a tray: {e:#}");
    }
    loop {
        thread::park();
    }
}

fn replaces() -> Option<u32> {
    let args: Vec<String> = std::env::args().collect();
    args.iter().position(|a| a == "--replace").and_then(|i| args.get(i + 1)?.parse().ok())
}

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("kairosd {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if std::env::args().nth(1).as_deref() == Some("--watch-update") {
        update::watch(std::env::args().nth(2).as_deref());
        return ExitCode::SUCCESS;
    }
    if std::env::args().nth(1).as_deref() == Some(late::ARG) {
        return match late::print() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("kairosd: {e:#}");
                ExitCode::from(1)
            }
        };
    }
    if std::env::args().nth(1).as_deref() == Some("--watchdog") {
        watchdog::run();
        return ExitCode::SUCCESS;
    }
    match run(replaces()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            diag!("kairosd: {e:#}");
            ExitCode::from(1)
        }
    }
}
