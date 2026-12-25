//! Which project a making app's window is in, from the file its title names. Titles never leave this computer: only the
//! project id goes into the log. A full path names its project. A bare file name names the one known project folder
//! that holds a file of that name, and nothing when none or several do. A file in a folder `kairos exclude` keeps out
//! gives no frames.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use kairos_core::exclude::Exclusions;
use kairos_core::project::{project_of, Project};
use walkdir::{DirEntry, WalkDir};

const ROOTS: usize = 32;
const CACHE_FOR: Duration = Duration::from_secs(600);
const MAX_ENTRIES: usize = 30_000;
const MAX_DEPTH: usize = 8;
const MAX_EXCLUDED: usize = 200_000;
const SKIP: &[&str] = &[".git", "target", "node_modules", ".venv", "venv", "site-packages", "__pycache__", ".next", "Library", "Temp", "obj"];
const CUTS: &[&str] = &[" - ", " — ", " – ", " | ", "[", "]", "(", ")", "*", "•", "\"", "<", ">"];

#[derive(Debug, Clone, PartialEq)]
pub enum Place {
    Project(Project),
    /// The file is in a folder `kairos exclude` keeps out.
    Excluded,
    /// Only its name is that of a file in such a folder. No frames either, and the frames page says so.
    Namesake(String),
    /// Its name is still being looked for.
    Looking,
    Unknown,
}

impl Place {
    pub fn kept_out(&self) -> bool {
        matches!(self, Place::Excluded | Place::Namesake(_))
    }
}

#[derive(Default)]
struct Searches {
    ex: Exclusions,
    found: HashMap<Vec<String>, (Instant, Place)>,
    running: bool,
}

static KNOWN: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());
static SEARCHES: Mutex<Option<Searches>> = Mutex::new(None);

/// A project folder the person worked in, newest first.
pub fn note_root(root: &Path, id: &str) {
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    if known.first().is_some_and(|(r, i)| r == root && i == id) {
        return;
    }
    known.retain(|(r, _)| r != root);
    known.insert(0, (root.to_path_buf(), id.to_string()));
    known.truncate(ROOTS);
}

pub fn known_projects() -> Vec<String> {
    let mut ids: Vec<String> = KNOWN.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(_, id)| id.clone()).collect();
    ids.dedup();
    ids
}

pub fn of_title(title: &str, ex: &Exclusions) -> Place {
    if spells_excluded(title, ex) {
        return Place::Excluded;
    }
    for path in paths(title) {
        if ex.covers(&path) {
            return Place::Excluded;
        }
        if !path.exists() {
            continue;
        }
        if let Some(p) = project_of(&path) {
            return if ex.covers(&p.root) { Place::Excluded } else { Place::Project(p) };
        }
    }
    let names = names(title);
    if names.is_empty() {
        return Place::Unknown;
    }
    named(names, ex)
}

/// `paths` ends a path at a bracket or a dash, which a folder's name can have.
fn spells_excluded(title: &str, ex: &Exclusions) -> bool {
    let home = dirs::home_dir();
    ex.roots.iter().any(|root| {
        let short = home.as_ref().and_then(|h| root.strip_prefix(h).ok()).and_then(Path::to_str).map(|r| format!("~/{r}"));
        let mut spelled = root.to_str().into_iter().chain(short.as_deref());
        spelled.any(|r| title.match_indices(r).any(|(i, _)| title[i + r.len()..].starts_with(['/', '\\'])))
    })
}

/// Looks through the folders on a thread of its own, since big ones take seconds. An answer older than `CACHE_FOR` still
/// holds while it is looked up again.
fn named(names: Vec<String>, ex: &Exclusions) -> Place {
    let mut held = SEARCHES.lock().unwrap_or_else(|e| e.into_inner());
    let s = held.get_or_insert_with(Searches::default);
    if s.ex != *ex {
        s.ex = ex.clone();
        s.found.clear();
    }
    s.found.retain(|_, (at, _)| at.elapsed() < 2 * CACHE_FOR);
    let known = s.found.get(&names).cloned();
    if !s.running && known.as_ref().is_none_or(|(at, _)| at.elapsed() >= CACHE_FOR) {
        s.running = true;
        let ex = ex.clone();
        thread::spawn(move || {
            let roots = KNOWN.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let place = search(&names, &roots, &ex);
            let mut held = SEARCHES.lock().unwrap_or_else(|e| e.into_inner());
            let s = held.get_or_insert_with(Searches::default);
            s.running = false;
            if s.ex == ex {
                s.found.insert(names, (Instant::now(), place));
            }
        });
    }
    known.map_or(Place::Looking, |(_, place)| place)
}

