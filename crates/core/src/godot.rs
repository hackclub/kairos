use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf, Prefix};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::account::write_private;
use crate::wakatime::{self, Points};

pub const ADDON_DIR: &str = "godot_super-wakatime";
pub const PLUGIN_CFG: &str = "res://addons/godot_super-wakatime/plugin.cfg";
pub const VERSION: &str = "2.1.0";
pub const COMMIT: &str = "9d198976fdcbcd3a953ab5931b7c656b49af50b5";

const RECORD: &str = "godot-plugins.json";
const LOCK: &str = "godot-plugins.lock";
const OFF_FILE: &str = "godot-addon-off";
const FOLD_CASE: bool = cfg!(any(windows, target_os = "macos"));

const FILES: [(&str, &str); 8] = [
    ("LICENSE", include_str!("../../../packaging/godot-addon/LICENSE")),
    ("api_key_prompt.tscn", include_str!("../../../packaging/godot-addon/api_key_prompt.tscn")),
    ("counter.tscn", include_str!("../../../packaging/godot-addon/counter.tscn")),
    ("godot_super-wakatime.gd", include_str!("../../../packaging/godot-addon/godot_super-wakatime.gd")),
    ("godot_super-wakatime.gd.uid", include_str!("../../../packaging/godot-addon/godot_super-wakatime.gd.uid")),
    ("plugin.cfg", include_str!("../../../packaging/godot-addon/plugin.cfg")),
    ("utils.gd", include_str!("../../../packaging/godot-addon/utils.gd")),
    ("utils.gd.uid", include_str!("../../../packaging/godot-addon/utils.gd.uid")),
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Added {
    pub project: PathBuf,
    #[serde(default)]
    pub created_addons_dir: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Added,
    AlreadyThere,
    AlreadyRecorded,
    Unparseable,
    Skipped,
}

/// Where Godot Super-Wakatime looks for wakatime-cli (matching `utils.gd` and `godot_super-wakatime.gd`).
pub fn expected_wakatime_cli() -> Option<PathBuf> {
    let platform = platform_of(std::env::consts::OS, std::env::consts::ARCH)?;
    let home = ["WAKATIME_HOME", "USERPROFILE", "HOME"]
        .into_iter()
        .find_map(|v| std::env::var_os(v).filter(|s| !s.is_empty()))
        .map(PathBuf::from)?;
    Some(expected_wakatime_cli_in(&home, platform))
}

fn expected_wakatime_cli_in(home: &Path, platform: &str) -> PathBuf {
    let ext = if platform.starts_with("windows") { ".exe" } else { "" };
    home.join(".wakatime").join(format!("wakatime-cli-{platform}{ext}"))
}

fn platform_of(os: &str, arch: &str) -> Option<&'static str> {
    Some(match (os, arch) {
        ("linux", "x86_64") => "linux-amd64",
        ("linux", "aarch64") => "linux-arm64",
        ("macos", "x86_64") => "darwin-amd64",
        ("macos", "aarch64") => "darwin-arm64",
        ("windows", "x86_64") => "windows-amd64",
        ("windows", "aarch64") => "windows-arm64",
        _ => return None,
    })
}

/// Ready when Kairos holds the WakaTime config and the wakatime-cli binary Godot Super-Wakatime checks is already
/// present, so enabling the addon never triggers an in-project zip download or an API key prompt.
pub fn ready(data: &Path) -> bool {
    wakatime::state(data).is_some()
        && wakatime::config_path().is_some_and(|p| matches!(wakatime::points(&p), Ok(Points::Kairos)))
        && expected_wakatime_cli().is_some_and(|p| p.is_file())
}

pub fn off_file(data: &Path) -> PathBuf {
    data.join(OFF_FILE)
}

pub fn enabled(data: &Path) -> bool {
    !off_file(data).exists()
}

pub fn set_enabled(data: &Path, on: bool) {
    let flag = off_file(data);
    if on {
        let _ = fs::remove_file(flag);
    } else if !flag.exists() {
        let _ = fs::create_dir_all(data);
        let _ = fs::write(&flag, "");
    }
}

