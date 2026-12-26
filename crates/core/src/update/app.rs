//! kairos-app, the desktop app beside kairos and kairosd. It is replaced and put back with them, but nothing that goes wrong
//! with it may hold up those two.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};

use super::{binary_version, clear, set_aside, sha256_hex, stage_file, staging_dir, trial_path, Damaged, Fetch, FileInfo, Release};

/// On macOS the app is a bundle, which Spotlight and Launchpad find, and its release file an archive of it.
pub const BUNDLE: &str = "Kairos.app";
const BUNDLE_ID: &str = "dev.obayy.kairos.app";
/// What became of the app Kairos last put here or tried to, in the install folder: one of the words below, and the version.
const NOTE: &str = ".kairos-app";
/// It was put here. When it is gone the person removed it, and it stays away.
const PLACED: &str = "placed";
/// macOS did not let Kairos replace it. It tells the person each time, so once a version has to do.
const REFUSED: &str = "refused";
/// It came whole but wrong, which the next download most likely does too.
const DAMAGED: &str = "damaged";
/// Someone may pay for every megabyte, and it is about 8.
const AFTER_DAMAGED: Duration = Duration::from_secs(24 * 3600);

fn is_bundle(target: &str) -> bool {
    target.starts_with("macos-")
}

/// The app's file in a release. One from before the app has none.
pub fn app_file(target: &str) -> String {
    if is_bundle(target) {
        format!("{BUNDLE}.tar")
    } else if target.starts_with("windows-") {
        "kairos-app.exe".into()
    } else {
        "kairos-app".into()
    }
}

/// Beside the other two, except on macOS: there kairosd runs from `~/Library/Application Support/Kairos/bin`, where nobody
/// would find an app, and `~/Applications` takes one without an administrator.
fn place(install_dir: &Path, target: &str) -> PathBuf {
    if is_bundle(target) {
        install_dir.ancestors().nth(4).unwrap_or(install_dir).join("Applications").join(BUNDLE)
    } else {
        install_dir.join(app_file(target))
    }
}

/// The program to start.
pub fn app_exe(install_dir: &Path, target: &str) -> PathBuf {
    let place = place(install_dir, target);
    if is_bundle(target) { place.join("Contents/MacOS/kairos-app") } else { place }
}

/// A missing one is fine too: there is nothing of anyone else's to replace.
fn ours(bundle: &Path) -> bool {
    is_gone(bundle) || info_has(bundle, BUNDLE_ID)
}

fn info_has(bundle: &Path, value: &str) -> bool {
    fs::read_to_string(bundle.join("Contents/Info.plist")).is_ok_and(|t| t.contains(&format!("<string>{value}</string>")))
}

/// The version of an app that can't start here is unknown, so its bytes tell.
fn is_current(install_dir: &Path, target: &str, version: &str, want: &FileInfo) -> bool {
    let exe = app_exe(install_dir, target);
    if is_bundle(target) {
        let bundle = place(install_dir, target);
        return exe.is_file() && info_has(&bundle, BUNDLE_ID) && info_has(&bundle, version);
    }
    exe.is_file()
        && match binary_version(&exe) {
            Ok(said) => said == format!("kairos-app {version}"),
            Err(_) => fs::read(&exe).is_ok_and(|b| sha256_hex(&b) == want.sha256),
        }
}

pub(super) fn is_installed(install_dir: &Path, target: &str) -> bool {
    app_exe(install_dir, target).is_file()
}

/// Leaves the app in `staging` the way it is installed.
pub(super) fn stage(staging: &Path, release: &Release, target: &str, fetch: &mut Fetch) -> Result<PathBuf> {
    let file = app_file(target);
    stage_file(staging, release, target, &file, fetch)?;
    unpacked(&staging.join(file), staging, target)
}

fn unpacked(file: &Path, staging: &Path, target: &str) -> Result<PathBuf> {
    if !is_bundle(target) {
        return Ok(file.to_path_buf());
    }
    unpack(file, staging).context(Blocked)?;
    Ok(staging.join(BUNDLE))
}

/// Only plain files and folders inside the bundle: a link could lead out of it.
#[cfg(any(target_os = "macos", test))]
fn unpack(archive: &Path, into: &Path) -> Result<()> {
    use anyhow::ensure;
    use std::path::Component;

    let mut archive = tar::Archive::new(fs::File::open(archive)?);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let kind = entry.header().entry_type();
        let inside = path.starts_with(BUNDLE) && path.components().all(|c| matches!(c, Component::Normal(_)));
        ensure!(inside && (kind.is_file() || kind.is_dir()), "{} has no place in the app's archive", path.display());
        ensure!(entry.unpack_in(into)?, "{} could not be unpacked", path.display());
    }
    ensure!(into.join(BUNDLE).join("Contents/MacOS/kairos-app").is_file(), "the app's archive has no app");
    Ok(())
}

