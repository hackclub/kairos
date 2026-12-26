use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use kairos_core::{alive, child, http, paths, update};

use crate::diag::diag;
use crate::status::{self, Shared};

const FIRST: Duration = Duration::from_secs(2 * 60);
const EVERY: Duration = Duration::from_secs(20 * 60);
const RETRY: Duration = Duration::from_secs(5 * 60);
/// Long enough after a login or an update that a JetBrains IDE starting without a window doesn't compete with it.
const PLUGINS_AFTER: Duration = Duration::from_secs(10 * 60);
const PLUGINS_AGAIN: Duration = Duration::from_secs(60 * 60);
const ENTRY_LIMIT: Duration = Duration::from_secs(30);
/// Exit status that tells systemd (`RestartForceExitStatus=75`) or launchd (`SuccessfulExit: false`)
/// to start the freshly installed binary.
pub const RESTART: i32 = 75;

/// Runs `kairos add-plugins`, which adds Hackatime's plugin to editors an earlier Kairos didn't know and then remembers
/// it's done, so later starts only read that note. An IDE that was open gets another go every hour. What it says goes to
/// kairosd.log through the file: on Windows an editor it starts holds a pipe open as long as it runs.
pub fn add_plugins_later(dir: PathBuf) {
    let (Some(install_dir), Some(target)) = (update::running_installed(), update::current_target()) else { return };
    let _ = thread::Builder::new().name("plugins".into()).spawn(move || {
        thread::sleep(PLUGINS_AFTER);
        let names = update::binaries(target);
        loop {
            let log = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("kairosd.log"));
            let mut cmd = Command::new(install_dir.join(&names[0]));
            quiet(cmd.arg("add-plugins")).stdout(log.map(Stdio::from).unwrap_or_else(|_| Stdio::null()));
            if !cmd.status().is_ok_and(|s| s.code() == Some(i32::from(update::ADD_PLUGINS_LATER))) {
                return;
            }
            thread::sleep(PLUGINS_AGAIN);
        }
    });
}

pub fn spawn(dir: PathBuf, status: Shared) {
    let (Some(install_dir), Some(target)) = (update::running_installed(), update::current_target()) else {
        diag!("kairosd: not running from the install folder, automatic updates are off");
        return;
    };
    let _ = thread::Builder::new().name("updater".into()).spawn(move || {
        let _worker = crate::stuck::worker("updater");
        alive::rest(|| thread::sleep(FIRST));
        // This kairosd has stayed up, so the version before it is no longer needed.
        if let Ok(Some(_lock)) = update::lock(&dir) {
            update::cleanup(&install_dir);
        }
        let (mut failures, mut client) = (0, None);
        loop {
            match check(&dir, &install_dir, target, &status, &mut client) {
                Ok(Some(version)) => restart(&dir, &install_dir, target, &format!("updated to {version}")),
                Ok(None) => failures = 0,
                Err(e) => {
                    failures += 1;
                    // The next one reads the proxy setting afresh.
                    if !http::crowded() {
                        client = None;
                    }
                    diag!("kairosd: update failed: {e:#}");
                }
            }
            alive::rest(|| thread::sleep(delay(failures, jitter())));
        }
    });
}

fn check(dir: &Path, install_dir: &Path, target: &str, status: &Shared, client: &mut Option<update::Client>) -> Result<Option<String>> {
    let server = update::server_for(dir);
    client.take_if(|c| c.server() != server.trim_end_matches('/'));
    let client = match client {
        Some(c) => c,
        None => client.insert(update::Client::new(&server)?),
    };
    let release = client.latest()?;
    let Some(version) = release.newer_than(env!("CARGO_PKG_VERSION"))?.map(|v| v.to_string()) else {
        return Ok(None);
    };
    if update::skipped(dir).is_some_and(|v| v == release.version) {
        return Ok(None);
    }
    let Some(_lock) = update::lock(dir)? else { bail!("another update is running") };
    let daemon = install_dir.join(&update::binaries(target)[1]);
    if update::installed_version(&daemon).is_some_and(|v| v == release.version) {
        diag!("kairosd: {version} is already installed");
        return Ok(Some(version));
    }
    status::set(status, |s| s.update = Some(format!("installing {version}")));
    diag!("kairosd: installing {version}");
    if let Err(e) = client.install(&release, target, install_dir) {
        status::set(status, |s| s.update = None);
        return Err(e);
    }
    Ok(Some(version))
}

/// Called by a starting kairosd once it holds the instance lock. If the update that installed it keeps starting without
/// staying up, the version before it is put back and started instead.
pub fn begin(dir: &Path) {
    let (Some(install_dir), Some(target)) = (update::running_installed(), update::current_target()) else { return };
    if update::begin(&install_dir, dir, env!("CARGO_PKG_VERSION")) {
        restart(dir, &install_dir, target, concat!("put the previous version back, ", env!("CARGO_PKG_VERSION"), " did not stay up"));
    }
}

