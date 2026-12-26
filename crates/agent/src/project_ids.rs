use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use kairos_core::account;
use kairos_core::event::{Event, Kind};
use kairos_core::exclude::Exclusions;
use kairos_core::project::named_after_path;
use serde::{Deserialize, Serialize};

const FILE: &str = "project-ids.json";
const MAX_ROOTS: usize = 512;

#[derive(Serialize, Deserialize)]
struct Seen {
    id: String,
    at: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link: Option<String>,
    /// Who was signed in when `link` was reported, empty for nobody. None from before 0.1.68.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    /// The ids it had before that the log doesn't say yet are this one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    was: Vec<String>,
    /// `link` isn't in the log yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unsent: bool,
}

pub struct ProjectIds {
    path: PathBuf,
    roots: HashMap<String, Seen>,
    /// The roots and what was reported of each since kairosd started, so what isn't in the log yet is reported once a run.
    told: HashSet<(String, String)>,
}

fn is_repo(id: &str) -> bool {
    id.contains('/')
}

impl ProjectIds {
    pub fn load(dir: &Path) -> ProjectIds {
        let path = dir.join(FILE);
        let mut roots: HashMap<String, Seen> = fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        // Before 0.1.68 a remote that was a Windows folder made its whole path the id, and an alias would send it again.
        roots.retain(|_, s| !s.id.contains('\\'));
        ProjectIds { path, roots, told: HashSet::new() }
    }

    /// `root`'s remote is the folder `remote`. An id made from that path is dropped without a word.
    pub fn drop_path(&mut self, root: &Path, remote: &str) {
        let key = root.to_string_lossy();
        if self.roots.get(&*key).is_some_and(|s| named_after_path(&s.id, remote)) {
            self.roots.remove(&*key);
        }
    }

    /// A repo id never gives way to a bare folder name: that only happens when the remote can't be read for a moment, or was removed.
    /// The old ids to report, again after a restart until `written` has them.
    pub fn observe(&mut self, root: &Path, id: &str, now: f64) -> Vec<String> {
        let key = root.to_string_lossy().into_owned();
        let first = self.told.insert((key.clone(), id.to_string()));
        let old = match self.roots.get_mut(&key) {
            Some(seen) if seen.id == id => {
                seen.at = now;
                return if first { seen.was.clone() } else { Vec::new() };
            }
            Some(seen) if is_repo(&seen.id) && !is_repo(id) => {
                seen.at = now;
                return Vec::new();
            }
            Some(seen) => {
                let from = std::mem::replace(&mut seen.id, id.to_string());
                seen.was.retain(|w| *w != from && w != id);
                seen.was.push(from);
                seen.was.clone()
            }
            None => {
                self.roots.insert(key, Seen { id: id.to_string(), at: now, link: None, account: None, was: Vec::new(), unsent: false });
                self.evict();
                Vec::new()
            }
        };
        self.save();
        old
    }

    /// True when no root has had `url` yet, so it's sent once, not once per look, restart or clone. Again after a restart
    /// until `written` has it, and for another account, whose uploads start at the end of the log.
    pub fn link(&mut self, root: &Path, url: &str) -> bool {
        let account = self.signed_in();
        let has = |s: &Seen| s.link.as_deref() == Some(url) && (account.is_empty() || s.account.as_ref().is_none_or(|a| *a == account));
        let sent = self.roots.values().any(has);
        let key = root.to_string_lossy().into_owned();
        // The server takes a project to be on GitHub, so that's only news about one that was somewhere else.
        let elsewhere = |id: &str| self.roots.values().any(|s| s.id == id && s.link.is_some());
        if url.starts_with("https://github.com/") && !self.roots.get(&key).is_some_and(|s| elsewhere(&s.id)) {
            return false;
        }
        let Some(seen) = self.roots.get_mut(&key) else { return false };
        let first = self.told.insert((key, url.to_string()));
        if has(seen) {
            let again = first && seen.unsent;
            if seen.account.is_none() {
                seen.account = Some(account);
                self.save();
            }
            return again;
        }
        seen.link = Some(url.to_string());
        seen.account = Some(account);
        seen.unsent = !sent;
        self.save();
        !sent
    }

