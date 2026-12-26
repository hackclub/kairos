use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::credit::Renames;
use crate::event::{Event, Kind};
use crate::remote::home_of;

#[derive(Debug, Clone, PartialEq)]
pub struct Project {
    pub id: String,
    pub root: PathBuf,
}

pub const MARKERS: &[&str] = &[
    "Cargo.toml", "package.json", "pyproject.toml", "go.mod", "deno.json", "build.gradle", "build.gradle.kts",
    "pom.xml", "Gemfile", "composer.json", "project.godot", "CMakeLists.txt", "Makefile", ".magicbox",
];
// Compared ignoring case. The JetBrains IDEs and Android Studio each keep projects in a folder of their own in home.
const CODE_DIRS: &[&str] = &[
    "projects", "code", "src", "dev", "repos", "magicbox", "active", "developer", "arduino", "unreal projects",
    "pycharmprojects", "ideaprojects", "webstormprojects", "clionprojects", "golandprojects", "rustroverprojects",
    "phpstormprojects", "riderprojects", "rubymineprojects", "androidstudioprojects", "netbeansprojects",
];
const MAX_EDITOR_FOLDERS: usize = 512;
const DAY: f64 = 86400.0;
const FORGET_EDITOR_FOLDER_SECS: f64 = 30.0 * DAY;

pub fn project_of(path: &Path) -> Option<Project> {
    if let Some(home) = home_of(path) {
        return project_in(path, Some(&home), |_| None);
    }
    let open = |start: &Path| EDITOR.lock().ok().and_then(|e| opened_in_editor(start, e.open(unix_now())));
    project_in(path, dirs::home_dir().as_deref(), open)
}

/// `project_of` from git and project files alone, leaving out the folders editors have open.
pub fn project_from_files(path: &Path) -> Option<Project> {
    project_in(path, home_of(path).or_else(dirs::home_dir).as_deref(), |_| None)
}

// Git first, then a project marker file, then the deeper of a folder an editor has open and a folder right inside a code
// folder.
fn project_in(path: &Path, home: Option<&Path>, open: impl Fn(&Path) -> Option<Project>) -> Option<Project> {
    let start = if path.is_file() { path.parent()? } else { path };
    // A home folder kept in git (dotfiles) is no project, and the folders in it are as if it weren't.
    let root = start.ancestors().take_while(|a| !home.is_some_and(|h| same_path(a, h))).find(|a| a.join(".git").exists());
    let Some(root) = root else {
        let plain = home.and_then(|h| folder_project(start, h));
        if let Some((p, true)) = plain {
            return Some(p);
        }
        let open = open(start);
        // Inside a folder the editor has open, a code folder's subfolder (mygame/src/utils) is part of it. It wins only when
        // the open folder is that code folder (~/Projects open, a project in it).
        let plain = plain.map(|(p, _)| p).filter(|p| open.as_ref().is_none_or(|o| !under(&p.root, &o.root) || p.root.parent().is_some_and(|up| same_path(up, &o.root))));
        return open.into_iter().chain(plain).max_by_key(|p| p.root.components().count());
    };
    let id = git_config(root)
        .and_then(|c| fs::read_to_string(c).ok())
        .and_then(|c| origin_url(&c))
        .and_then(|u| normalize_remote(&u))
        .or_else(|| root.file_name().map(|n| n.to_string_lossy().into_owned()))?;
    Some(Project { id, root: root.to_path_buf() })
}

/// Tools that install as a git clone (nvm in ~/.nvm, Homebrew in /opt/homebrew, pyenv, asdf) are projects to git, and
/// every program they install sits inside one. A project the person works on is under home with no hidden folder on the way.
pub fn own_folder(root: &Path) -> bool {
    if let Some(home) = home_of(root) {
        return in_home(root, &home);
    }
    dirs::home_dir().is_some_and(|home| in_home(root, &home) || home.canonicalize().is_ok_and(|real| in_home(root, &real)))
}

fn in_home(root: &Path, home: &Path) -> bool {
    rest_under(root, home).is_some_and(|rel| !rel.components().any(|c| c.as_os_str().to_string_lossy().starts_with('.')))
}

/// Where a tool keeps its own files: a hidden folder in home (plugins, version managers), the temp folders a runner like bunx
/// downloads into, the OS's install folders. A program that runs from there sits in a git checkout it never asked to be a project.
/// Real projects also live outside home (D:\code, /Volumes/USB, /mnt/data), so being outside home is not enough to call it a tool folder.
pub fn tool_folder(root: &Path) -> bool {
    if let Some(home) = home_of(root) {
        return !in_home(root, &home);
    }
    let mut homes = Vec::new();
    let temp = std::env::temp_dir();
    let mut roots: Vec<PathBuf> = temp.canonicalize().into_iter().collect();
    roots.push(temp);
    if let Some(home) = dirs::home_dir() {
        homes.extend(home.canonicalize());
        homes.push(home);
    }
    #[cfg(windows)]
    {
        roots.extend(homes.iter().map(|h| h.join("AppData")));
        roots.extend(["ProgramFiles", "ProgramFiles(x86)"].iter().filter_map(|v| std::env::var_os(v)).map(PathBuf::from));
    }
    #[cfg(unix)]
    roots.extend(
        ["/tmp", "/var/tmp", "/private/tmp", "/private/var/folders", "/opt", "/usr", "/Library", "/System", "/nix", "/snap"].map(PathBuf::from),
    );
    tool_folder_in(root, &homes, &roots)
}