#[cfg(not(any(target_os = "macos", test)))]
fn unpack(_: &Path, _: &Path) -> Result<()> {
    anyhow::bail!("only macOS has the app as a bundle")
}

/// Keeps the installed app as `kairos-app.old` in the install folder. A bundle moves there whole, so Spotlight doesn't find a
/// second Kairos and nothing inside an app that was opened is ever written to.
fn aside(install_dir: &Path, target: &str) -> io::Result<Option<PathBuf>> {
    let app = place(install_dir, target);
    if !is_bundle(target) {
        return set_aside(&app);
    }
    if is_gone(&app) {
        return Ok(None);
    }
    if !ours(&app) {
        return Err(io::Error::other(format!("{} is another app", app.display())));
    }
    let mut old = install_dir.join("kairos-app.old");
    if fs::remove_dir_all(&old).is_err() && old.exists() {
        old = install_dir.join(format!("kairos-app.old-{}", std::process::id()));
    }
    fs::rename(&app, &old)?;
    Ok(Some(old))
}

/// `staged` has to be on the disk the app goes to, so that it is there whole or not at all.
fn put(staged: &Path, app: &Path) -> io::Result<()> {
    if let Some(folder) = app.parent() {
        fs::create_dir_all(folder)?;
    }
    fs::rename(staged, app)
}

/// A running exe can't be deleted on Windows, but it can be renamed, and an app folder is never seen half deleted. Cleanup
/// removes what is left.
fn discard(install_dir: &Path, target: &str) -> bool {
    let app = place(install_dir, target);
    if is_gone(&app) {
        return true;
    }
    if is_bundle(target) && !ours(&app) || !is_bundle(target) && fs::remove_file(&app).is_ok() {
        return true;
    }
    let ext = if target.starts_with("windows-") { ".exe" } else { "" };
    let bad = install_dir.join(format!("kairos-app.old-bad-{}{ext}", std::process::id()));
    remove(&bad);
    let gone = fs::rename(&app, &bad).is_ok();
    remove(&bad);
    gone
}

pub(super) fn remove(path: &Path) {
    if fs::remove_file(path).is_err() {
        let _ = fs::remove_dir_all(path);
    }
}

/// Puts `staged` in place of the installed app and returns the names for the way back, app first. Without a new one the old
/// one still goes: it doesn't belong beside the new kairosd, which gets its own with `add_app`.
pub(super) fn swap(staged: Result<PathBuf>, install_dir: &Path, target: &str, version: &str) -> Option<(String, String)> {
    let app = place(install_dir, target);
    if is_gone(&app) {
        return None;
    }
    // From here until the new one is there, a missing app is Kairos's doing.
    forget_app_note(install_dir);
    let old = aside(install_dir, target).inspect_err(|e| note_refusal(install_dir, target, version, e)).ok()??;
    if staged.as_ref().is_ok_and(|s| put(s, &app).is_ok()) {
        note(install_dir, PLACED, version);
    } else {
        let _ = fs::remove_file(&app);
    }
    if let Err(e) = staged {
        note_damage(install_dir, version, &e);
    }
    let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned());
    Some((name(&app)?, name(&old)?))
}

pub(super) fn is_app(name: &str, target: &str) -> bool {
    name == if is_bundle(target) { BUNDLE.to_string() } else { app_file(target) }
}

/// An app with no version to go back to goes away: it must not be newer than kairosd.
pub(super) fn roll_back(old: Option<&Path>, install_dir: &Path, target: &str) {
    let app = place(install_dir, target);
    match noted(install_dir) {
        Some((PLACED, _)) if is_gone(&app) => return,
        // Still the one from before.
        Some((REFUSED, _)) if old.is_none() => return,
        _ => {}
    }
    if discard(install_dir, target) {
        forget_app_note(install_dir);
        if old.is_some_and(|old| put(old, &app).is_ok()) {
            note(install_dir, PLACED, "");
        }
    }
}

fn is_gone(app: &Path) -> bool {
    fs::symlink_metadata(app).is_err()
}

fn note(install_dir: &Path, what: &str, version: &str) {
    let _ = fs::write(install_dir.join(NOTE), format!("{what} {version}"));
}