const WATCH: [Duration; 2] = [Duration::from_secs(45), Duration::from_secs(55)];
/// launchd waits up to ten seconds before it starts kairosd again, systemd five.
const AGAIN: Duration = Duration::from_secs(15);

/// `kairosd --watch-update`, run from the kairosd an update set aside: if the new one is gone soon after it started, the
/// old one is put back. systemd and launchd (the `supervisor`) would start one that dies in its first lines forever.
pub fn watch(supervisor: Option<&str>) {
    let dir = paths::data_dir();
    crate::diag::init(&dir);
    let Some(install_dir) = paths::install_dir() else { return };
    let Some(target) = update::current_target() else { return };
    for wait in WATCH {
        thread::sleep(wait);
        if dir.join(paths::QUIT_MARKER).exists() {
            return;
        }
        if supervisor.is_some() {
            if crate::instance::running(&dir).unwrap_or(true) {
                continue;
            }
            thread::sleep(AGAIN);
            if dir.join(paths::QUIT_MARKER).exists() {
                return;
            }
        }
        let Ok(Some(instance)) = crate::instance::acquire(&dir) else { continue };
        let Ok(Some(_lock)) = update::lock(&dir) else { return };
        if !update::roll_back(&install_dir, &dir) {
            return;
        }
        drop(instance);
        diag!("kairosd: the updated kairosd is not running, put the previous version back");
        let names = update::binaries(target);
        if cfg!(windows) {
            uninstall_entry(&install_dir.join(&names[0]));
        }
        let started = match supervisor {
            Some(name) => restart_by(name),
            None => start(&dir, &install_dir.join(&names[1]), &[]),
        };
        if let Err(e) = started {
            diag!("kairosd: could not start it ({e}), it runs from the next start");
        }
        return;
    }
}

/// Has the supervisor start kairosd. A restart, as the one that doesn't work can be running at this very moment.
fn restart_by(supervisor: &str) -> std::io::Result<()> {
    let mut cmd;
    if supervisor == "systemd" {
        cmd = Command::new("systemctl");
        cmd.args(["--user", "restart", paths::SYSTEMD_UNIT]);
    } else {
        #[cfg(unix)]
        // SAFETY: only reads this process's own user id.
        let uid = unsafe { libc::getuid() };
        #[cfg(not(unix))]
        let uid = 0;
        cmd = Command::new("launchctl");
        cmd.args(["kickstart", "-k", &format!("gui/{uid}/{}", paths::LAUNCHD_LABEL)]);
    }
    done(&mut cmd)
}

fn done(cmd: &mut Command) -> std::io::Result<()> {
    match child::finish(quiet(cmd).spawn()?, ENTRY_LIMIT)? {
        Some(status) if status.success() => Ok(()),
        Some(status) => Err(std::io::Error::other(status.to_string())),
        None => Err(std::io::ErrorKind::TimedOut.into()),
    }
}

/// systemd ends everything in kairosd's unit along with it, so there the watcher gets a unit of its own.
fn own_unit(dir: &Path, previous: &Path, args: &[String]) -> Command {
    let mut data = std::ffi::OsString::from("--setenv=KAIROS_DIR=");
    data.push(dir);
    let mut cmd = Command::new("systemd-run");
    cmd.args(["--user", "--collect", "--quiet"]).arg(data).arg(previous).args(args);
    cmd
}

fn start_watcher(dir: &Path, install_dir: &Path, target: &str, supervisor: Option<&str>) {
    let Some(previous) = update::previous_daemon(install_dir, target) else { return };
    let args: Vec<String> = ["--watch-update"].into_iter().chain(supervisor).map(String::from).collect();
    let started = match supervisor {
        Some("systemd") => done(&mut own_unit(dir, &previous, &args)),
        _ => start(dir, &previous, &args),
    };
    if let Err(e) = started {
        diag!("kairosd: could not start the one that watches the update: {e}");
    }
}

pub fn start(dir: &Path, exe: &Path, args: &[String]) -> std::io::Result<()> {
    let mut cmd = Command::new(exe);
    cmd.args(args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let log = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("kairosd.log"));
        cmd.process_group(0).stderr(log.map(Stdio::from).unwrap_or_else(|_| Stdio::null()));
    }
    #[cfg(not(unix))]
    let _ = dir;
    quiet(&mut cmd).spawn().map(|_| ())
}

/// For a change kairosd only takes up when it starts.
pub fn start_again(dir: &Path, why: &str) {
    match (update::running_installed(), update::current_target()) {
        (Some(install_dir), Some(target)) => restart(dir, &install_dir, target, why),
        _ => diag!("kairosd: {why}, from the next start"),
    }
}

fn uninstall_entry(kairos: &Path) {
    let _ = quiet(Command::new(kairos).arg("uninstall-entry")).spawn().and_then(|c| child::finish(c, ENTRY_LIMIT));
}