fn tool_folder_in(root: &Path, homes: &[PathBuf], roots: &[PathBuf]) -> bool {
    homes.iter().any(|h| under(root, h) && !in_home(root, h)) || roots.iter().any(|b| under(root, b))
}

fn under(root: &Path, base: &Path) -> bool {
    rest_under(root, base).is_some()
}

fn same_path(a: &Path, b: &Path) -> bool {
    under(a, b) && under(b, a)
}

fn rest_under(path: &Path, base: &Path) -> Option<PathBuf> {
    let rest = strip_base(path, base, cfg!(windows));
    #[cfg(unix)]
    let rest = rest.or_else(|| strip_other_case(path, base));
    rest
}

// macOS disks usually ignore case, but not always, so another spelling counts only when the disk says it's the same folder.
#[cfg(unix)]
fn strip_other_case(path: &Path, base: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let mut rest = path.components();
    let lower = |c: std::path::Component| c.as_os_str().to_string_lossy().to_lowercase();
    let head: PathBuf = base.components().map(|b| rest.next().filter(|p| lower(*p) == lower(b))).collect::<Option<_>>()?;
    let file = |p: &Path| fs::metadata(p).ok().map(|m| (m.dev(), m.ino()));
    (file(&head)? == file(base)?).then(|| rest.as_path().to_path_buf())
}

// The part of `path` after `base`, whole components only, in `path`'s own casing. With `windows` set, case is ignored
// (ASCII only), / and \ are alike, and a \\?\ or \\?\UNC\ prefix is dropped.
// uri_path gives c:/users/x, home_dir gives C:\Users\x and canonicalize gives \\?\C:\Users\x for one folder.
fn strip_base(path: &Path, base: &Path, windows: bool) -> Option<PathBuf> {
    if !windows {
        return path.strip_prefix(base).ok().map(Path::to_path_buf);
    }
    let (path, base) = (windows_parts(path), windows_parts(base));
    let rest = path.get(base.len()..)?;
    base.iter().zip(&path).all(|(b, p)| b.eq_ignore_ascii_case(p)).then(|| rest.iter().collect())
}

fn windows_parts(path: &Path) -> Vec<String> {
    let text = path.to_string_lossy();
    let (unc, rest) = match (text.strip_prefix(r"\\?\UNC\"), text.strip_prefix(r"\\?\")) {
        (Some(rest), _) => (true, rest),
        (None, Some(rest)) => (false, rest),
        _ => (text.starts_with(r"\\") || text.starts_with("//"), &*text),
    };
    let names = rest.split(['/', '\\']).filter(|n| !n.is_empty() && *n != ".");
    unc.then(|| r"\\".to_string()).into_iter().chain(names.map(String::from)).collect()
}

pub fn git_config(root: &Path) -> Option<PathBuf> {
    let dot = root.join(".git");
    if dot.is_dir() {
        return Some(dot.join("config"));
    }
    let text = fs::read_to_string(&dot).ok()?;
    let gitdir = root.join(text.trim().strip_prefix("gitdir:")?.trim());
    match fs::read_to_string(gitdir.join("commondir")) {
        Ok(c) => Some(gitdir.join(c.trim()).join("config")),
        Err(_) => Some(gitdir.join("config")),
    }
}

// No git: the topmost folder under home with a project marker file (true), else the direct child of a code folder like
// ~/Projects (false).
fn folder_project(start: &Path, home: &Path) -> Option<(Project, bool)> {
    let rel = rest_under(start, home)?;
    if rel.components().any(|c| c.as_os_str().to_string_lossy().starts_with('.')) {
        return None;
    }
    let apps = app_files(&rel, cfg!(target_os = "macos"));
    let mut cur = home.to_path_buf();
    let mut fallback = None;
    let mut parent_is_code_dir = false;
    for comp in rel.components() {
        cur.push(comp);
        let name = comp.as_os_str().to_string_lossy();
        if MARKERS.iter().any(|m| cur.join(m).exists()) {
            return Some((Project { id: name.into_owned(), root: cur }, true));
        }
        if parent_is_code_dir && fallback.is_none() {
            fallback = Some(Project { id: name.to_string(), root: cur.clone() });
        }
        parent_is_code_dir = !apps && code_dir(&name);
    }
    fallback.map(|p| (p, false))
}

// Apps keep their own files in AppData (VS Code's settings are in AppData\Roaming\Code) and on macOS in ~/Library (Xcode
// builds into ~/Library/Developer), so no code folder there holds projects. iCloud Drive and the synced folders in
// ~/Library are the person's own.
fn app_files(rel: &Path, macos: bool) -> bool {
    let mut parts = rel.components().map(|c| c.as_os_str().to_string_lossy());
    match parts.next() {
        Some(first) if first.eq_ignore_ascii_case("AppData") => true,
        Some(first) if macos && first == "Library" => !matches!(parts.next().as_deref(), Some("Mobile Documents" | "CloudStorage")),
        _ => false,
    }
}

fn code_dir(name: &str) -> bool {
    CODE_DIRS.iter().any(|d| d.eq_ignore_ascii_case(name))
}

// The deepest folder an editor has open that holds `start`: WakaTime names a project with no git after it.
fn opened_in_editor<'a>(start: &Path, open: impl IntoIterator<Item = &'a PathBuf>) -> Option<Project> {
    let root = open.into_iter().filter(|f| under(start, f)).max_by_key(|f| f.components().count())?;
    Some(Project { id: root.file_name()?.to_string_lossy().into_owned(), root: root.clone() })
}