fn noted(install_dir: &Path) -> Option<(&'static str, String)> {
    let text = fs::read_to_string(install_dir.join(NOTE)).ok()?;
    let (what, version) = text.split_once(' ')?;
    Some(([PLACED, REFUSED, DAMAGED].into_iter().find(|w| *w == what)?, version.into()))
}

fn note_refusal(install_dir: &Path, target: &str, version: &str, e: &io::Error) {
    if is_bundle(target) && e.kind() == io::ErrorKind::PermissionDenied {
        note(install_dir, REFUSED, version);
    }
}

fn note_damage(install_dir: &Path, version: &str, e: &anyhow::Error) {
    if e.is::<Damaged>() {
        note(install_dir, DAMAGED, version);
    }
}

/// For a person who asks for the app: it is put here again whatever happened to it.
pub fn forget_app_note(install_dir: &Path) {
    let _ = fs::remove_file(install_dir.join(NOTE));
}

/// `kairos install` put it in place.
pub fn app_placed(install_dir: &Path, version: &str) {
    note(install_dir, PLACED, version);
}

/// Whether an app that is missing or another version is left at that.
fn left_alone(install_dir: &Path, target: &str, version: &str) -> Option<App> {
    let (what, of) = noted(install_dir)?;
    let settled = match what {
        DAMAGED => {
            let since = fs::metadata(install_dir.join(NOTE)).ok()?.modified().ok()?.elapsed().ok()?;
            return (of == version && since < AFTER_DAMAGED).then_some(App::NotNow);
        }
        REFUSED if of == version => true,
        _ => is_gone(&place(install_dir, target)),
    };
    settled.then_some(App::Settled)
}

#[derive(Debug, PartialEq)]
pub enum App {
    Added,
    /// It is the right one, or stays as it is.
    Settled,
    /// This release has none for the kairosd that runs, that kairosd is still on trial, or the download was damaged.
    NotNow,
}

/// The app came whole but could not be put in place, as when an antivirus takes it. Fetching it again soon would end the same.
#[derive(Debug)]
pub struct Blocked;

impl fmt::Display for Blocked {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("kairos-app could not be put in place")
    }
}

/// Gets the app that belongs to the installed kairosd, `running`, when it is missing or another version: an updater from
/// before the app leaves it out, and so does `install` when it can't be fetched. One the person removed stays away. The caller holds the update lock.
pub fn add_app(release: &Release, target: &str, install_dir: &Path, running: &str, fetch: &mut Fetch) -> Result<App> {
    let listed = release.manifest.targets.get(target).and_then(|t| t.files.get(&app_file(target)));
    let Some(want) = listed.filter(|_| release.manifest.version == running && !trial_path(install_dir).exists()) else {
        return Ok(App::NotNow);
    };
    if is_current(install_dir, target, running, want) {
        if noted(install_dir).is_none_or(|n| n.0 != PLACED) {
            note(install_dir, PLACED, running);
        }
        return Ok(App::Settled);
    }
    if let Some(so) = left_alone(install_dir, target, running) {
        return Ok(so);
    }
    let staging = staging_dir(install_dir);
    let result = clear(&staging)
        .and_then(|()| stage(&staging, release, target, fetch))
        .and_then(|staged| replace(&staged, install_dir, target, running));
    let _ = fs::remove_dir_all(&staging);
    result.inspect_err(|e| note_damage(install_dir, running, e)).map(|()| App::Added)
}

fn replace(staged: &Path, install_dir: &Path, target: &str, version: &str) -> Result<()> {
    let app = place(install_dir, target);
    forget_app_note(install_dir);
    let old = aside(install_dir, target).inspect_err(|e| note_refusal(install_dir, target, version, e)).context(Blocked)?;
    if let Err(e) = put(staged, &app) {
        if let Some(old) = old {
            let _ = fs::rename(old, &app);
        }
        return Err(e).context(Blocked);
    }
    if let Some(old) = old {
        remove(&old);
    }
    note(install_dir, PLACED, version);
    Ok(())
}

/// What `kairos install` does with the bundle's archive next to it.
pub fn install_bundle(archive: &Path, install_dir: &Path, target: &str, version: &str) -> Result<()> {
    let staging = staging_dir(install_dir);
    let result = clear(&staging)
        .and_then(|()| unpacked(archive, &staging, target))
        .and_then(|staged| replace(&staged, install_dir, target, version));
    let _ = fs::remove_dir_all(&staging);
    result
}

/// False when a running one is still in use. Another app of the same name stays.
pub fn remove_app(install_dir: &Path, target: &str) -> bool {
    forget_app_note(install_dir);
    discard(install_dir, target)
}
