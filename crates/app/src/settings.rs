//! The Settings tab. What kairosd and the kairos command already know how to do is left to them.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use kairos_core::{account, exclude, paths};
use slint::{ComponentHandle, Timer, Weak};

use crate::api::{Api, Status};
use crate::{now, view, window, App};

/// kairosd asks for a newer version every 20 minutes or so.
const FRESH: f64 = 3600.0;
/// A folder window nobody could have closed yet never opened.
const AT_ONCE: Duration = Duration::from_millis(300);
const COPIED: Duration = Duration::from_secs(4);

thread_local! {
    static COPY_AGAIN: Timer = Timer::default();
    static FOLDERS: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
}

/// The `kairos login` that waits for the browser.
static SIGNING_IN: Mutex<Option<Child>> = Mutex::new(None);

/// The installed kairos command, or while developing the one next to this.
fn kairos(args: &[&str]) -> Option<Command> {
    let name = if cfg!(windows) { "kairos.exe" } else { "kairos" };
    let installed = paths::install_dir().map(|d| d.join(name)).filter(|p| p.is_file());
    let path = installed.or_else(|| Some(std::env::current_exe().ok()?.with_file_name(name)))?;
    let mut cmd = Command::new(path);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000); // CREATE_NO_WINDOW
    Some(cmd)
}

fn says(args: &[&str]) -> Option<String> {
    let out = kairos(args)?.stdout(Stdio::piped()).output().ok().filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn wire(app: &App) {
    let weak = app.as_weak();
    let on = |f: fn(Weak<App>)| {
        let weak = weak.clone();
        move || f(weak.clone())
    };
    app.on_settings_opened(on(|w| {
        load(w.clone());
        load_at_login(w, "");
    }));
    app.on_add_folder(on(add_folder));
    app.on_copy_report(on(copy_report));
    app.on_sign_in(on(sign_in));
    app.on_start_kairos(on(start));
    app.on_sign_out(on(sign_out));
    app.on_remove_folder({
        let weak = weak.clone();
        move |i| {
            let Some(folder) = FOLDERS.with_borrow(|f| f.get(i as usize).cloned()) else { return };
            if let Some(app) = weak.upgrade() {
                app.set_folder_trouble(exclude::remove(&paths::data_dir(), &folder).err().map_or_else(String::new, |e| format!("{e:#}")).into());
                show_folders(&app);
            }
        }
    });
    app.on_set_at_login({
        let weak = weak.clone();
        move |on| {
            let weak = weak.clone();
            thread::spawn(move || {
                let done = says(&["autostart", if on { "on" } else { "off" }]).is_some();
                load_at_login(weak, if done { "" } else { "That didn't work. Try again." });
            });
        }
    });
}

pub fn load(weak: Weak<App>) {
    thread::spawn(move || {
        let status = Api::new().and_then(|a| a.status()).ok();
        let _ = weak.upgrade_in_event_loop(move |app| show(&app, status.as_ref()));
    });
}

fn show(app: &App, status: Option<&Status>) {
    let acct = account::load(&paths::data_dir());
    let acct = acct.filter(|_| !status.is_some_and(|s| s.token_rejected));
    app.set_site(acct.as_ref().map_or_else(String::new, |a| settings_page(&a.server)).into());
    app.set_user(acct.map_or_else(String::new, |a| a.username).into());
    if status.is_some() || !window::starting_again() {
        app.set_version(status.map_or(env!("CARGO_PKG_VERSION"), |s| &s.version).into());
        app.set_version_note(status.map_or_else(String::new, |s| version_note(s, now())).into());
    }
    show_folders(app);
}

fn settings_page(server: &str) -> String {
    let web = server.starts_with("https://") || server.starts_with("http://");
    if web { format!("{}/settings", server.trim_end_matches('/')) } else { String::new() }
}

/// Empty while it isn't known.
fn version_note(s: &Status, now: f64) -> String {
    match &s.update {
        Some(u) => u.chars().take(1).flat_map(char::to_uppercase).chain(u.chars().skip(1)).collect(),
        None if s.newest_at.is_some_and(|t| now - t < FRESH) => "Up to date".into(),
        None => String::new(),
    }
}

fn show_folders(app: &App) {
    let folders = match exclude::load(&paths::data_dir()) {
        Ok(e) => e.roots,
        Err(e) => return app.set_folder_trouble(format!("{e:#}").into()),
    };
    // Setting the same list again would drop the focus from its buttons.
    if FOLDERS.with_borrow(|f| *f == folders) {
        return;
    }
    let home = dirs::home_dir().filter(|_| !cfg!(windows));
    app.set_folders(view::model(folders.iter().map(|f| shown(f, home.as_deref()).into()).collect()));
    FOLDERS.set(folders);
}

fn shown(folder: &Path, home: Option<&Path>) -> String {
    match home.and_then(|h| folder.strip_prefix(h).ok()) {
        Some(rest) => format!("~/{}", rest.display()),
        None => folder.display().to_string(),
    }
}

fn add_folder(weak: Weak<App>) {
    let Some(app) = weak.upgrade() else { return };
    app.set_folder_trouble("".into());
    app.set_picking(true);
    let asked = Instant::now();
    let picked = rfd::AsyncFileDialog::new().set_title("Pick a folder Kairos should skip").set_parent(&app.window().window_handle()).pick_folder();
    let waiting = slint::spawn_local(async move {
        let picked = picked.await;
        let Some(app) = weak.upgrade() else { return };
        app.set_picking(false);
        let trouble = match picked {
            Some(folder) => exclude::add(&paths::data_dir(), folder.path()).err().map(|e| format!("{e:#}")),
            None => (asked.elapsed() < AT_ONCE).then(|| "Couldn't open a folder window here. In a terminal, run kairos exclude in the folder instead.".into()),
        };
        app.set_folder_trouble(trouble.unwrap_or_default().into());
        show_folders(&app);
    });
    if waiting.is_err() {
        app.set_picking(false);
    }
}

/// `trouble` is what went wrong with changing it.
fn load_at_login(weak: Weak<App>, trouble: &'static str) {
    thread::spawn(move || {
        let on = says(&["autostart"]);
        let _ = weak.upgrade_in_event_loop(move |app| {
            app.set_at_login_known(on.is_some());
            app.set_at_login(on.as_deref() == Some("on"));
            app.set_at_login_trouble(trouble.into());
        });
    });
}

fn copy_report(weak: Weak<App>) {
    if let Some(app) = weak.upgrade() {
        app.set_copy_label("Getting it…".into());
    }
    thread::spawn(move || {
        let report = says(&["doctor"]).filter(|r| !r.is_empty());
        let _ = weak.upgrade_in_event_loop(move |app| {
            app.set_copy_label(if report.is_some() { "Copied" } else { "Didn't work" }.into());
            if let Some(report) = report {
                app.set_report(report.into());
                app.invoke_put_on_clipboard();
                app.set_report("".into());
            }
            let weak = app.as_weak();
            COPY_AGAIN.with(|t| {
                t.start(slint::TimerMode::SingleShot, COPIED, move || {
                    if let Some(app) = weak.upgrade() {
                        app.set_copy_label("".into());
                    }
                })
            });
        });
    });
}

fn waiting() -> std::sync::MutexGuard<'static, Option<Child>> {
    SIGNING_IN.lock().unwrap_or_else(|e| e.into_inner())
}

