//! Puts `kairos_core::wsl_editor` into the distros something holds open, so editor time counts in a VS Code window
//! connected to WSL.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use kairos_core::sources::wsl::{distro_root, windows_path};
use kairos_core::{wakatime, wsl_editor};

use crate::diag::diag;

const EVERY: Duration = Duration::from_secs(60);
const TRIES: u32 = 5;

/// Per distro and home: how often it was tried, and None once it's in.
#[derive(Default)]
struct Setup(HashMap<(String, String), Option<u32>>);

impl Setup {
    fn look(
        &mut self,
        held: &[String],
        mut homes: impl FnMut(&str) -> Vec<String>,
        uses_vscode: impl Fn(&str, &str) -> bool,
        mut install: impl FnMut(&str, &str) -> Option<i32>,
    ) {
        for distro in held {
            for home in homes(distro) {
                let tries = self.0.get(&(distro.clone(), home.clone())).copied();
                if tries.is_some_and(|t| t.is_none_or(|n| n >= TRIES)) || !uses_vscode(distro, &home) {
                    continue;
                }
                let left = match install(distro, &home) {
                    Some(0) => {
                        diag!("kairosd: VS Code in {distro} ({home}) sends editor heartbeats to Kairos from its next start");
                        None
                    }
                    code => {
                        let tried = tries.flatten().unwrap_or(0) + 1;
                        if tried == TRIES {
                            diag!("kairosd: warning: could not set up VS Code in {distro} ({home}), exit {code:?}");
                        }
                        Some(tried)
                    }
                };
                self.0.insert((distro.clone(), home), left);
            }
        }
    }
}

fn uses_vscode(distro: &str, home: &str) -> bool {
    let Some(home) = windows_path(&distro_root(distro), home) else { return false };
    [".vscode-server", ".vscode-server-insiders"].iter().any(|d| home.join(d).is_dir())
}

/// Made once, as wakatime-cli takes only a UUID for a key and the forwarder knows its callers by it.
fn token(data: &Path) -> Option<String> {
    let file = data.join(wsl_editor::TOKEN_FILE);
    if let Some(t) = std::fs::read_to_string(&file).ok().filter(|t| !t.is_empty()) {
        return Some(t);
    }
    let t = wakatime::new_key().ok()?;
    std::fs::write(&file, &t).ok()?;
    Some(t)
}

pub fn spawn(data: PathBuf) {
    if !cfg!(windows) {
        return;
    }
    let _ = thread::Builder::new().name("wsl-editor".into()).spawn(move || {
        let kairos = std::env::current_exe().ok().map(|p| p.with_file_name("kairos.exe")).filter(|p| p.is_file());
        let Some(kairos) = kairos.and_then(|p| p.to_str().map(String::from)) else { return };
        let script = wsl_editor::install_script();
        let mut setup = Setup::default();
        loop {
            // Off or given back: nothing to send to.
            if wakatime::state(&data).is_some() && !wakatime::parked(&data) {
                setup.look(&crate::wsl::held_distros(), crate::wsl::homes, uses_vscode, |distro, home| {
                    wsl_editor::run(distro, home, &script, &[&kairos, &token(&data)?]).ok()
                });
            }
            thread::sleep(EVERY);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_home_of_a_held_distro_with_vs_code_is_set_up_once() {
        let mut setup = Setup::default();
        let mut ran = Vec::new();
        let homes = |_: &str| vec!["/home/ada".to_string(), "/home/bo".to_string()];
        let vscode = |_: &str, home: &str| home == "/home/ada";
        let held = ["Ubuntu".to_string()];
        setup.look(&[], homes, vscode, |_, _| panic!("nothing holds a distro"));
        for _ in 0..3 {
            setup.look(&held, homes, vscode, |d, h| {
                ran.push(format!("{d} {h}"));
                Some(0)
            });
        }
        assert_eq!(ran, ["Ubuntu /home/ada"]);
    }

    #[test]
    fn a_setup_that_failed_is_tried_again_a_few_times() {
        let mut setup = Setup::default();
        let held = ["Ubuntu".to_string()];
        let homes = |_: &str| vec!["/root".to_string()];
        let mut tries = 0;
        for _ in 0..20 {
            setup.look(&held, homes, |_, _| true, |_, _| {
                tries += 1;
                Some(1)
            });
        }
        assert_eq!(tries, TRIES);

        let mut answers = [None, Some(1), Some(0)].into_iter();
        let mut setup = Setup::default();
        for _ in 0..5 {
            setup.look(&held, homes, |_, _| true, |_, _| answers.next().expect("done after it worked"));
        }
    }
}