/// The folders people have open in their editors, as the WakaTime plugins report them, with when each was last seen (to the
/// day), kept on disk so the projects they name outlast a restart. One not seen for 30 days is forgotten.
struct EditorFolders {
    path: Option<PathBuf>,
    seen: Vec<(PathBuf, f64)>,
    changed: bool,
}

impl EditorFolders {
    fn open(&self, now: f64) -> impl Iterator<Item = &PathBuf> {
        self.seen.iter().filter(move |(_, at)| now - at < FORGET_EDITOR_FOLDER_SECS).map(|(f, _)| f)
    }
}

static EDITOR: Mutex<EditorFolders> = Mutex::new(EditorFolders { path: None, seen: Vec::new(), changed: false });
static EDITOR_VERSION: AtomicU64 = AtomicU64::new(0);

/// Changes when a folder is added, so a project looked up before it can be looked up again.
pub fn editor_folders_version() -> u64 {
    EDITOR_VERSION.load(Ordering::Relaxed)
}

fn unix_now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// In kairosd's data folder.
pub const EDITOR_FOLDERS_FILE: &str = "editor-folders.json";

pub fn load_editor_folders(path: PathBuf) {
    let mut seen: Vec<(PathBuf, f64)> = fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    let now = unix_now();
    // One noted before it counted as holding many projects is dropped here.
    seen.retain(|(f, at)| now - at < FORGET_EDITOR_FOLDER_SECS && one_project(f, &holders(f)));
    if let Ok(mut e) = EDITOR.lock() {
        *e = EditorFolders { path: Some(path), seen, changed: false };
        EDITOR_VERSION.fetch_add(1, Ordering::Relaxed);
    }
}

// Every project lookup takes the lock, so the file is written after it's let go.
pub fn save_editor_folders() {
    let (path, text) = {
        let Ok(mut e) = EDITOR.lock() else { return };
        let (Some(path), true) = (e.path.clone(), e.changed) else { return };
        let now = unix_now();
        e.seen.retain(|(_, at)| now - at < FORGET_EDITOR_FOLDER_SECS);
        let Ok(text) = serde_json::to_string(&e.seen) else { return };
        e.changed = false;
        (path, text)
    };
    let tmp = path.with_extension("json.tmp");
    if !(fs::write(&tmp, text).is_ok() && fs::rename(&tmp, &path).is_ok()) {
        if let Ok(mut e) = EDITOR.lock() {
            e.changed = true;
        }
    }
}

/// Notes a folder an editor has open. Home, the folders above it, Documents, Desktop and Downloads hold many projects,
/// and tool folders hold none, so opening one of them names no project.
pub fn note_editor_folder(folder: &Path) {
    let now = unix_now();
    if let Ok(mut guard) = EDITOR.lock() {
        let e = &mut *guard;
        if let Some((_, at)) = e.seen.iter_mut().find(|(f, _)| f == folder) {
            if now - *at >= DAY {
                *at = now;
                e.changed = true;
            }
            return;
        }
    }
    if !folder.join(".git").exists() && one_project(folder, &holders(folder)) && !tool_folder(folder) {
        remember(folder, now);
    }
}

fn remember(folder: &Path, now: f64) {
    let Ok(mut e) = EDITOR.lock() else { return };
    if e.seen.iter().any(|(f, _)| f == folder) {
        return;
    }
    e.seen.push((folder.to_path_buf(), now));
    if e.seen.len() > MAX_EDITOR_FOLDERS {
        if let Some(oldest) = e.seen.iter().enumerate().min_by(|a, b| a.1 .1.total_cmp(&b.1 .1)).map(|(i, _)| i) {
            e.seen.remove(oldest);
        }
    }
    e.changed = true;
    EDITOR_VERSION.fetch_add(1, Ordering::Relaxed);
}

// Linux knows Documents and the rest only when its user-dirs file names them, and Windows may move them to OneDrive. Synced
// folders hold many projects too; Windows names the OneDrive ones in its environment.
fn holders(path: &Path) -> Vec<PathBuf> {
    let home = dirs::home_dir();
    let named = HOLDER_NAMES.iter().filter_map(|d| Some(home.as_ref()?.join(d)));
    let onedrive = ["OneDrive", "OneDriveConsumer", "OneDriveCommercial"].into_iter().filter(|_| cfg!(windows)).filter_map(std::env::var_os);
    let synced = home.as_ref().map(|h| synced_holders(h, path)).unwrap_or_default();
    [home.clone(), dirs::document_dir(), dirs::desktop_dir(), dirs::download_dir()]
        .into_iter()
        .flatten()
        .chain(named)
        .chain(onedrive.map(PathBuf::from).filter(|p| p.is_absolute()))
        .chain(synced)
        .collect()
}

