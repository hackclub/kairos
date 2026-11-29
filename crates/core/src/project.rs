use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub struct Project {
    pub id: String,
    pub root: PathBuf,
}

const MARKERS: &[&str] = &[
    "Cargo.toml", "package.json", "pyproject.toml", "go.mod", "deno.json", "build.gradle", "build.gradle.kts",
    "pom.xml", "Gemfile", "composer.json", "project.godot", "CMakeLists.txt", "Makefile", ".magicbox",
];
const CODE_DIRS: &[&str] = &["Projects", "projects", "code", "src", "dev", "repos", "magicbox", "active"];

pub fn project_of(path: &Path) -> Option<Project> {
    let start = if path.is_file() { path.parent()? } else { path };
    let Some(root) = start.ancestors().find(|a| a.join(".git").exists()) else {
        return folder_project(start);
    };
    if dirs::home_dir().as_deref() == Some(root) {
        return None;
    }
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
    dirs::home_dir().is_some_and(|home| in_home(root, &home) || home.canonicalize().is_ok_and(|real| in_home(root, &real)))
}

fn in_home(root: &Path, home: &Path) -> bool {
    root.strip_prefix(home).is_ok_and(|rel| !rel.components().any(|c| c.as_os_str().to_string_lossy().starts_with('.')))
}

/// Where a tool keeps its own files: a hidden folder in home (plugins, version managers), the temp folders a runner like bunx
/// downloads into, the OS's install folders. A program that runs from there sits in a git checkout it never asked to be a project.
/// Real projects also live outside home (D:\code, /Volumes/USB, /mnt/data), so being outside home is not enough to call it a tool folder.
pub fn tool_folder(root: &Path) -> bool {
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
    homes.iter().any(|h| root.starts_with(h) && !in_home(root, h)) || roots.iter().any(|b| under(root, b))
}

fn under(root: &Path, base: &Path) -> bool {
    if cfg!(windows) {
        Path::new(&root.to_string_lossy().to_lowercase()).starts_with(base.to_string_lossy().to_lowercase())
    } else {
        root.starts_with(base)
    }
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

// No git: the topmost folder under home with a project marker file, else the direct child of a code folder like ~/Projects.
fn folder_project(start: &Path) -> Option<Project> {
    let home = dirs::home_dir()?;
    let rel = start.strip_prefix(&home).ok()?;
    if rel.components().any(|c| c.as_os_str().to_string_lossy().starts_with('.')) {
        return None;
    }
    let mut cur = home.clone();
    let mut fallback = None;
    let mut parent_is_code_dir = false;
    for comp in rel.components() {
        cur.push(comp);
        let name = comp.as_os_str().to_string_lossy();
        if MARKERS.iter().any(|m| cur.join(m).exists()) {
            return Some(Project { id: name.into_owned(), root: cur });
        }
        if parent_is_code_dir && fallback.is_none() {
            fallback = Some(Project { id: name.to_string(), root: cur.clone() });
        }
        parent_is_code_dir = CODE_DIRS.contains(&name.as_ref());
    }
    fallback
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
                    return Some(v.trim().to_string());
                }
            }
        }
    }
    None
}

pub fn normalize_remote(url: &str) -> Option<String> {
    let url = url.trim();
    let path = match url.split_once("://") {
        Some((_, rest)) => rest.split_once('/').map(|(_, p)| p)?,
        None => match url.split_once(':') {
            Some((_, p)) => p,
            None => url,
        },
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty() && *p != "..").collect();
    match parts.as_slice() {
        [] => None,
        [one] => Some(one.to_string()),
        [.., owner, repo] => Some(format!("{owner}/{repo}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