    fn signed_in(&self) -> String {
        self.path.parent().and_then(account::load).map_or(String::new(), |a| format!("{}@{}", a.username, a.server))
    }

    /// `e` is in the log, so it needn't be reported again.
    pub fn written(&mut self, e: &Event) {
        for seen in self.roots.values_mut() {
            match &e.kind {
                Kind::ProjectAlias { from } if e.project.as_ref() == Some(&seen.id) => seen.was.retain(|w| w != from),
                Kind::ProjectRepo { url } if seen.link.as_ref() == Some(url) => seen.unsent = false,
                _ => {}
            }
        }
        self.save();
    }

    pub fn forget(&mut self, ex: &Exclusions) {
        let before = self.roots.len();
        self.roots.retain(|root, _| !ex.covers(Path::new(root)));
        if self.roots.len() != before {
            self.save();
        }
    }

    fn evict(&mut self) {
        while self.roots.len() > MAX_ROOTS {
            let oldest = self.roots.iter().min_by(|a, b| a.1.at.total_cmp(&b.1.at)).map(|(k, _)| k.clone());
            match oldest {
                Some(k) => self.roots.remove(&k),
                None => break,
            };
        }
    }

    fn save(&self) {
        let Ok(text) = serde_json::to_string(&self.roots) else { return };
        let tmp = self.path.with_extension("json.tmp");
        if fs::write(&tmp, text).is_ok() {
            let _ = fs::rename(&tmp, &self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kairos-ids-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_root_that_gains_a_remote_or_is_renamed_reports_its_old_id_once() {
        let dir = tmp("rename");
        let root = Path::new("/home/ada/Projects/game");
        let mut ids = ProjectIds::load(&dir);
        assert!(ids.observe(root, "game", 1.0).is_empty());
        assert!(ids.observe(root, "game", 2.0).is_empty());
        assert_eq!(ids.observe(root, "ada/game", 3.0), ["game"]);
        assert!(ids.observe(root, "ada/game", 4.0).is_empty());
        ids.written(&alias("game", "ada/game"));
        assert_eq!(ids.observe(root, "ada/space-game", 5.0), ["ada/game"]);
        let _ = fs::remove_dir_all(&dir);
    }

    fn alias(from: &str, to: &str) -> Event {
        Event::new(1.0, Some(to.into()), Kind::ProjectAlias { from: from.into() })
    }

    #[test]
    fn what_did_not_reach_the_log_is_reported_again_after_a_restart() {
        let dir = tmp("owed");
        let (root, url) = (Path::new("/p/game"), "https://gitlab.com/ada/game");
        let mut ids = ProjectIds::load(&dir);
        ids.observe(root, "game", 1.0);
        assert_eq!(ids.observe(root, "ada/game", 2.0), ["game"]);
        assert!(ids.link(root, url));

        let mut ids = ProjectIds::load(&dir);
        assert_eq!(ids.observe(root, "ada/game", 3.0), ["game"]);
        assert!(ids.link(root, url));
        assert!(ids.observe(root, "ada/game", 4.0).is_empty() && !ids.link(root, url), "once a run");
        ids.written(&alias("game", "ada/game"));
        ids.written(&Event::new(1.0, Some("ada/game".into()), Kind::ProjectRepo { url: url.into() }));

        let mut ids = ProjectIds::load(&dir);
        assert!(ids.observe(root, "ada/game", 5.0).is_empty() && !ids.link(root, url));
        assert_eq!(ids.observe(root, "ada/other", 6.0), ["ada/game"]);
        assert_eq!(ids.observe(root, "ada/game", 7.0), ["ada/other"], "back to the name it had");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_repo_id_never_falls_back_to_the_folder_name() {
        let dir = tmp("fallback");
        let root = Path::new("/home/ada/Projects/game");
        let mut ids = ProjectIds::load(&dir);
        ids.observe(root, "ada/game", 1.0);
        assert!(ids.observe(root, "game", 2.0).is_empty());
        assert!(ids.observe(root, "ada/game", 3.0).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ids_survive_a_restart_and_roots_are_kept_apart() {
        let dir = tmp("restart");
        let (a, b) = (Path::new("/p/a"), Path::new("/p/b"));
        let mut ids = ProjectIds::load(&dir);
        ids.observe(a, "a", 1.0);
        ids.observe(b, "b", 1.0);
        let mut ids = ProjectIds::load(&dir);
        assert_eq!(ids.observe(a, "ada/a", 2.0), ["a"]);
        assert!(ids.observe(b, "b", 2.0).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_link_is_new_once_across_looks_restarts_and_clones() {
        let dir = tmp("link");
        let (a, b) = (Path::new("/p/a"), Path::new("/p/b"));
        let (gitlab, codeberg) = ("https://gitlab.com/ada/game", "https://codeberg.org/ada/game");
        let mut ids = ProjectIds::load(&dir);
        assert!(!ids.link(a, gitlab), "a root nothing observed");
        ids.observe(a, "ada/game", 1.0);
        assert!(ids.link(a, gitlab));
        assert!(!ids.link(a, gitlab));
        ids.written(&Event::new(1.0, Some("ada/game".into()), Kind::ProjectRepo { url: gitlab.into() }));
        let mut ids = ProjectIds::load(&dir);
        assert!(!ids.link(a, gitlab), "not again after a restart");
        ids.observe(b, "ada/game", 2.0);
        assert!(!ids.link(b, gitlab), "nor for another clone");
        assert!(ids.link(a, codeberg), "it moved");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn another_account_gets_the_address_too_and_the_same_one_doesnt_again() {
        let dir = tmp("accounts");
        let sign_in = |name: &str, token: &str| {
            account::save(&dir, &account::Account { server: "https://k.example".into(), token: token.into(), username: name.into() }).unwrap();
        };
        let (a, b, url) = (Path::new("/p/a"), Path::new("/p/b"), "https://gitlab.com/ada/game");
        let old = serde_json::json!({ "/p/a": { "id": "ada/game", "at": 1.0, "link": url }, "/p/b": { "id": "ada/game", "at": 1.0, "link": url } });
        fs::write(dir.join(FILE), old.to_string()).unwrap();
        sign_in("ada", "t1");
        let mut ids = ProjectIds::load(&dir);
        assert!(!ids.link(a, url) && !ids.link(b, url), "sent by an earlier version");
        sign_in("ada", "t2");
        assert!(!ids.link(a, url), "the same account again");
        account::remove(&dir).unwrap();
        assert!(!ids.link(a, url), "signed out");

        sign_in("bea", "t3");
        let mut ids = ProjectIds::load(&dir);
        assert!(ids.link(a, url));
        assert!(!ids.link(a, url) && !ids.link(b, url), "once");
        ids.written(&Event::new(1.0, Some("ada/game".into()), Kind::ProjectRepo { url: url.into() }));
        assert!(!ProjectIds::load(&dir).link(a, url), "nor after a restart");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn github_is_only_reported_for_a_project_that_was_somewhere_else() {
        let dir = tmp("to-github");
        let (a, b, c) = (Path::new("/p/a"), Path::new("/p/b"), Path::new("/p/c"));
        let (gitlab, github) = ("https://gitlab.com/ada/game", "https://github.com/ada/game");
        let mut ids = ProjectIds::load(&dir);
        ids.observe(c, "ada/site", 1.0);
        assert!(!ids.link(c, "https://github.com/ada/site"), "always was");
        ids.observe(a, "ada/game", 1.0);
        assert!(ids.link(a, gitlab));
        assert!(ids.link(a, github), "the same name, moved");
        ids.written(&Event::new(1.0, Some("ada/game".into()), Kind::ProjectRepo { url: github.into() }));
        let mut ids = ProjectIds::load(&dir);
        assert!(!ids.link(a, github), "once");
        assert!(ids.link(a, gitlab), "and back");
        ids.observe(b, "ada/game", 2.0);
        assert!(ids.link(b, github), "cloned again from where it is now");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_least_recently_seen_roots_are_forgotten_first() {
        let dir = tmp("evict");
        let mut ids = ProjectIds::load(&dir);
        for i in 0..MAX_ROOTS + 1 {
            ids.observe(Path::new(&format!("/p/{i}")), &format!("p{i}"), i as f64);
        }
        assert_eq!(ids.roots.len(), MAX_ROOTS);
        assert!(!ids.roots.contains_key("/p/0"));
        let _ = fs::remove_dir_all(&dir);
    }
}