/// Clicked again, it starts over: the page may have been closed.
fn sign_in(weak: Weak<App>) {
    let Some(app) = weak.upgrade() else { return };
    let Some(Ok(child)) = kairos(&["login"]).map(|mut c| c.spawn()) else {
        return app.set_sign_in_note("Signing in didn't start. Try the Kairos icon instead.".into());
    };
    let id = child.id();
    if let Some(mut before) = waiting().replace(child) {
        let _ = before.kill();
        let _ = before.wait();
    }
    app.set_sign_in_note("Finish in your browser. If it didn't open, click again.".into());
    thread::spawn(move || {
        let worked = loop {
            thread::sleep(Duration::from_millis(250));
            let mut waiting = waiting();
            // Another click took over.
            let Some(child) = waiting.as_mut().filter(|c| c.id() == id) else { return };
            match child.try_wait() {
                Ok(None) => {}
                done => {
                    *waiting = None;
                    break matches!(done, Ok(Some(s)) if s.success());
                }
            }
        };
        let _ = weak.upgrade_in_event_loop(move |app| {
            app.set_sign_in_note(if worked { "" } else { "Signing in didn't finish. Try again." }.into());
            load(app.as_weak());
        });
    });
}

/// The command does it, so it still tells the site when the window is closed right after.
fn sign_out(weak: Weak<App>) {
    let started = kairos(&["logout"]).and_then(|mut c| c.spawn().ok());
    thread::spawn(move || {
        let mut left = started.and_then(|mut c| c.wait().ok()).is_some_and(|s| s.success());
        left &= account::load(&paths::data_dir()).is_none();
        let _ = weak.upgrade_in_event_loop(move |app| {
            app.set_sign_out_trouble(if left { "" } else { "That didn't work. Try again." }.into());
            load(app.as_weak());
        });
    });
}

fn start(weak: Weak<App>) {
    if let Some(app) = weak.upgrade() {
        app.set_starting(true);
    }
    thread::spawn(move || {
        says(&["start"]);
        let _ = weak.upgrade_in_event_loop(|app| {
            app.set_starting(false);
            window::load_status(app.as_weak());
            load(app.as_weak());
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_only_says_up_to_date_when_the_server_said_so_lately() {
        let mut s = Status::default();
        assert_eq!(version_note(&s, 10_000.0), "");
        s.newest_at = Some(9_000.0);
        assert_eq!(version_note(&s, 10_000.0), "Up to date");
        assert_eq!(version_note(&s, 9_000.0 + FRESH), "");
        s.update = Some("installing 0.1.67".into());
        assert_eq!(version_note(&s, 10_000.0), "Installing 0.1.67");
    }

    #[test]
    fn folders_inside_the_home_folder_are_shown_from_there() {
        let home = Path::new("/home/ada");
        assert_eq!(shown(Path::new("/home/ada/school"), Some(home)), "~/school");
        assert_eq!(shown(Path::new("/home/adam/school"), Some(home)), "/home/adam/school");
        assert_eq!(shown(Path::new("/srv/x"), None), "/srv/x");
    }

    #[test]
    fn only_a_web_address_is_opened() {
        assert_eq!(settings_page("https://kairos.hackclub.com/"), "https://kairos.hackclub.com/settings");
        assert_eq!(settings_page("file:///etc"), "");
    }
}
