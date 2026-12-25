//! macOS asks the person before a program reads their Documents, Desktop or Downloads folder, iCloud Drive or an
//! external drive, and a no makes every read there fail with "Operation not permitted". Kairos then can't see the work
//! in a project inside it, so kairosd says what it finds the first time it looks after starting, and again when that
//! changes. Only the kind of folder leaves the computer.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use kairos_core::event::{Event, Guarded, Kind};

use crate::{now, Msg};

/// How long one look at a folder stands. A blocked one is looked at again sooner, to see the person let kairosd in.
const OPEN_FOR: Duration = Duration::from_secs(600);
const BLOCKED_FOR: Duration = Duration::from_secs(60);
const EPERM: i32 = 1;

struct Tracker {
    home: PathBuf,
    tx: Sender<Msg>,
    seen: Mutex<HashMap<Guarded, (bool, Instant)>>,
}

static TRACKER: OnceLock<Tracker> = OnceLock::new();

pub fn init(tx: Sender<Msg>) {
    if cfg!(target_os = "macos") {
        if let Some(home) = dirs::home_dir() {
            let _ = TRACKER.set(Tracker { home, tx, seen: Mutex::new(HashMap::new()) });
        }
    }
}

/// Called with a folder kairosd is about to look in for a project.
pub fn note(path: &Path) {
    let Some(t) = TRACKER.get() else { return };
    let Some((folder, top)) = guarded(&t.home, path) else { return };
    let was = {
        let Ok(mut seen) = t.seen.lock() else { return };
        let last = seen.get(&folder).copied();
        if last.is_some_and(|(blocked, at)| at.elapsed() < if blocked { BLOCKED_FOR } else { OPEN_FOR }) {
            return;
        }
        // Taken before looking, since the look can wait on macOS's question.
        seen.insert(folder, (last.is_some_and(|l| l.0), Instant::now()));
        last.map(|l| l.0)
    };
    let blocked = matches!(fs::read_dir(&top), Err(e) if e.raw_os_error() == Some(EPERM));
    if let Ok(mut seen) = t.seen.lock() {
        seen.insert(folder, (blocked, Instant::now()));
    }
    if was != Some(blocked) {
        let _ = t.tx.send(Msg::Event(Event::new(now(), None, Kind::Blocked { folder, blocked })));
    }
}

/// Whether looking at `path` can't make macOS ask the person anything: it's in no such folder, or work there let kairosd in already.
pub fn let_in(path: &Path) -> bool {
    TRACKER.get().is_none_or(|t| t.seen.lock().is_ok_and(|seen| reachable(&t.home, &seen, path)))
}

fn reachable(home: &Path, seen: &HashMap<Guarded, (bool, Instant)>, path: &Path) -> bool {
    guarded(home, path).is_none_or(|(folder, _)| seen.get(&folder).is_some_and(|(blocked, _)| !blocked))
}

/// The guarded folder `path` is in, and the folder to look at to tell whether macOS lets kairosd in.
fn guarded(home: &Path, path: &Path) -> Option<(Guarded, PathBuf)> {
    if let Ok(rel) = path.strip_prefix(home) {
        let mut parts = rel.components().map(|c| c.as_os_str());
        let first = parts.next()?;
        let folder = match first.to_str()? {
            "Documents" => Guarded::Documents,
            "Desktop" => Guarded::Desktop,
            "Downloads" => Guarded::Downloads,
            "Library" if parts.next()? == "Mobile Documents" && parts.next()? == "com~apple~CloudDocs" => {
                return Some((Guarded::Icloud, home.join("Library/Mobile Documents/com~apple~CloudDocs")));
            }
            _ => return None,
        };
        return Some((folder, home.join(first)));
    }
    let volume = path.strip_prefix("/Volumes").ok()?.components().next()?;
    Some((Guarded::Volumes, Path::new("/Volumes").join(volume)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_names_the_guarded_folder_it_is_in() {
        let home = Path::new("/Users/ada");
        let of = |p: &str| guarded(home, Path::new(p));
        assert_eq!(of("/Users/ada/Documents/game"), Some((Guarded::Documents, home.join("Documents"))));
        assert_eq!(of("/Users/ada/Documents"), Some((Guarded::Documents, home.join("Documents"))));
        assert_eq!(of("/Users/ada/Desktop/x/y"), Some((Guarded::Desktop, home.join("Desktop"))));
        assert_eq!(of("/Users/ada/Downloads/site"), Some((Guarded::Downloads, home.join("Downloads"))));
        let icloud = home.join("Library/Mobile Documents/com~apple~CloudDocs");
        assert_eq!(of("/Users/ada/Library/Mobile Documents/com~apple~CloudDocs/app"), Some((Guarded::Icloud, icloud)));
        assert_eq!(of("/Volumes/USB/proj"), Some((Guarded::Volumes, PathBuf::from("/Volumes/USB"))));
        assert_eq!(of("/Users/ada/Projects/app"), None);
        assert_eq!(of("/Users/ada/Library/Application Support/x"), None);
        assert_eq!(of("/Users/ada"), None);
        assert_eq!(of("/Users/bob/Documents/app"), None);
        assert_eq!(of("/tmp/x"), None);
    }

    #[test]
    fn a_page_is_only_looked_at_where_kairosd_was_let_in() {
        let home = Path::new("/Users/ada");
        let seen = HashMap::from([(Guarded::Documents, (false, Instant::now())), (Guarded::Desktop, (true, Instant::now()))]);
        let of = |p: &str| reachable(home, &seen, Path::new(p));
        assert!(of("/Users/ada/Projects/site/index.html") && of("/Users/ada/Documents/site/index.html"));
        assert!(!of("/Users/ada/Desktop/site/index.html"), "macOS said no");
        assert!(!of("/Users/ada/Downloads/receipt.html"), "nothing looked there yet");
    }
}