pub fn load(data: &Path) -> Vec<Added> {
    fs::read_to_string(data.join(RECORD)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

pub fn forget(data: &Path) {
    let _lock = lock(data).ok();
    let _ = fs::remove_file(data.join(RECORD));
}

pub fn remove_all(data: &Path) -> bool {
    let _lock = lock(data).ok();
    let entries = load(data);
    let mut all_ok = true;
    for entry in &entries {
        if !remove_one(entry) {
            all_ok = false;
        }
    }
    let _ = fs::remove_file(data.join(RECORD));
    all_ok
}

pub fn ensure_addon(data: &Path, project_dir: &Path) -> Result<Outcome> {
    let project = normalize_dir(project_dir);
    let project_godot = project.join("project.godot");
    if !project_godot.is_file() {
        return Ok(Outcome::Skipped);
    }
    let _lock = lock(data)?;
    if !enabled(data) {
        return Ok(Outcome::Skipped);
    }
    let mut records = load(data);
    if records.iter().any(|r| same_path(&r.project, &project)) {
        return Ok(Outcome::AlreadyRecorded);
    }
    let addons_dir = project.join("addons");
    let addon_dir = addons_dir.join(ADDON_DIR);
    if fs::symlink_metadata(&addon_dir).is_ok() || has_wakatime_addon(&addons_dir) {
        return Ok(Outcome::AlreadyThere);
    }
    let Ok(text) = fs::read_to_string(&project_godot) else {
        return Ok(Outcome::Unparseable);
    };
    let updated = match enable_in_project_godot(&text) {
        None => return Ok(Outcome::Unparseable),
        Some(None) => return Ok(Outcome::AlreadyThere),
        Some(Some(u)) => u,
    };

    let created_addons_dir = !addons_dir.exists();
    if created_addons_dir {
        fs::create_dir_all(&addons_dir).with_context(|| format!("creating {}", addons_dir.display()))?;
    }
    let stage = addons_dir.join(".godot_super-wakatime.kairos-tmp");
    let _ = fs::remove_dir_all(&stage);
    let staged = (|| -> Result<()> {
        fs::create_dir_all(&stage).with_context(|| format!("creating {}", stage.display()))?;
        for (name, content) in FILES {
            fs::write(stage.join(name), content).with_context(|| format!("writing {name}"))?;
        }
        if fs::symlink_metadata(&addon_dir).is_ok() {
            anyhow::bail!("{} appeared while staging", addon_dir.display());
        }
        fs::rename(&stage, &addon_dir).with_context(|| format!("placing {}", addon_dir.display()))
    })();
    if let Err(e) = staged {
        let _ = fs::remove_dir_all(&stage);
        if created_addons_dir {
            let _ = fs::remove_dir(&addons_dir);
        }
        return Err(e);
    }

    let entry = Added { project: project.clone(), created_addons_dir };
    records.push(entry);
    if let Err(e) = save(data, &records) {
        let _ = fs::remove_dir_all(&addon_dir);
        if created_addons_dir {
            let _ = fs::remove_dir(&addons_dir);
        }
        return Err(e);
    }

    if let Err(e) = write_project_godot(&project_godot, &updated) {
        let _ = fs::remove_dir_all(&addon_dir);
        if created_addons_dir {
            let _ = fs::remove_dir(&addons_dir);
        }
        records.pop();
        let _ = save(data, &records);
        return Err(e);
    }

    Ok(Outcome::Added)
}

pub fn remove_one(entry: &Added) -> bool {
    if !entry.project.is_dir() {
        return true;
    }
    let mut ok = true;
    let project_godot = entry.project.join("project.godot");
    match fs::read_to_string(&project_godot) {
        Ok(text) => match disable_in_project_godot(&text) {
            None => ok = false,
            Some(None) => {}
            Some(Some(updated)) => {
                if write_project_godot(&project_godot, &updated).is_err() {
                    ok = false;
                }
            }
        },
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(_) => ok = false,
    }
    let addons_dir = entry.project.join("addons");
    let addon_dir = addons_dir.join(ADDON_DIR);
    if fs::symlink_metadata(&addon_dir).is_ok() && fs::remove_dir_all(&addon_dir).is_err() {
        ok = false;
    }
    if entry.created_addons_dir {
        let _ = fs::remove_dir(&addons_dir);
    }
    ok
}

fn has_wakatime_addon(addons_dir: &Path) -> bool {
    let Ok(dir) = fs::read_dir(addons_dir) else { return false };
    dir.flatten().any(|e| e.file_name().to_string_lossy().to_ascii_lowercase().contains("wakatime"))
}

fn lock(data: &Path) -> Result<File> {
    fs::create_dir_all(data).with_context(|| format!("creating {}", data.display()))?;
    let path = data.join(LOCK);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    file.lock().with_context(|| format!("locking {}", path.display()))?;
    Ok(file)
}

fn save(data: &Path, records: &[Added]) -> Result<()> {
    fs::create_dir_all(data).with_context(|| format!("creating {}", data.display()))?;
    let target = data.join(RECORD);
    let tmp = target.with_extension("json.tmp");
    write_private(&tmp, serde_json::to_string_pretty(records)?.as_bytes()).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, &target).with_context(|| format!("writing {}", target.display()))
}

fn write_project_godot(path: &Path, text: &str) -> Result<()> {
    let tmp = path.with_extension("godot.kairos-tmp");
    let done = fs::write(&tmp, text).and_then(|()| {
        if let Ok(meta) = fs::metadata(path) {
            let _ = fs::set_permissions(&tmp, meta.permissions());
        }
        fs::rename(&tmp, path)
    });
    if done.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    done.with_context(|| format!("writing {}", path.display()))
}

fn plain(path: PathBuf) -> PathBuf {
    if cfg!(windows) {
        if let Some(rest) = path.to_str().and_then(|s| s.strip_prefix(r"\\?\")).filter(|r| r.as_bytes().get(1) == Some(&b':')) {
            return PathBuf::from(rest);
        }
    }
    path
}

fn normalize_dir(path: &Path) -> PathBuf {
    fs::canonicalize(path).map(plain).unwrap_or_else(|_| path.to_path_buf())
}

fn parts(path: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut base = 0;
    for c in path.components() {
        let part = match c {
            Component::CurDir => continue,
            Component::ParentDir => {
                if out.len() > base {
                    out.pop();
                }
                continue;
            }
            Component::Prefix(p) => {
                base += 1;
                match p.kind() {
                    Prefix::Disk(d) | Prefix::VerbatimDisk(d) => format!("{}:", d as char),
                    _ => p.as_os_str().to_string_lossy().into_owned(),
                }
            }
            Component::RootDir => {
                base += 1;
                "/".into()
            }
            Component::Normal(n) => n.to_string_lossy().into_owned(),
        };
        out.push(if FOLD_CASE { part.to_lowercase() } else { part });
    }
    out
}

fn same_path(a: &Path, b: &Path) -> bool {
    parts(a) == parts(b)
}

struct EditorPlugins {
    header: usize,
    end: usize,
    enabled_line: Option<usize>,
    enabled: Vec<String>,
    other_content: bool,
}

struct Parsed {
    nl: &'static str,
    trailing_nl: bool,
    lines: Vec<String>,
    editor_plugins: Option<EditorPlugins>,
}

fn parse_project_godot(text: &str) -> Option<Parsed> {
    if text.contains('\0') {
        return None;
    }
    let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let trailing_nl = text.ends_with('\n');
    let lines: Vec<String> = text.lines().map(String::from).collect();

    let mut in_string = false;
    let mut stack: Vec<char> = Vec::new();
    let mut section: Option<String> = None;
    let mut config_version: Option<String> = None;
    let mut editor_plugins: Option<EditorPlugins> = None;

    for (i, line) in lines.iter().enumerate() {
        if in_string || !stack.is_empty() {
            scan_value(line, &mut in_string, &mut stack)?;
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with(';') {
            if section.as_deref() == Some("editor_plugins") {
                if let Some(ep) = &mut editor_plugins {
                    ep.other_content = true;
                }
            }
            continue;
        }
        if trimmed.starts_with('[') {
            if section.as_deref() == Some("editor_plugins") {
                if let Some(ep) = &mut editor_plugins {
                    if ep.end == usize::MAX {
                        ep.end = i;
                    }
                }
            }
            let head = strip_comment_unquoted(trimmed).trim();
            let name = head.strip_prefix('[')?.strip_suffix(']')?.trim();
            if name.is_empty() || name.contains('[') || name.contains(']') {
                return None;
            }
            section = Some(name.to_string());
            if name == "editor_plugins" {
                if editor_plugins.is_some() {
                    return None;
                }
                editor_plugins = Some(EditorPlugins {
                    header: i,
                    end: usize::MAX,
                    enabled_line: None,
                    enabled: Vec::new(),
                    other_content: false,
                });
            }
            continue;
        }
        let (key, val) = line.split_once('=')?;
        let key = key.trim();
        if key.is_empty() || key.starts_with(';') || key.starts_with('[') {
            return None;
        }
        scan_value(val, &mut in_string, &mut stack)?;
        if section.is_none() {
            if key == "config_version" {
                if in_string || !stack.is_empty() || config_version.is_some() {
                    return None;
                }
                config_version = Some(strip_comment_unquoted(val).trim().to_string());
            }
        } else if section.as_deref() == Some("editor_plugins") {
            let ep = editor_plugins.as_mut()?;
            if key == "enabled" {
                if ep.enabled_line.is_some() || in_string || !stack.is_empty() {
                    return None;
                }
                let items = parse_packed_string_array(strip_comment_unquoted(val).trim())?;
                ep.enabled_line = Some(i);
                ep.enabled = items;
            } else {
                ep.other_content = true;
            }
        }
    }

    if in_string || !stack.is_empty() || config_version.as_deref() != Some("5") {
        return None;
    }
    if let Some(ep) = &mut editor_plugins {
        if ep.end == usize::MAX {
            ep.end = lines.len();
        }
    }
    Some(Parsed { nl, trailing_nl, lines, editor_plugins })
}

fn scan_value(s: &str, in_string: &mut bool, stack: &mut Vec<char>) -> Option<()> {
    let mut escaped = false;
    for ch in s.chars() {
        if *in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                *in_string = false;
            }
            continue;
        }
        match ch {
            ';' => break,
            '"' => *in_string = true,
            '(' | '[' | '{' => stack.push(ch),
            ')' => {
                if stack.pop() != Some('(') {
                    return None;
                }
            }
            ']' => {
                if stack.pop() != Some('[') {
                    return None;
                }
            }
            '}' => {
                if stack.pop() != Some('{') {
                    return None;
                }
            }
            _ => {}
        }
    }
    Some(())
}

fn strip_comment_unquoted(s: &str) -> &str {
    let mut in_string = false;
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
        } else if ch == '"' {
            in_string = true;
        } else if ch == ';' {
            return &s[..idx];
        }
    }
    s
}