fn restart(dir: &Path, install_dir: &Path, target: &str, why: &str) {
    let names = update::binaries(target);
    if cfg!(windows) {
        uninstall_entry(&install_dir.join(&names[0]));
    }
    if let Some(name) = supervised() {
        diag!("kairosd: {why}, exiting so {name} starts it");
        start_watcher(dir, install_dir, target, Some(name));
        crate::stop::flush();
        std::process::exit(RESTART);
    }
    start_watcher(dir, install_dir, target, None);
    match start(dir, &install_dir.join(&names[1]), &["--replace".to_string(), std::process::id().to_string()]) {
        Ok(()) => {
            diag!("kairosd: {why}, handing over to that kairosd");
            crate::stop::flush();
            std::process::exit(0);
        }
        Err(e) => diag!("kairosd: {why} but could not start it ({e}), it runs from the next start"),
    }
}

/// Starts this kairosd again because a part of it is stuck. It may not end the normal way any more, so nothing here waits
/// for it without a limit.
pub fn start_over(dir: &Path, why: &str) {
    if let Some(name) = supervised() {
        diag!("kairosd: {why}, exiting so {name} starts it again");
        crate::stop::flush();
        crate::stop::at_once(RESTART);
    }
    let exe = match (update::running_installed(), update::current_target()) {
        (Some(install_dir), Some(target)) => Ok(install_dir.join(&update::binaries(target)[1])),
        _ => std::env::current_exe(),
    };
    let started = exe.and_then(|exe| start(dir, &exe, &["--replace".to_string(), std::process::id().to_string()]));
    if let Err(e) = started {
        return diag!("kairosd: {why} but could not start again ({e})");
    }
    diag!("kairosd: {why}, starting again");
    crate::stop::flush();
    crate::instance::let_go();
    crate::stop::at_once(0);
}

pub(crate) fn quiet(cmd: &mut Command) -> &mut Command {
    cmd.stdin(Stdio::null()).stdout(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.stderr(Stdio::null()).creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    cmd
}

pub fn supervised() -> Option<&'static str> {
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").ok();
    supervisor(std::env::var("INVOCATION_ID").ok().as_deref(), cgroup.as_deref(), std::env::var("XPC_SERVICE_NAME").ok().as_deref())
}

/// `INVOCATION_ID` alone is not enough: terminals started by systemd pass it on to shells.
fn supervisor(invocation: Option<&str>, cgroup: Option<&str>, xpc_service: Option<&str>) -> Option<&'static str> {
    let unit = format!("/{}", paths::SYSTEMD_UNIT);
    if invocation.is_some_and(|i| !i.is_empty()) && cgroup.is_some_and(|c| c.lines().any(|l| l.ends_with(&unit))) {
        return Some("systemd");
    }
    if xpc_service == Some(paths::LAUNCHD_LABEL) {
        return Some("launchd");
    }
    None
}

fn jitter() -> u64 {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
    u64::from(nanos ^ std::process::id().rotate_left(16))
}

fn delay(failures: u32, jitter: u64) -> Duration {
    let base = match failures {
        0 => EVERY,
        n => RETRY.saturating_mul(1 << (n - 1).min(5)).min(EVERY),
    };
    base + Duration::from_secs(jitter % (base.as_secs() / 8).max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supervisor_detection() {
        let cg = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/kairosd.service\n";
        assert_eq!(supervisor(Some("abc"), Some(cg), None), Some("systemd"));
        assert_eq!(supervisor(None, Some(cg), None), None);
        let terminal = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/vte-spawn-1.scope\n";
        assert_eq!(supervisor(Some("abc"), Some(terminal), None), None);
        assert_eq!(supervisor(None, None, Some("dev.obayy.kairos")), Some("launchd"));
        assert_eq!(supervisor(None, None, Some("0")), None);
        assert_eq!(supervisor(None, None, Some("application.com.apple.Terminal.1")), None);
    }

    #[test]
    fn under_systemd_the_watcher_runs_in_a_unit_of_its_own() {
        let cmd = own_unit(Path::new("/d"), Path::new("/b/kairosd.old"), &["--watch-update".into(), "systemd".into()]);
        assert_eq!(cmd.get_program(), "systemd-run");
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, ["--user", "--collect", "--quiet", "--setenv=KAIROS_DIR=/d", "/b/kairosd.old", "--watch-update", "systemd"]);
    }

    #[test]
    fn delays_back_off_and_stay_jittered() {
        assert!(delay(0, 0) == EVERY);
        assert!(delay(0, u64::MAX) < EVERY + EVERY / 8);
        assert_eq!(delay(1, 0), RETRY);
        assert_eq!(delay(2, 0), RETRY * 2);
        assert_eq!(delay(3, 0), RETRY * 4);
        assert_eq!(delay(40, 0), EVERY);
        assert!(delay(1, 7) > RETRY);
    }
}