// macOS keeps iCloud Drive in Mobile Documents and each other sync account in a folder of CloudStorage (Dropbox,
// OneDrive-Personal, GoogleDrive-<email>). Google Drive has My Drive and Shared drives inside its own, or on its own drive
// letter on Windows. The account and the letter vary, so those are read off `path`.
fn synced_holders(home: &Path, path: &Path) -> Vec<PathBuf> {
    let cloud = home.join("Library/CloudStorage");
    let account = rest_under(path, &cloud).and_then(|rest| Some(cloud.join(rest.components().next()?)));
    let mut found = Vec::new();
    for root in [Some(home.join("Library/Mobile Documents/com~apple~CloudDocs")), account].into_iter().flatten() {
        found.extend(HOLDER_NAMES.iter().chain(GOOGLE_DRIVE_FOLDERS).map(|d| root.join(d)));
        found.push(root);
    }
    found.push(cloud);
    let on_drive = |a: &&Path| {
        matches!(windows_parts(a).as_slice(), [drive, name] if drive.ends_with(':') && GOOGLE_DRIVE_FOLDERS.iter().any(|d| d.eq_ignore_ascii_case(name)))
    };
    found.extend(path.ancestors().find(on_drive).map(Path::to_path_buf));
    found
}

const HOLDER_NAMES: &[&str] = &["Documents", "Desktop", "Downloads", "OneDrive", "Dropbox", "Google Drive"];
const GOOGLE_DRIVE_FOLDERS: &[&str] = &["My Drive", "Shared drives"];

fn one_project(folder: &Path, holders: &[PathBuf]) -> bool {
    folder.file_name().is_some() && !holders.iter().any(|h| under(h, folder))
}

/// For a file an agent changed in a folder with no project: the folder right inside home, Documents, Desktop, Downloads or
/// a synced folder that holds it, the way a folder right inside ~/Projects is one. None for a file directly in one of them or in a hidden
/// or tool folder.
pub fn loose_project(dir: &Path) -> Option<Project> {
    let holders = home_of(dir).map_or_else(
        || holders(dir),
        |home| HOLDER_NAMES.iter().map(|d| home.join(d)).chain(synced_holders(&home, dir)).chain([home.clone()]).collect(),
    );
    let root = loose_root(dir, &holders)?;
    if tool_folder(&root) || (cfg!(target_os = "macos") && root.file_name()? == "Library") {
        return None;
    }
    Some(Project { id: root.file_name()?.to_string_lossy().into_owned(), root })
}

fn loose_root(dir: &Path, holders: &[PathBuf]) -> Option<PathBuf> {
    let holder = holders.iter().filter(|h| under(dir, h)).max_by_key(|h| h.components().count())?;
    let depth = holder.components().count() + 1;
    if dir.components().count() < depth {
        return None;
    }
    let root: PathBuf = dir.components().take(depth).collect();
    (!root.file_name()?.to_string_lossy().starts_with('.')).then_some(root)
}

pub fn origin_url(config: &str) -> Option<String> {
    let mut in_origin = false;
    for line in config.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            let name: Vec<&str> = line.trim_matches(|c| c == '[' || c == ']').split_whitespace().collect();
            in_origin = name == ["remote", "\"origin\""];
        } else if in_origin {
            if let Some((k, v)) = line.split_once('=') {
                if k.trim() == "url" {
                    return Some(v.trim().trim_matches('"').to_string());
                }
            }
        }
    }
    None
}

const LINK_HOSTS: [&str; 3] = ["gitlab.com", "codeberg.org", "bitbucket.org"];
const MAX_LINK: usize = 512;

/// Whether `url` is a repo's address the server may link to: https, one of `LINK_HOSTS` and a plain path.
pub fn is_repo_link(url: &str) -> bool {
    let Some((host, path)) = url.strip_prefix("https://").and_then(|r| r.split_once('/')) else { return false };
    let plain = |s: &str| !s.bytes().all(|b| b == b'.') && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    url.len() <= MAX_LINK && LINK_HOSTS.contains(&host) && path.split('/').count() >= 2 && path.split('/').all(plain)
}

/// The web address of a remote on one of `LINK_HOSTS`. Only its host and path are kept: a remote can carry a user, a
/// token, a port or a query.
pub fn repo_link(remote: &str) -> Option<String> {
    let remote = remote.trim();
    let (authority, path) = match remote.split_once("://") {
        Some((_, rest)) => rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len())),
        None => remote.split_once(':')?,
    };
    let host = authority.rsplit('@').next()?.split(':').next()?.to_ascii_lowercase();
    let path = path.split(['?', '#']).next()?.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path).trim_end_matches('/');
    Some(format!("https://{host}/{path}")).filter(|u| is_repo_link(u))
}

/// Whether git reads `remote` as a folder on this computer or a share, not a host: `host:path` needs its colon before any
/// slash. A drive letter counts anywhere, as WSL and synced folders bring a Windows config to Linux.
pub fn local_remote(remote: &str) -> bool {
    let remote = remote.trim();
    if let Some((scheme, _)) = remote.split_once("://") {
        return scheme.eq_ignore_ascii_case("file");
    }
    let Some(colon) = remote.find(':') else { return true };
    let after = remote[colon + 1..].chars().next();
    let drive = colon == 1 && remote.as_bytes()[0].is_ascii_alphabetic() && (cfg!(windows) || matches!(after, Some('/' | '\\')));
    drive || remote.find('/').is_some_and(|slash| slash < colon)
}