fn parse_packed_string_array(raw: &str) -> Option<Vec<String>> {
    let inner = raw.trim().strip_prefix("PackedStringArray(")?.strip_suffix(')')?.trim();
    if inner.is_empty() {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    let mut chars = inner.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        if chars.next() != Some('"') {
            return None;
        }
        let mut item = String::new();
        loop {
            match chars.next()? {
                '\\' => match chars.next()? {
                    '"' => item.push('"'),
                    '\\' => item.push('\\'),
                    'n' => item.push('\n'),
                    'r' => item.push('\r'),
                    't' => item.push('\t'),
                    _ => return None,
                },
                '"' => break,
                c => item.push(c),
            }
        }
        out.push(item);
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        match chars.next() {
            None => return Some(out),
            Some(',') => {}
            Some(_) => return None,
        }
    }
}

fn format_packed_string_array(items: &[String]) -> String {
    let quoted: Vec<String> = items
        .iter()
        .map(|s| {
            let mut out = String::with_capacity(s.len() + 2);
            out.push('"');
            for c in s.chars() {
                match c {
                    '\\' => out.push_str(r"\\"),
                    '"' => out.push_str(r#"\""#),
                    '\n' => out.push_str(r"\n"),
                    '\r' => out.push_str(r"\r"),
                    '\t' => out.push_str(r"\t"),
                    c => out.push(c),
                }
            }
            out.push('"');
            out
        })
        .collect();
    format!("PackedStringArray({})", quoted.join(", "))
}

fn join_lines(lines: &[String], nl: &str, trailing_nl: bool) -> String {
    let mut out = lines.join(nl);
    if !out.is_empty() && trailing_nl {
        out.push_str(nl);
    }
    out
}

/// Returns `None` when `project.godot` cannot be parsed cleanly as a Godot 4 config,
/// `Some(None)` when a WakaTime plugin is already enabled, or `Some(Some(updated))`.
pub fn enable_in_project_godot(text: &str) -> Option<Option<String>> {
    let mut parsed = parse_project_godot(text)?;
    match parsed.editor_plugins {
        Some(ep) => {
            if ep.enabled.iter().any(|p| p.to_ascii_lowercase().contains("wakatime")) {
                return Some(None);
            }
            let mut items = ep.enabled;
            items.push(PLUGIN_CFG.to_string());
            let line = format!("enabled={}", format_packed_string_array(&items));
            if let Some(idx) = ep.enabled_line {
                parsed.lines[idx] = line;
            } else {
                let last = (ep.header..ep.end).rev().find(|&i| !parsed.lines[i].trim().is_empty()).unwrap_or(ep.header);
                if last == ep.header {
                    let has_following = ep.end < parsed.lines.len();
                    if ep.header + 1 < ep.end && parsed.lines[ep.header + 1].trim().is_empty() {
                        if has_following && ep.header + 2 == ep.end {
                            parsed.lines.insert(ep.header + 2, String::new());
                        }
                        parsed.lines.insert(ep.header + 2, line);
                    } else {
                        if has_following {
                            parsed.lines.insert(ep.header + 1, String::new());
                        }
                        parsed.lines.insert(ep.header + 1, line);
                        parsed.lines.insert(ep.header + 1, String::new());
                    }
                } else {
                    parsed.lines.insert(last + 1, line);
                }
            }
            Some(Some(join_lines(&parsed.lines, parsed.nl, parsed.trailing_nl)))
        }
        None => {
            if parsed.lines.last().is_some_and(|l| !l.trim().is_empty()) {
                parsed.lines.push(String::new());
            }
            parsed.lines.push("[editor_plugins]".into());
            parsed.lines.push(String::new());
            parsed.lines.push(format!("enabled={}", format_packed_string_array(&[PLUGIN_CFG.into()])));
            Some(Some(join_lines(&parsed.lines, parsed.nl, true)))
        }
    }
}

/// Returns `None` when `project.godot` cannot be parsed cleanly, `Some(None)` when our plugin is not enabled,
/// or `Some(Some(updated))` with only our plugin removed.
pub fn disable_in_project_godot(text: &str) -> Option<Option<String>> {
    let mut parsed = parse_project_godot(text)?;
    let Some(ep) = parsed.editor_plugins else {
        return Some(None);
    };
    let Some(idx) = ep.enabled_line else {
        return Some(None);
    };
    let before = ep.enabled.len();
    let kept: Vec<String> = ep.enabled.into_iter().filter(|p| p != PLUGIN_CFG).collect();
    if kept.len() == before {
        return Some(None);
    }
    if !kept.is_empty() {
        parsed.lines[idx] = format!("enabled={}", format_packed_string_array(&kept));
    } else if ep.other_content {
        parsed.lines.remove(idx);
    } else {
        let start = if ep.end == parsed.lines.len() && ep.header > 0 && parsed.lines[ep.header - 1].trim().is_empty() {
            ep.header - 1
        } else {
            ep.header
        };
        parsed.lines.drain(start..ep.end);
    }
    Some(Some(join_lines(&parsed.lines, parsed.nl, parsed.trailing_nl)))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);

    impl Temp {
        fn new(tag: &str) -> Temp {
            let dir = std::env::temp_dir().join(format!("kairos-godot-{tag}-{}", std::process::id()));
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

    const BASE_PROJECT: &str = "\
; Engine configuration file.
; Format:
;   [section] ; section goes between []
;   param=value ; assign values to parameters

config_version=5

[application]

config/name=\"My Game\"
config/features=PackedStringArray(\"4.5\", \"Forward Plus\")

[input]

jump={
\"deadzone\": 0.5,
\"events\": [Object(InputEventKey,\"resource_name\":\"\",\"keycode\":32,\"script\":null)
]
}

[rendering]

renderer/rendering_method=\"mobile\"
";

    #[test]
    fn enables_and_disables_in_a_project_without_editor_plugins() {
        let enabled = enable_in_project_godot(BASE_PROJECT).unwrap().unwrap();
        assert!(enabled.starts_with(BASE_PROJECT));
        assert!(enabled.ends_with(&format!("\n[editor_plugins]\n\nenabled=PackedStringArray(\"{PLUGIN_CFG}\")\n")));
        assert_eq!(enable_in_project_godot(&enabled), Some(None), "already enabled");
        let disabled = disable_in_project_godot(&enabled).unwrap().unwrap();
        assert_eq!(disabled, BASE_PROJECT, "roundtrip restores the file exactly");
        assert_eq!(disable_in_project_godot(&disabled), Some(None));
    }

    #[test]
    fn appends_to_and_removes_from_existing_editor_plugins() {
        let before = "\
config_version=5

[application]

config/name=\"My Game\"

[editor_plugins]

enabled=PackedStringArray(\"res://addons/dialogic/plugin.cfg\")

[rendering]

renderer/rendering_method=\"mobile\"
";
        let enabled = enable_in_project_godot(before).unwrap().unwrap();
        assert!(enabled.contains("enabled=PackedStringArray(\"res://addons/dialogic/plugin.cfg\", \"res://addons/godot_super-wakatime/plugin.cfg\")"));
        assert_eq!(disable_in_project_godot(&enabled).unwrap().unwrap(), before);
    }

    #[test]
    fn preserves_crlf_and_handles_empty_editor_plugins() {
        let crlf = "config_version=5\r\n\r\n[application]\r\n\r\nconfig/name=\"Game\"\r\n";
        let enabled = enable_in_project_godot(crlf).unwrap().unwrap();
        assert!(enabled.contains("\r\n[editor_plugins]\r\n\r\nenabled=PackedStringArray("));
        assert!(!enabled.replace("\r\n", "").contains('\n'));
        assert_eq!(disable_in_project_godot(&enabled).unwrap().unwrap(), crlf);

        let empty_list = "config_version=5\n\n[editor_plugins]\n\nenabled=PackedStringArray()\n";
        let enabled = enable_in_project_godot(empty_list).unwrap().unwrap();
        assert!(enabled.contains(&format!("enabled=PackedStringArray(\"{PLUGIN_CFG}\")")));

        let empty_section = "config_version=5\n\n[editor_plugins]\n\n[rendering]\n\nrenderer/rendering_method=\"mobile\"\n";
        let enabled = enable_in_project_godot(empty_section).unwrap().unwrap();
        assert!(enabled.contains(&format!("[editor_plugins]\n\nenabled=PackedStringArray(\"{PLUGIN_CFG}\")\n\n[rendering]")));
    }

    #[test]
    fn refuses_unparseable_or_non_godot4_project_files() {
        let godot3 = "config_version=4\n\n[application]\n\nconfig/name=\"Old\"\n";
        assert_eq!(enable_in_project_godot(godot3), None);

        let unclosed_brace = "config_version=5\n\n[input]\n\njump={\n\"deadzone\": 0.5\n";
        assert_eq!(enable_in_project_godot(unclosed_brace), None);

        let unclosed_string = "config_version=5\n\n[application]\n\nconfig/name=\"broken\n";
        assert_eq!(enable_in_project_godot(unclosed_string), None);

        let garbage = "config_version=5\n\nnot a key value line\n";
        assert_eq!(enable_in_project_godot(garbage), None);

        let bad_array = "config_version=5\n\n[editor_plugins]\n\nenabled=PoolStringArray(\"res://addons/a/plugin.cfg\")\n";
        assert_eq!(enable_in_project_godot(bad_array), None);

        let dup_section = "config_version=5\n\n[editor_plugins]\n\nenabled=PackedStringArray()\n\n[editor_plugins]\n";
        assert_eq!(enable_in_project_godot(dup_section), None);

        let nul = "config_version=5\0\n";
        assert_eq!(enable_in_project_godot(nul), None);
    }

    #[test]
    fn skips_when_any_wakatime_plugin_is_already_enabled() {
        let other = "config_version=5\n\n[editor_plugins]\n\nenabled=PackedStringArray(\"res://addons/wakatime/plugin.cfg\")\n";
        assert_eq!(enable_in_project_godot(other), Some(None));
    }

    #[test]
    fn ignores_brackets_and_comments_inside_strings_and_comments() {
        let tricky = "\
; don't choke on ( or \" in comments
config_version=5

[application]

config/name=\"A [editor_plugins] ; Game\"
config/description=\"line 1
[editor_plugins]
line 3\"
";
        let enabled = enable_in_project_godot(tricky).unwrap().unwrap();
        assert!(enabled.starts_with(tricky));
        assert_eq!(disable_in_project_godot(&enabled).unwrap().unwrap(), tricky);
    }

    #[test]
    fn embedded_addon_includes_license_and_plugin_metadata() {
        let names: Vec<&str> = FILES.iter().map(|(n, _)| *n).collect();
        assert!(names.contains(&"LICENSE"));
        assert!(names.contains(&"plugin.cfg"));
        assert!(names.contains(&"godot_super-wakatime.gd"));
        let license = FILES.iter().find(|(n, _)| *n == "LICENSE").unwrap().1;
        assert!(license.contains("MIT License") && license.contains("Bartosz Budnik"));
        let cfg = FILES.iter().find(|(n, _)| *n == "plugin.cfg").unwrap().1;
        assert!(cfg.contains(&format!("version=\"{VERSION}\"")));
    }

    #[test]
    fn ensure_addon_writes_records_and_uninstall_reverts_cleanly() {
        let t = Temp::new("roundtrip");
        let data = t.0.join("data");
        let proj = t.0.join("mygame");
        fs::create_dir_all(&proj).unwrap();
        fs::write(proj.join("project.godot"), BASE_PROJECT).unwrap();

        assert_eq!(ensure_addon(&data, &proj).unwrap(), Outcome::Added);
        for (name, content) in FILES {
            assert_eq!(fs::read_to_string(proj.join("addons").join(ADDON_DIR).join(name)).unwrap(), content);
        }
        let edited = fs::read_to_string(proj.join("project.godot")).unwrap();
        assert!(edited.contains(PLUGIN_CFG));
        let records = load(&data);
        assert_eq!(records.len(), 1);
        assert!(records[0].created_addons_dir);

        assert_eq!(ensure_addon(&data, &proj).unwrap(), Outcome::AlreadyRecorded);

        // Even if the person manually removes the addon folder, Kairos remembers it already tried this project.
        fs::remove_dir_all(proj.join("addons").join(ADDON_DIR)).unwrap();
        assert_eq!(ensure_addon(&data, &proj).unwrap(), Outcome::AlreadyRecorded);
        assert!(!proj.join("addons").join(ADDON_DIR).exists());

        // Restore folder and run uninstall.
        fs::create_dir_all(proj.join("addons").join(ADDON_DIR)).unwrap();
        fs::write(proj.join("addons").join(ADDON_DIR).join("plugin.cfg"), "test").unwrap();
        assert!(remove_all(&data));
        assert!(load(&data).is_empty());
        assert!(!proj.join("addons").exists(), "addons dir created by Kairos is removed when empty");
        assert_eq!(fs::read_to_string(proj.join("project.godot")).unwrap(), BASE_PROJECT);
    }

    #[test]
    fn never_overwrites_an_existing_addon_or_touches_other_addons_on_uninstall() {
        let t = Temp::new("existing");
        let data = t.0.join("data");

        // Pre-existing godot_super-wakatime (even disabled in project.godot) is never touched.
        let p1 = t.0.join("p1");
        fs::create_dir_all(p1.join("addons").join(ADDON_DIR)).unwrap();
        fs::write(p1.join("addons").join(ADDON_DIR).join("plugin.cfg"), "mine").unwrap();
        fs::write(p1.join("project.godot"), BASE_PROJECT).unwrap();
        assert_eq!(ensure_addon(&data, &p1).unwrap(), Outcome::AlreadyThere);
        assert_eq!(fs::read_to_string(p1.join("addons").join(ADDON_DIR).join("plugin.cfg")).unwrap(), "mine");
        assert_eq!(fs::read_to_string(p1.join("project.godot")).unwrap(), BASE_PROJECT);
        assert!(load(&data).is_empty());

        // Pre-existing different wakatime addon folder is never touched.
        let p2 = t.0.join("p2");
        fs::create_dir_all(p2.join("addons/WakaTime")).unwrap();
        fs::write(p2.join("project.godot"), BASE_PROJECT).unwrap();
        assert_eq!(ensure_addon(&data, &p2).unwrap(), Outcome::AlreadyThere);
        assert!(!p2.join("addons").join(ADDON_DIR).exists());
        assert!(load(&data).is_empty());

        // Project with another addon keeps that addon after install + uninstall.
        let p3 = t.0.join("p3");
        fs::create_dir_all(p3.join("addons/dialogic")).unwrap();
        fs::write(p3.join("addons/dialogic/plugin.cfg"), "dialogic").unwrap();
        let p3_cfg = "config_version=5\n\n[editor_plugins]\n\nenabled=PackedStringArray(\"res://addons/dialogic/plugin.cfg\")\n";
        fs::write(p3.join("project.godot"), p3_cfg).unwrap();
        assert_eq!(ensure_addon(&data, &p3).unwrap(), Outcome::Added);
        assert!(!load(&data)[0].created_addons_dir);
        assert!(remove_all(&data));
        assert!(!p3.join("addons").join(ADDON_DIR).exists());
        assert_eq!(fs::read_to_string(p3.join("addons/dialogic/plugin.cfg")).unwrap(), "dialogic");
        assert_eq!(fs::read_to_string(p3.join("project.godot")).unwrap(), p3_cfg);
    }

    #[test]
    fn unparseable_project_godot_leaves_nothing_in_the_project() {
        let t = Temp::new("bad");
        let data = t.0.join("data");
        let proj = t.0.join("broken");
        fs::create_dir_all(&proj).unwrap();
        let bad = "config_version=5\n\n[editor_plugins]\n\nenabled=broken(\n";
        fs::write(proj.join("project.godot"), bad).unwrap();

        assert_eq!(ensure_addon(&data, &proj).unwrap(), Outcome::Unparseable);
        assert!(!proj.join("addons").exists());
        assert_eq!(fs::read_to_string(proj.join("project.godot")).unwrap(), bad);
        assert!(load(&data).is_empty());
    }

    #[test]
    fn expected_cli_matches_godot_super_wakatime_paths() {
        let home = Path::new("/home/ada");
        assert_eq!(
            expected_wakatime_cli_in(home, "linux-amd64"),
            home.join(".wakatime").join("wakatime-cli-linux-amd64")
        );
        assert_eq!(
            expected_wakatime_cli_in(home, "windows-amd64"),
            home.join(".wakatime").join("wakatime-cli-windows-amd64.exe")
        );
    }

    #[test]
    fn setting_defaults_on_and_off_stops_new_projects() {
        let t = Temp::new("setting");
        let data = t.0.join("data");
        let proj = t.0.join("game");
        fs::create_dir_all(&proj).unwrap();
        fs::write(proj.join("project.godot"), BASE_PROJECT).unwrap();

        assert!(enabled(&data), "defaults to on");
        set_enabled(&data, false);
        assert!(!enabled(&data));
        assert_eq!(ensure_addon(&data, &proj).unwrap(), Outcome::Skipped);
        assert!(!proj.join("addons").exists());
        assert_eq!(fs::read_to_string(proj.join("project.godot")).unwrap(), BASE_PROJECT);

        set_enabled(&data, true);
        assert!(enabled(&data));
        assert_eq!(ensure_addon(&data, &proj).unwrap(), Outcome::Added);
        assert!(proj.join("addons").join(ADDON_DIR).is_dir());
    }
}
