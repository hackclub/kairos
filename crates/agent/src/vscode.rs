//! The folder a window of VS Code, or of an editor built on it, shows when it was opened from the editor itself, so that
//! no process says which one it is. The window's title names it, and the editor's `storage.json` lists every folder opened
//! since it started. Nothing read here leaves the device but the project it finds.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use kairos_core::sources::uri_path;
use serde_json::Value;

/// What a title ends with, and the editor's folder in the config folder.
const APPS: &[(&str, &str)] = &[
    ("Visual Studio Code", "Code"),
    ("Visual Studio Code - Insiders", "Code - Insiders"),
    ("Code - OSS", "Code - OSS"),
    ("VSCodium", "VSCodium"),
    ("VSCodium - Insiders", "VSCodium - Insiders"),
    ("Cursor", "Cursor"),
    ("Windsurf", "Windsurf"),
    ("Windsurf - Next", "Windsurf - Next"),
    ("Antigravity IDE", "Antigravity IDE"),
];
const LOOK_AGAIN: Duration = Duration::from_secs(3);

type Stamp = Option<(SystemTime, u64)>;

struct Store {
    /// The editor's folder in each config folder.
    roots: Vec<PathBuf>,
    looked: Instant,
    files: Vec<(PathBuf, Stamp)>,
    /// None for one that isn't on this computer.
    folders: Vec<(String, Option<PathBuf>)>,
    profiles: Vec<String>,
    own_title: bool,
}

pub fn config_dirs() -> Vec<PathBuf> {
    let home = dirs::home_dir();
    let packaged = [".var/app/com.visualstudio.code/config", ".var/app/com.vscodium.codium/config", "snap/code/current/.config"];
    dirs::config_dir().into_iter().chain(home.iter().flat_map(|h| packaged.iter().map(|p| h.join(p)))).collect()
}

/// The folders this title can mean, None for one on another machine. Only a single one is the window's.
pub fn folders(title: &str, config: &[PathBuf]) -> Vec<Option<PathBuf>> {
    static READ: Mutex<Option<Store>> = Mutex::new(None);
    let Some((shown, app)) = app(title) else { return Vec::new() };
    let roots: Vec<PathBuf> = config.iter().map(|c| c.join(app)).collect();
    let mut read = READ.lock().unwrap_or_else(|e| e.into_inner());
    if !read.as_mut().is_some_and(|s| s.roots == roots && s.holds()) {
        *read = Some(Store::read(roots));
    }
    read.as_ref().map(|s| s.named(shown)).unwrap_or_default()
}

/// Whether a title names one of these editors, so its process is worth asking where its store is.
pub fn is_titled(title: &str) -> bool {
    app(title).is_some()
}

fn app(title: &str) -> Option<(&str, &'static str)> {
    let mut title = title.trim();
    while let Some(rest) = ["[Administrator]", "[Superuser]", "[Unsupported]"].iter().find_map(|s| title.strip_suffix(s)) {
        title = rest.trim_end();
    }
    APPS.iter().find_map(|(name, folder)| Some((title.strip_suffix(name)?.strip_suffix(" - ")?, *folder)))
}

fn stamp(file: &Path) -> Stamp {
    let m = fs::metadata(file).ok()?;
    Some((m.modified().ok()?, m.len()))
}

impl Store {
    fn holds(&mut self) -> bool {
        if self.looked.elapsed() < LOOK_AGAIN {
            return true;
        }
        self.looked = Instant::now();
        self.files.iter().all(|(file, was)| stamp(file) == *was)
    }

    fn read(roots: Vec<PathBuf>) -> Store {
        let mut s = Store { roots, looked: Instant::now(), files: Vec::new(), folders: Vec::new(), profiles: Vec::new(), own_title: false };
        for user in s.roots.iter().map(|r| r.join("User")).collect::<Vec<_>>() {
            let storage = user.join("globalStorage/storage.json");
            s.files.push((storage.clone(), stamp(&storage)));
            let v: Value = fs::read(&storage).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
            for folder in v["backupWorkspaces"]["folders"].as_array().into_iter().flatten() {
                let Some(uri) = folder["folderUri"].as_str() else { continue };
                let Some(name) = uri_path(uri.trim_end_matches('/').rsplit('/').next().unwrap_or_default()) else { continue };
                let path = uri_path(uri).filter(|p| p.is_absolute());
                let entry = (name.to_string_lossy().into_owned(), path);
                if !s.folders.contains(&entry) {
                    s.folders.push(entry);
                }
            }
            s.profiles.extend(v["userDataProfiles"].as_array().into_iter().flatten().filter_map(|p| p["name"].as_str()).map(str::to_string));
            let profiles = fs::read_dir(user.join("profiles")).into_iter().flatten().flatten().map(|e| e.path());
            for settings in std::iter::once(user.clone()).chain(profiles).map(|d| d.join("settings.json")) {
                s.files.push((settings.clone(), stamp(&settings)));
                s.own_title |= match fs::read(&settings) {
                    Ok(text) => String::from_utf8_lossy(&text).contains("\"window.title\""),
                    Err(e) => e.kind() != std::io::ErrorKind::NotFound,
                };
            }
        }
        s
    }