/// The place of the first name that has one. A name an excluded folder also holds is kept out, and so is one found
/// nowhere when the excluded folders are too big to look all the way through.
fn search(names: &[String], roots: &[(PathBuf, String)], ex: &Exclusions) -> Place {
    let which = |entry: &DirEntry| names.iter().position(|n| entry.file_type().is_file() && entry.file_name() == n.as_str());
    let mut hits: Vec<Vec<&(PathBuf, String)>> = vec![Vec::new(); names.len()];
    let mut excluded = vec![false; names.len()];
    for found in roots.iter().filter(|(root, _)| !ex.covers(root)) {
        let walk = WalkDir::new(&found.0).max_depth(MAX_DEPTH).into_iter().filter_entry(|e| !e.file_type().is_dir() || !SKIP.iter().any(|s| e.file_name() == *s));
        for entry in walk.take(MAX_ENTRIES).flatten() {
            let Some(n) = which(&entry) else { continue };
            if ex.covers(entry.path()) {
                excluded[n] = true;
            } else if !hits[n].iter().any(|(_, id)| *id == found.1) {
                hits[n].push(found);
            }
        }
    }
    let mut left = MAX_EXCLUDED;
    for entry in ex.roots.iter().filter(|r| r.is_absolute()).flat_map(WalkDir::new).take(MAX_EXCLUDED) {
        left -= 1;
        if let Some(n) = entry.ok().as_ref().and_then(which) {
            excluded[n] = true;
        }
    }
    for (name, (hits, excluded)) in names.iter().zip(hits.iter().zip(excluded)) {
        match hits.as_slice() {
            _ if excluded => return Place::Namesake(name.clone()),
            [(root, id)] => return Place::Project(Project { id: id.clone(), root: root.clone() }),
            _ => {}
        }
    }
    if left == 0 && hits.iter().all(Vec::is_empty) {
        Place::Excluded
    } else {
        Place::Unknown
    }
}