/// Whether `id` is what a Kairos before 0.1.68 named a project after its local remote: the end of the folder's path, which
/// has the account's name in it.
pub fn named_after_path(id: &str, remote: &str) -> bool {
    let slashes = |s: &str| s.trim().replace('\\', "/").trim_end_matches('/').to_string();
    let (id, path) = (slashes(id), slashes(remote));
    let path = path.strip_suffix(".git").unwrap_or(&path);
    local_remote(remote) && id.contains('/') && path.strip_suffix(id.trim_start_matches('/')).is_some_and(|head| head.is_empty() || head.ends_with('/'))
}

/// None for a folder: its path says who the person is, so the project goes by its own folder's name.
pub fn normalize_remote(url: &str) -> Option<String> {
    let url = url.trim();
    if let Some((helper, address)) = url.split_once("::") {
        if !helper.is_empty() && helper.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return normalize_remote(address);
        }
    }
    if local_remote(url) {
        return None;
    }
    let path = match url.split_once("://") {
        // A token can sit in the query.
        Some((_, rest)) => rest.split_once('/')?.1.split(['?', '#']).next()?,
        None => match url.split_once(':') {
            Some((_, p)) => p,
            None => url,
        },
    };
    // A folder on another Windows computer (`ada@pc:C:\Users\ada\game`).
    if path.contains('\\') {
        return None;
    }
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty() && *p != "..").collect();
    match parts.as_slice() {
        [] => None,
        [one] => Some(one.to_string()),
        [.., owner, repo] => Some(format!("{owner}/{repo}")),
    }
}

