use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use kairos_core::godot::{self, Outcome};

use crate::diag::diag;

const READY_RETRY: Duration = Duration::from_secs(30);

enum Cmd {
    Saw(PathBuf),
    SetEnabled(bool),
    #[cfg(test)]
    Sync(Sender<()>),
}

#[derive(Clone)]
pub struct Handle {
    tx: Sender<Cmd>,
}

impl Handle {
    pub fn saw(&self, dir: PathBuf) {
        let _ = self.tx.send(Cmd::Saw(dir));
    }

    pub fn set_enabled(&self, on: bool) {
        let _ = self.tx.send(Cmd::SetEnabled(on));
    }

    #[cfg(test)]
    pub fn flush(&self) {
        let (tx, rx) = mpsc::channel();
        if self.tx.send(Cmd::Sync(tx)).is_ok() {
            let _ = rx.recv();
        }
    }
}

pub fn spawn(data: PathBuf) -> Handle {
    spawn_with(data, Box::new(godot::ready))
}

fn spawn_with(data: PathBuf, ready_check: Box<dyn Fn(&Path) -> bool + Send>) -> Handle {
    let (tx, rx) = mpsc::channel();
    let _ = thread::Builder::new().name("godot-addon".into()).spawn(move || run(data, rx, ready_check));
    Handle { tx }
}

struct Worker {
    data: PathBuf,
    on: bool,
    handled: HashSet<PathBuf>,
    not_ready_at: Option<Instant>,
    ready_check: Box<dyn Fn(&Path) -> bool + Send>,
}

impl Worker {
    fn new(data: PathBuf, ready_check: Box<dyn Fn(&Path) -> bool + Send>) -> Self {
        let on = godot::enabled(&data);
        if !on && !godot::load(&data).is_empty() {
            let _ = godot::remove_all(&data);
        }
        Self { data, on, handled: HashSet::new(), not_ready_at: None, ready_check }
    }

    fn saw(&mut self, dir: PathBuf) {
        if !self.on || self.handled.contains(&dir) {
            return;
        }
        if self.not_ready_at.is_some_and(|at| at.elapsed() < READY_RETRY) {
            return;
        }
        if !(self.ready_check)(&self.data) {
            self.not_ready_at = Some(Instant::now());
            return;
        }
        self.not_ready_at = None;
        match godot::ensure_addon(&self.data, &dir) {
            Ok(Outcome::Added) => {
                diag!("kairosd: added Godot Super-Wakatime to {} (starts next time Godot opens it)", dir.display());
                self.handled.insert(dir);
            }
            Ok(Outcome::AlreadyThere | Outcome::AlreadyRecorded) => {
                self.handled.insert(dir);
            }
            Ok(Outcome::Unparseable) => {
                diag!("kairosd: skipped {} (project.godot is not a Godot 4 config Kairos can edit safely)", dir.display());
                self.handled.insert(dir);
            }
            Ok(Outcome::Skipped) => {}
            Err(e) => {
                diag!("kairosd: could not add Godot Super-Wakatime to {}: {e:#}", dir.display());
                self.handled.insert(dir);
            }
        }
    }

    fn set_enabled(&mut self, on: bool) {
        godot::set_enabled(&self.data, on);
        if !on {
            self.on = false;
            self.handled.clear();
            self.not_ready_at = None;
            if !godot::load(&self.data).is_empty() {
                if godot::remove_all(&self.data) {
                    diag!("kairosd: removed Godot Super-Wakatime from projects Kairos added it to (setting turned off)");
                } else {
                    diag!("kairosd: could not remove Godot Super-Wakatime from every project Kairos added it to");
                }
            }
        } else if !self.on {
            self.on = true;
            self.handled.clear();
            self.not_ready_at = None;
        }
    }
}

fn run(data: PathBuf, rx: Receiver<Cmd>, ready_check: Box<dyn Fn(&Path) -> bool + Send>) {
    let mut worker = Worker::new(data, ready_check);
    while let Ok(cmd) = rx.recv() {
        match cmd {
            Cmd::Saw(dir) => worker.saw(dir),
            Cmd::SetEnabled(on) => worker.set_enabled(on),
            #[cfg(test)]
            Cmd::Sync(done) => {
                let _ = done.send(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    const PROJECT: &str = "config_version=5\n\n[application]\n\nconfig/name=\"Game\"\n";

    struct Temp(PathBuf);

    impl Temp {
        fn new(tag: &str) -> Temp {
            let dir = std::env::temp_dir().join(format!("kairos-agent-godot-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Temp(dir)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn off_removes_only_kairos_added_addons_and_on_adds_again() {
        let t = Temp::new("toggle");
        let data = t.0.join("data");
        let managed = t.0.join("managed");
        let manual = t.0.join("manual");
        let unseen = t.0.join("unseen");
        for dir in [&managed, &manual, &unseen] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("project.godot"), PROJECT).unwrap();
        }
        fs::create_dir_all(manual.join("addons").join(godot::ADDON_DIR)).unwrap();
        fs::write(manual.join("addons").join(godot::ADDON_DIR).join("plugin.cfg"), "mine").unwrap();

        let h = spawn_with(data.clone(), Box::new(|_| true));
        assert!(godot::enabled(&data), "default is on");

        h.saw(managed.clone());
        h.saw(manual.clone());
        h.flush();
        assert!(managed.join("addons").join(godot::ADDON_DIR).is_dir());
        assert!(fs::read_to_string(managed.join("project.godot")).unwrap().contains(godot::PLUGIN_CFG));
        assert_eq!(fs::read_to_string(manual.join("addons").join(godot::ADDON_DIR).join("plugin.cfg")).unwrap(), "mine");

        // Turn off: removes Kairos-added addon, leaves manual addon untouched, ignores new projects.
        h.set_enabled(false);
        h.saw(unseen.clone());
        h.flush();
        assert!(!godot::enabled(&data));
        assert!(!managed.join("addons").exists());
        assert_eq!(fs::read_to_string(managed.join("project.godot")).unwrap(), PROJECT);
        assert!(godot::load(&data).is_empty());
        assert_eq!(fs::read_to_string(manual.join("addons").join(godot::ADDON_DIR).join("plugin.cfg")).unwrap(), "mine");
        assert!(!unseen.join("addons").exists());

        // Turn back on: next time Godot is seen on managed, it adds the addon again.
        h.set_enabled(true);
        h.saw(managed.clone());
        h.flush();
        assert!(godot::enabled(&data));
        assert!(managed.join("addons").join(godot::ADDON_DIR).is_dir());
        assert!(fs::read_to_string(managed.join("project.godot")).unwrap().contains(godot::PLUGIN_CFG));
    }
}