    /// `shown` is a title without the editor's name: "main.rs - proj", "proj", or either with " - <profile>" after it.
    fn named(&self, shown: &str) -> Vec<Option<PathBuf>> {
        // With a title of the person's own, what stands where the folder does can be anything.
        if self.own_title {
            return Vec::new();
        }
        let ends = |s: &str, name: &str| s.strip_suffix(name).is_some_and(|rest| rest.is_empty() || rest.ends_with(" - ") || rest == "\u{25cf} ");
        let matching = |s: &str| self.folders.iter().filter(|(name, _)| ends(s, name)).map(|(_, path)| path.clone()).collect::<Vec<_>>();
        let mut out = matching(shown);
        for profile in &self.profiles {
            if let Some(rest) = shown.strip_suffix(profile.as_str()).and_then(|r| r.strip_suffix(" - ")) {
                // A folder named like the profile may not be what the title means.
                if !out.is_empty() {
                    out.push(None);
                }
                out.extend(matching(rest));
            }
        }
        out
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn uri(dir: &Path) -> String {
        format!("file:///{}", dir.to_string_lossy().replace('\\', "/").trim_start_matches('/').replace(' ', "%20").replace(':', "%3A"))
    }

    /// A config folder whose `app` lists these folders.
    pub fn store(config: &Path, app: &str, uris: &[String], profiles: &[&str]) {
        let dir = config.join(app).join("User/globalStorage");
        fs::create_dir_all(&dir).unwrap();
        let folders: Vec<Value> = uris.iter().map(|u| serde_json::json!({ "folderUri": u })).collect();
        let profiles: Vec<Value> = profiles.iter().map(|p| serde_json::json!({ "location": "-1a2b", "name": p })).collect();
        let v = serde_json::json!({ "backupWorkspaces": { "workspaces": [], "folders": folders, "emptyWindows": [] }, "userDataProfiles": profiles });
        fs::write(dir.join("storage.json"), v.to_string()).unwrap();
    }

    #[test]
    fn a_title_ends_with_the_editors_name() {
        assert_eq!(app("main.rs - proj - Visual Studio Code"), Some(("main.rs - proj", "Code")));
        assert_eq!(app("main.rs - proj - Visual Studio Code - Insiders [Administrator]"), Some(("main.rs - proj", "Code - Insiders")));
        assert_eq!(app("proj - VSCodium [Superuser] [Unsupported]"), Some(("proj", "VSCodium")));
        assert_eq!(app("main.rs - proj - Antigravity IDE"), Some(("main.rs - proj", "Antigravity IDE")));
        for title in ["", "Visual Studio Code", "main.rs - proj", "main.rs - proj - Zed", "proj - MyCursor"] {
            assert_eq!(app(title), None, "{title}");
        }
    }

    #[test]
    fn the_store_is_read_again_only_when_one_of_its_files_changed() {
        let config = std::env::temp_dir().join(format!("kairos-vscode-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&config);
        let (one, two) = (config.join("one"), config.join("second"));
        store(&config, "Code", &[uri(&one)], &[]);
        let mut s = Store::read(vec![config.join("Code")]);
        assert_eq!(s.named("a.rs - one"), [Some(one.clone())]);
        let earlier = Instant::now().checked_sub(LOOK_AGAIN).unwrap();
        s.looked = earlier;
        assert!(s.holds(), "nothing changed");
        assert!(s.looked > earlier, "the next look is some seconds away again");

        store(&config, "Code", &[uri(&one), uri(&two)], &[]);
        assert!(s.holds(), "not looked at again yet");
        s.looked = earlier;
        assert!(!s.holds());
        let mut s = Store::read(vec![config.join("Code")]);
        assert_eq!(s.named("a.rs - second"), [Some(two)]);

        s.looked = earlier;
        fs::write(config.join("Code/User/settings.json"), "{ \"window.title\": \"${rootName}\" }").unwrap();
        assert!(!s.holds(), "a settings file that wasn't there");
        assert!(Store::read(vec![config.join("Code")]).named("a.rs - one").is_empty());
        let _ = fs::remove_dir_all(&config);
    }
}