/// Each old id in `events` and the one it goes by now, as the server has them.
pub fn renames(events: &[Event]) -> Renames {
    let mut moves: Vec<(f64, &str, &str)> = events
        .iter()
        .filter_map(|e| match (&e.kind, &e.project) {
            (Kind::ProjectAlias { from }, Some(to)) if from != to => Some((e.ts, from.as_str(), to.as_str())),
            _ => None,
        })
        .collect();
    moves.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut parent: HashMap<&str, &str> = HashMap::new();
    for (_, from, to) in moves {
        parent.remove(to);
        parent.insert(from, to);
    }
    let end = |id| {
        let (mut cur, mut seen) = (id, HashSet::from([id]));
        while let Some(&next) = parent.get(cur).filter(|n| seen.insert(**n)) {
            cur = next;
        }
        cur
    };
    parent.keys().map(|&id| (id.to_string(), end(id).to_string())).filter(|(id, to)| id != to).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rename_follows_to_the_newest_name_and_back() {
        let moved = |moves: &[(&str, &str)]| {
            let ev: Vec<Event> =
                moves.iter().enumerate().map(|(i, (from, to))| Event::new(i as f64, Some((*to).into()), Kind::ProjectAlias { from: (*from).into() })).collect();
            renames(&ev)
        };
        let is = |pairs: &[(&str, &str)]| pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Renames>();
        assert_eq!(moved(&[("a", "b"), ("b", "c")]), is(&[("a", "c"), ("b", "c")]));
        assert_eq!(moved(&[("a", "b"), ("b", "a")]), is(&[("b", "a")]));
        assert_eq!(moved(&[("a", "a")]), is(&[]));
    }

    #[test]
    fn tool_installs_are_not_own_folders() {
        let home = Path::new("/home/ada");
        assert!(in_home(Path::new("/home/ada/Projects/game"), home));
        assert!(in_home(Path::new("/home/ada/game"), home));
        assert!(!in_home(Path::new("/home/ada/.nvm"), home));
        assert!(!in_home(Path::new("/home/ada/.local/share/tool"), home));
        assert!(!in_home(Path::new("/opt/homebrew"), home));
        assert!(!in_home(Path::new("/home/adam/game"), home));
    }

    #[test]
    fn only_the_address_of_a_repo_on_a_host_the_server_links_to_is_kept() {
        for (remote, link) in [
            ("https://gitlab.com/ada/game.git", "https://gitlab.com/ada/game"),
            ("https://ada:glpat-secret@GitLab.com:443/a/b/c.git/?private_token=secret#x", "https://gitlab.com/a/b/c"),
            ("ssh://git@codeberg.org:22/ada/game", "https://codeberg.org/ada/game"),
            ("git@bitbucket.org:ada/game.git", "https://bitbucket.org/ada/game"),
            ("  git@gitlab.com:/a/b.c/d_e-f.git  ", "https://gitlab.com/a/b.c/d_e-f"),
            ("http://token@codeberg.org/ada/game", "https://codeberg.org/ada/game"),
        ] {
            assert_eq!(repo_link(remote).as_deref(), Some(link), "{remote}");
        }
        for remote in [
            "https://github.com/ada/game.git",
            "git@github.com:ada/game.git",
            "https://gitlab.example.com/ada/game",
            "https://gitlab.com.evil.example/ada/game",
            "https://gitlab.com@evil.example/ada/game",
            "https://evil.example/@gitlab.com/ada/game",
            "https://evil.example?@gitlab.com/ada/game",
            "https://user:pa/ss@gitlab.com/ada/game",
            "oauth2:secret@gitlab.com:ada/game",
            "git@gitlab-work:ada/game",
            "https://gitlab.com/ada",
            "https://gitlab.com/ada/../game",
            "https://gitlab.com/ada//game",
            "https://gitlab.com/ada/my game",
            "https://gitlab.com/ada/g%40me",
            "C:\\code\\game",
            "/srv/git/game.git",
            "",
        ] {
            assert_eq!(repo_link(remote), None, "{remote}");
        }
        assert!(is_repo_link("https://gitlab.com/a/b"));
        for url in ["http://gitlab.com/a/b", "https://GitLab.com/a/b", "https://gitlab.com/a/b/", "https://gitlab.com/a/b?x=1", "https://u@gitlab.com/a/b", "https://gitlab.com:443/a/b", "https://gitlab.com/a/.", "https://github.com/a/b", "javascript:alert(1)"] {
            assert!(!is_repo_link(url), "{url}");
        }
        assert!(!is_repo_link(&format!("https://gitlab.com/a/{}", "b".repeat(600))));
    }

    #[test]
    fn a_home_kept_in_git_is_no_project_and_its_folders_are_plain_folders() {
        let home = std::env::temp_dir().join(format!("kairos-home-repo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        for dir in [".git", "Projects/game/src", "notes", "site/.git"] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        let at = |p: &str| project_in(&home.join(p), Some(&home), |_| None).map(|p| (p.id, p.root));
        assert_eq!(at("Projects/game/src"), Some(("game".into(), home.join("Projects/game"))));
        assert_eq!(at("site"), Some(("site".into(), home.join("site"))), "a repo of its own is still its own project");
        assert_eq!(at("notes"), None);
        assert_eq!(at(""), None);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn a_copied_home_is_a_home_of_its_own() {
        let home = crate::remote::mount("no-such-box");
        let id = |p: Option<Project>| p.map(|p| p.id);
        assert_eq!(id(project_of(&home.join("projects/game/src"))).as_deref(), Some("game"));
        assert_eq!(id(project_from_files(&home.join("projects/game/src"))).as_deref(), Some("game"));
        assert_eq!(project_of(&home.join("notes")), None);
        assert_eq!(id(loose_project(&home.join("notes/a"))).as_deref(), Some("notes"));
        assert!(own_folder(&home.join("projects/game")) && !tool_folder(&home.join("projects/game")), "though the copy is in a tool's folder here");
        assert!(tool_folder(&home.join(".cargo/registry")));
    }

    #[test]
    fn tool_folders_are_hidden_temp_and_install_folders() {
        let homes = [PathBuf::from("/home/ada")];
        let roots = ["/tmp", "/var/folders/xy", "/opt", "/usr", "/home/ada/AppData"].map(PathBuf::from);
        let tool = |p: &str| tool_folder_in(Path::new(p), &homes, &roots);
        assert!(tool("/home/ada/.vim/plugged/vim-wakatime"));
        assert!(tool("/home/ada/Projects/.cache/x"));
        assert!(tool("/tmp/bunx-1000-shadcn/node_modules/shadcn"));
        assert!(tool("/var/folders/xy/T/download"));
        assert!(tool("/opt/homebrew"));
        assert!(tool("/usr/local/Homebrew"));
        assert!(tool("/home/ada/AppData/Local/tool"));
        assert!(!tool("/home/ada/Projects/game"));
        assert!(!tool("/home/ada/game"));
        assert!(!tool("/Volumes/USB/app"));
        assert!(!tool("/mnt/data/app"));
        assert!(!tool("/home/adam/.hidden"));
        assert!(!tool("/tmpfiles/app"));
    }

    #[test]
    fn a_folder_an_editor_has_open_is_a_project_after_git_and_marker_files() {
        let base = std::env::temp_dir().join(format!("kairos-editor-folders-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let home = base.join("home");
        for dir in ["Documents/mygame/src/utils", "Projects/school/site", "Projects/marked/app", "Projects/foo", "repo/.git", "repo/web", "loose"] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        fs::write(home.join("Projects/marked/Cargo.toml"), "").unwrap();
        let outside = base.join("D/code/tool");
        fs::create_dir_all(&outside).unwrap();
        let open = [
            home.join("Documents/mygame"),
            home.join("Projects"),
            home.join("Projects/school/site"),
            home.join("Projects/marked/app"),
            home.join("repo/web"),
            outside.clone(),
        ];
        let at = |p: &Path| project_in(p, Some(&home), |s| opened_in_editor(s, &open)).map(|p| (p.id, p.root));
        assert_eq!(at(&home.join("Documents/mygame/src")), Some(("mygame".into(), home.join("Documents/mygame"))));
        assert_eq!(at(&home.join("Documents/mygame/src/utils")), Some(("mygame".into(), home.join("Documents/mygame"))), "a code folder inside it");
        assert_eq!(at(&home.join("Projects/school/site")), Some(("site".into(), home.join("Projects/school/site"))), "before the code folder rule");
        assert_eq!(at(&home.join("Projects/marked/app")), Some(("marked".into(), home.join("Projects/marked"))), "a marker file first");
        assert_eq!(at(&home.join("repo/web")), Some(("repo".into(), home.join("repo"))), "git first");
        assert_eq!(at(&home.join("Projects/foo")), Some(("foo".into(), home.join("Projects/foo"))), "the deeper folder");
        assert_eq!(at(&outside), Some(("tool".into(), outside.clone())), "outside home too");
        assert_eq!(at(&home.join("loose")), None);
        let holders = [home.clone(), home.join("Documents")];
        assert!(one_project(&home.join("Documents/mygame"), &holders));
        assert!(!one_project(&home.join("Documents"), &holders), "Documents holds many projects");
        assert!(!one_project(&home, &holders), "and home");
        assert!(!one_project(&base, &holders), "and a folder above home");
        assert!(!one_project(Path::new("/"), &holders));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn editor_folders_are_kept_on_disk() {
        let dir = std::env::temp_dir().join(format!("kairos-editor-saved-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("mygame")).unwrap();
        let path = dir.join("editor-folders.json");
        load_editor_folders(path.clone());
        let now = unix_now();
        remember(&dir.join("mygame"), now);
        remember(&dir.join("mygame"), now + 5.0);
        save_editor_folders();
        assert_eq!(fs::read_to_string(&path).unwrap(), serde_json::to_string(&[(dir.join("mygame"), now)]).unwrap());
        let account = dirs::home_dir().unwrap().join("Library/CloudStorage/GoogleDrive-ada@example.com");
        let saved = [(dir.join("mygame"), now - 29.0 * DAY), (dir.join("old"), now - 31.0 * DAY), (account.clone(), now - 29.0 * DAY)];
        fs::write(&path, serde_json::to_string(&saved).unwrap()).unwrap();
        fs::create_dir_all(dir.join("old")).unwrap();
        load_editor_folders(path.clone());
        assert_eq!(project_of(&account), None, "noted before it counted as holding many projects");
        note_editor_folder(&account);
        assert_eq!(project_of(&account), None);
        assert_eq!(project_of(&dir.join("mygame")).map(|p| p.id), Some("mygame".into()));
        assert_eq!(project_from_files(&dir.join("mygame")), None, "programs only go by git and project files");
        assert_eq!(project_of(&dir.join("old")), None, "not seen for a month");
        let open = |at: f64| EditorFolders { path: None, seen: saved.to_vec(), changed: false }.open(at).cloned().collect::<Vec<_>>();
        assert_eq!(open(now + 2.0 * DAY), Vec::<PathBuf>::new(), "forgotten while running too");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn folders_ides_keep_projects_in_hold_projects() {
        let home = PathBuf::from("/home/ada");
        for (dir, root) in [
            ("PycharmProjects/game/src", Some("PycharmProjects/game")),
            ("IdeaProjects/server", Some("IdeaProjects/server")),
            ("AndroidStudioProjects/app/src", Some("AndroidStudioProjects/app")),
            ("Developer/tool/Sources", Some("Developer/tool")),
            ("Documents/Arduino/blink", Some("Documents/Arduino/blink")),
            ("Code/site", Some("Code/site")),
            ("Documents/School Projects/History", None),
            ("AppData/Roaming/Code/User", None),
        ] {
            let got = folder_project(&home.join(dir), &home).map(|(p, marked)| (p.root, marked));
            assert_eq!(got, root.map(|r| (home.join(r), false)), "{dir}");
        }
        let xcode = folder_project(&home.join("Library/Developer/Xcode/DerivedData/App-abc/Build"), &home);
        assert_eq!(xcode.is_some(), !cfg!(target_os = "macos"), "Xcode's builds on a Mac");
        let mac = |p: &str| app_files(Path::new(p), true);
        assert!(mac("Library/Developer/Xcode") && mac("Library/Application Support/Code/User"));
        assert!(!mac("Library/Mobile Documents/com~apple~CloudDocs/Projects/game"), "iCloud Drive");
        assert!(!mac("Library/CloudStorage/Dropbox/Projects/game"));
        assert!(!app_files(Path::new("Library/Developer"), false), "a Library folder is the person's own off the Mac");
    }

    #[test]
    fn a_loose_folder_is_the_one_right_inside_home_documents_desktop_or_downloads() {
        let home = PathBuf::from("/home/ada");
        let holders = [home.clone(), home.join("Documents"), home.join("Desktop"), home.join("Downloads")];
        let root = |p: &str| loose_root(Path::new(p), &holders);
        assert_eq!(root("/home/ada/Documents/mygame/src"), Some(home.join("Documents/mygame")));
        assert_eq!(root("/home/ada/Documents/Default Project"), Some(home.join("Documents/Default Project")));
        assert_eq!(root("/home/ada/Desktop/game"), Some(home.join("Desktop/game")));
        assert_eq!(root("/home/ada/game/assets"), Some(home.join("game")));
        assert_eq!(root("/home/ada/Documents/school/mygame"), Some(home.join("Documents/school")), "a folder of folders");
        assert_eq!(root("/home/ada/Documents"), None, "a file right in Documents");
        assert_eq!(root("/home/ada"), None);
        assert_eq!(root("/home/ada/.config/tool"), None);
        assert_eq!(root("/srv/app"), None, "outside home");
        if let Some(home) = dirs::home_dir() {
            assert!(super::holders(&home).contains(&home.join("Documents")), "even when the system names no Documents folder");
            assert!(super::holders(&home).contains(&home.join("Dropbox")), "synced folders hold projects too");
        }
        let synced = [home.clone(), home.join("OneDrive"), home.join("OneDrive/Documents")];
        assert_eq!(loose_root(Path::new("/home/ada/OneDrive/game/src"), &synced), Some(home.join("OneDrive/game")));
        assert_eq!(loose_root(Path::new("/home/ada/OneDrive/Documents/game"), &synced), Some(home.join("OneDrive/Documents/game")));
    }

    #[test]
    fn a_folder_right_inside_a_synced_one_is_its_own_project() {
        let home = dirs::home_dir().unwrap();
        let cloud = home.join("Library/CloudStorage");
        for synced in [
            home.join("Library/Mobile Documents/com~apple~CloudDocs"),
            home.join("Library/Mobile Documents/com~apple~CloudDocs/Documents"),
            cloud.join("Dropbox"),
            cloud.join("OneDrive-Personal"),
            cloud.join("GoogleDrive-ada@example.com/My Drive"),
            cloud.join("GoogleDrive-ada@example.com/Shared drives"),
            PathBuf::from("G:/My Drive"),
            PathBuf::from("H:/Shared drives"),
        ] {
            let got = loose_project(&synced.join("mygame/src")).map(|p| (p.id, p.root));
            assert_eq!(got, Some(("mygame".into(), synced.join("mygame"))), "{}", synced.display());
            assert_eq!(loose_project(&synced), None, "{}", synced.display());
        }
        assert_eq!(loose_project(&cloud.join("GoogleDrive-ada@example.com")), None, "the account's folder carries the email");
        assert_eq!(loose_project(Path::new("G:/Other/mygame")), None);
    }

    #[cfg(unix)]
    #[test]
    fn another_spelling_is_the_same_folder_only_when_the_disk_says_so() {
        let home = std::env::temp_dir().join(format!("kairos-case-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(home.join("Documents/mygame/src")).unwrap();
        // A disk that ignores case has this spelling already; one that keeps it gets a link standing in for it.
        let _ = std::os::unix::fs::symlink("Documents", home.join("documents"));
        let holders = [home.clone(), home.join("Documents")];
        assert_eq!(loose_root(&home.join("documents/mygame/src"), &holders), Some(home.join("documents/mygame")));
        assert!(!one_project(&home.join("documents"), &holders));
        fs::create_dir(home.join("Code")).unwrap();
        if fs::create_dir(home.join("code")).is_ok() {
            assert!(!under(&home.join("code/game"), &home.join("Code")), "two folders on a disk that keeps case");
        }
        assert!(!under(&home.join("DOCUMENTS/mygame"), &home.join("Music")));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn windows_paths_compare_by_component_ignoring_case_and_verbatim_prefixes() {
        let rest = |p: &str, b: &str| strip_base(Path::new(p), Path::new(b), true);
        assert_eq!(rest("c:/users/x/proj/a.rs", r"C:\Users\x"), Some(PathBuf::from("proj/a.rs")));
        assert_eq!(rest(r"\\?\C:\Users\x\Proj", r"C:\Users\x"), Some(PathBuf::from("Proj")));
        assert_eq!(rest(r"C:\Users\x\Proj", r"\\?\c:\users\X"), Some(PathBuf::from("Proj")));
        assert_eq!(rest(r"\\?\UNC\Server\Share\code\app", r"\\server\share"), Some(PathBuf::from(r"code/app")));
        assert_eq!(rest(r"\\server\share", r"\\?\UNC\server\share"), Some(PathBuf::new()));
        assert_eq!(rest(r"C:\Users\x", r"C:\Users\x"), Some(PathBuf::new()));
        assert_eq!(rest(r"C:\Users\x\proj", r"C:\Users\y"), None);
        assert_eq!(rest(r"C:\Users\xy", r"C:\Users\x"), None);
        assert_eq!(rest(r"C:\Users", r"C:\Users\x"), None);
        assert_eq!(rest(r"server\share\code", r"\\server\share"), None);
        assert_eq!(rest(r"D:\Users\x", r"C:\Users\x"), None);
        assert_eq!(strip_base(Path::new("/Home/x/p"), Path::new("/home/x"), false), None);
        assert_eq!(strip_base(Path::new("/home/x/p"), Path::new("/home/x"), false), Some(PathBuf::from("p")));
    }

    #[cfg(windows)]
    #[test]
    fn windows_tool_folders_ignore_case() {
        let homes = [PathBuf::from("C:\\Users\\Ada")];
        let roots = [PathBuf::from("C:\\Users\\Ada\\AppData"), PathBuf::from("C:\\Program Files")];
        let tool = |p: &str| tool_folder_in(Path::new(p), &homes, &roots);
        assert!(tool("c:\\users\\ada\\appdata\\local\\tool"));
        assert!(tool("C:\\PROGRAM FILES\\Tool"));
        assert!(tool("C:\\Users\\Ada\\.cargo\\registry"));
        assert!(!tool("D:\\code\\app"));
        assert!(!tool("C:\\Users\\Ada\\Projects\\game"));
    }
}