/// Absolute paths in a title.
fn paths(title: &str) -> Vec<PathBuf> {
    let b = title.as_bytes();
    let mut out = Vec::new();
    for i in 0..b.len() {
        let at_start = i == 0 || matches!(b[i - 1], b' ' | b'[' | b'(' | b'"' | b'\'');
        let windows = i + 2 < b.len() && b[i].is_ascii_alphabetic() && b[i + 1] == b':' && matches!(b[i + 2], b'\\' | b'/');
        let unix = b[i] == b'/' || (b[i] == b'~' && b.get(i + 1) == Some(&b'/'));
        if !at_start || !(windows || unix) {
            continue;
        }
        let rest = &title[i..];
        let end = [" - ", " — ", " – ", " | ", "]", ")", "\"", "'"].iter().filter_map(|c| rest.find(c)).min().unwrap_or(rest.len());
        let raw = rest[..end].trim().trim_end_matches(['*', ' ']);
        let path = match raw.strip_prefix("~/") {
            Some(r) => match dirs::home_dir() {
                Some(h) => h.join(r),
                None => continue,
            },
            None => PathBuf::from(raw),
        };
        if path.components().count() > 1 && !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

/// Words in a title that look like a file name with an extension.
fn names(title: &str) -> Vec<String> {
    let mut pieces = vec![title.to_string()];
    for cut in CUTS {
        pieces = pieces.iter().flat_map(|p| p.split(cut).map(str::to_string).collect::<Vec<_>>()).collect();
    }
    let mut out: Vec<String> = Vec::new();
    for piece in &pieces {
        let piece = piece.trim();
        for candidate in std::iter::once(piece).chain(piece.split_whitespace()) {
            if file_like(candidate) && !out.iter().any(|o| o == candidate) {
                out.push(candidate.to_string());
            }
        }
    }
    out
}

fn file_like(s: &str) -> bool {
    let Some((stem, ext)) = s.rsplit_once('.') else { return false };
    !stem.is_empty()
        && s.len() <= 255
        && (1..=12).contains(&ext.len())
        && ext.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && ext.bytes().any(|b| b.is_ascii_alphabetic())
        && stem.chars().any(char::is_alphabetic)
        && !s.contains(['/', '\\', ':'])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn file_names_are_found_in_titles() {
        assert_eq!(names("test.png (2.0 MiB)  - Krita"), vec!["test.png"]);
        assert_eq!(names("drawing.svg - Inkscape"), vec!["drawing.svg"]);
        assert_eq!(names("*my scene.blend - Blender 4.2"), vec!["my scene.blend", "scene.blend"], "the whole name first");
        assert_eq!(names("[board.kicad_pcb] — PCB Editor"), vec!["board.kicad_pcb"]);
        assert!(names("Blender 4.2").is_empty());
        assert!(names("Krita 5.3.4.1").is_empty());
        assert!(names("Untitled - GIMP").is_empty());
    }

    #[test]
    fn a_path_in_a_title_names_its_project_and_an_excluded_one_none() {
        let home = std::env::temp_dir().join(format!("kairos-place-{}", std::process::id()));
        let game = home.join("game");
        fs::create_dir_all(game.join("art")).unwrap();
        fs::create_dir_all(game.join(".git")).unwrap();
        fs::write(game.join("art").join("ship.blend"), "x").unwrap();
        let title = format!("Blender [{}]", game.join("art").join("ship.blend").display());
        let none = Exclusions::default();
        assert_eq!(of_title(&title, &none), Place::Project(Project { id: "game".into(), root: game.clone() }));
        let ex = Exclusions { roots: vec![game.clone()] };
        assert_eq!(of_title(&title, &ex), Place::Excluded);
        assert_eq!(of_title("Blender [/nowhere/at/all/x.blend]", &none), Place::Unknown);
        fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_bare_name_names_the_one_project_that_holds_it() {
        let home = std::env::temp_dir().join(format!("kairos-place-names-{}", std::process::id()));
        let (a, b) = (home.join("a"), home.join("b"));
        for d in [&a, &b] {
            fs::create_dir_all(d.join("node_modules")).unwrap();
        }
        fs::write(a.join("ship.kra"), "x").unwrap();
        fs::write(a.join("same.kra"), "x").unwrap();
        fs::write(b.join("same.kra"), "x").unwrap();
        fs::write(b.join("node_modules").join("hidden.kra"), "x").unwrap();
        let roots = vec![(a.clone(), "ada/a".to_string()), (b.clone(), "ada/b".to_string())];
        let search = |name: &str, roots: &[(PathBuf, String)], ex: &Exclusions| search(&[name.to_string()], roots, ex);
        let none = Exclusions::default();
        assert_eq!(search("ship.kra", &roots, &none), Place::Project(Project { id: "ada/a".into(), root: a.clone() }));
        assert_eq!(search("same.kra", &roots, &none), Place::Unknown, "two projects hold it");
        assert_eq!(search("hidden.kra", &roots, &none), Place::Unknown);
        let ex = Exclusions { roots: vec![a.join("ship.kra")] };
        assert_eq!(search("ship.kra", &roots, &ex), Place::Namesake("ship.kra".into()));
        fs::remove_dir_all(&home).unwrap();
    }

    fn settled(title: &str, ex: &Exclusions) -> Place {
        for _ in 0..1000 {
            match of_title(title, ex) {
                Place::Looking => thread::sleep(Duration::from_millis(10)),
                place => return place,
            }
        }
        panic!("still looking for {title}");
    }

    #[test]
    fn a_name_in_an_excluded_folder_is_excluded() {
        // The searches hold for one exclude list at a time, so two tests looking at once would throw out each other's.
        let _g = crate::frames::tests::SHARED.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("kairos-place-out-{}", std::process::id()));
        let (art, private) = (home.join("art"), home.join("private (old)"));
        fs::create_dir_all(&art).unwrap();
        fs::create_dir_all(private.join("node_modules")).unwrap();
        fs::write(art.join("both.kra"), "x").unwrap();
        fs::write(private.join("both.kra"), "x").unwrap();
        fs::write(private.join("node_modules").join("diary.kra"), "x").unwrap();
        let none = Exclusions::default();
        assert_eq!(settled("diary.kra - Krita", &none), Place::Unknown);
        let ex = Exclusions { roots: vec![private.clone()] };
        let namesake = |name: &str| Place::Namesake(name.into());
        assert_eq!(settled("diary.kra - Krita", &ex), namesake("diary.kra"), "an answer from before the folder was excluded doesn't hold");
        let roots = vec![(art.clone(), "ada/art".to_string())];
        assert_eq!(search(&["both.kra".into()], &roots, &ex), namesake("both.kra"), "it may be the excluded one");
        assert_eq!(settled(&format!("diary.kra ({}) - Krita", private.join("diary.kra").display()), &ex), Place::Excluded, "its own path says where it is");
        assert_eq!(of_title("nowhere.kra - Krita", &ex), Place::Looking, "the focus thread doesn't wait");
        assert_eq!(settled("nowhere.kra - Krita", &ex), Place::Unknown);
        assert_eq!(settled(&format!("Blender [{}]", private.join("gone.blend").display()), &ex), Place::Excluded, "a bracket in the folder's name");
        let ex = Exclusions { roots: vec![dirs::home_dir().unwrap().join("kairos-private")] };
        assert_eq!(settled("a.kra (~/kairos-private/old (2)/a.kra)", &ex), Place::Excluded, "a path cut short");
        let ex = Exclusions { roots: vec![dirs::home_dir().unwrap().join("kairos-private (old)")] };
        assert_eq!(settled("a.kra (~/kairos-private (old)/a.kra)", &ex), Place::Excluded, "a bracket in a folder under home");
        fs::remove_dir_all(&home).unwrap();
    }
}
