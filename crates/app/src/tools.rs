//! The AI tools and editors on this device, found by the files they keep.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, Local, NaiveDate};
use kairos_core::sources::{amp, antigravity, claude, cline, codex, copilot, copilot_cli, cursor, freebuff, fx, gemini, hermes, opencode, pi, qwen, t3code};

pub struct Tool {
    pub name: &'static str,
    pub used: Option<SystemTime>,
}

pub fn ai() -> Vec<Tool> {
    let under = |roots: Vec<PathBuf>, inside: &[&str]| -> Vec<PathBuf> { roots.iter().flat_map(|r| inside.iter().map(|i| r.join(i))).collect() };
    let chats = under(copilot::default_roots(), &["User/workspaceStorage"]).iter().flat_map(|w| each(w, "chatSessions")).collect::<Vec<_>>();
    let extension = |id: &str| cline::hosts().iter().flat_map(|h| named(h, id)).map(|e| e.join("tasks")).collect::<Vec<_>>();
    [
        ("Claude Code", claude::default_roots()),
        ("Codex", codex::default_roots()),
        ("OpenCode", vec![opencode::default_db()]),
        ("T3 Code", t3code::default_dbs()),
        ("Antigravity", antigravity::default_roots()),
        ("Cursor", cursor::default_roots()),
        // These two share their folder with something else, so only chats show they were used.
        ("GitHub Copilot", [chats, under(copilot::default_roots(), &["User/globalStorage/emptyWindowChatSessions"])].concat()),
        ("Gemini CLI", each(&gemini::default_root().join("tmp"), "chats")),
        ("Copilot CLI", copilot_cli::default_roots()),
        ("Cline", extension("saoudrizwan.claude-dev")),
        ("Roo Code", [extension("rooveterinaryinc.roo-cline"), extension("rooveterinaryinc.roo-code-nightly")].concat()),
        ("Kilo", [extension("kilocode.kilo-code"), vec![opencode::kilo_db()]].concat()),
        ("Qwen Code", qwen::default_roots()),
        ("Amp", vec![amp::default_dir()]),
        ("Pi", pi::default_roots()),
        ("Hermes", hermes::default_roots()),
        ("Freebuff", freebuff::default_roots()),
        ("fx", fx::default_roots()),
    ]
    .into_iter()
    .filter_map(|(name, at)| Some(Tool { name, used: Some(at.iter().filter_map(|p| newest(p)).max()?) }))
    .collect()
}

/// `name` in each folder of `dir`.
fn each(dir: &Path, name: &str) -> Vec<PathBuf> {
    std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path().join(name)).collect()
}

/// The folder of an extension, which some systems write in lower case and others don't.
fn named(dir: &Path, id: &str) -> Option<PathBuf> {
    std::fs::read_dir(dir).ok()?.flatten().find(|e| e.file_name().to_string_lossy().eq_ignore_ascii_case(id)).map(|e| e.path())
}

/// Editors that have the Hackatime plugin. Cursor is among the AI tools.
pub fn editors() -> Vec<Tool> {
    let Some(home) = dirs::home_dir() else { return Vec::new() };
    [("VS Code", ".vscode"), ("Windsurf", ".windsurf"), ("VSCodium", ".vscode-oss")]
        .into_iter()
        .filter(|(_, dir)| has_plugin(&home.join(dir).join("extensions")))
        .map(|(name, _)| Tool { name, used: None })
        .collect()
}

fn has_plugin(extensions: &Path) -> bool {
    std::fs::read_dir(extensions).into_iter().flatten().flatten().any(|e| e.file_name().to_string_lossy().to_lowercase().starts_with("wakatime.vscode-wakatime"))
}

/// When a file in there last changed. None without files: an empty folder is no sign anyone used the tool.
fn newest(path: &Path) -> Option<SystemTime> {
    // SQLite puts what is new next to the database first.
    let log = path.with_file_name(format!("{}-wal", path.file_name()?.to_string_lossy()));
    walk(path.to_path_buf(), 5).max(walk(log, 1))
}

fn walk(path: PathBuf, depth: usize) -> Option<SystemTime> {
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if meta.is_file() {
        return meta.modified().ok();
    }
    if !meta.is_dir() || depth == 0 {
        return None;
    }
    std::fs::read_dir(&path).ok()?.flatten().filter_map(|e| walk(e.path(), depth - 1)).max()
}

pub fn last_used(t: SystemTime, today: NaiveDate) -> String {
    let day = DateTime::<Local>::from(t).date_naive();
    match (today - day).num_days() {
        ..=0 => "Last used today".into(),
        1 => "Last used yesterday".into(),
        n @ 2..=30 => format!("Last used {n} days ago"),
        _ => day.format("Last used %b %-d, %Y").to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_counts_as_found_once_it_has_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a/b")).unwrap();
        assert!(newest(dir.path()).is_none());
        assert!(newest(&dir.path().join("missing")).is_none());
        std::fs::write(dir.path().join("a/b/x.jsonl"), "{}").unwrap();
        assert_eq!(last_used(newest(dir.path()).unwrap(), Local::now().date_naive()), "Last used today");
    }

    #[test]
    fn an_extension_is_found_however_its_folder_is_written() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("RooVeterinaryInc.roo-cline")).unwrap();
        assert_eq!(named(dir.path(), "rooveterinaryinc.roo-cline"), Some(dir.path().join("RooVeterinaryInc.roo-cline")));
        assert_eq!(named(dir.path(), "saoudrizwan.claude-dev"), None);
    }

    #[test]
    fn a_databases_log_counts_as_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("x.db");
        assert!(newest(&db).is_none());
        std::fs::write(dir.path().join("x.db-wal"), "1").unwrap();
        assert!(newest(&db).is_some());
    }

    #[test]
    fn only_editors_with_the_plugin_are_listed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("ms-python.python-1")).unwrap();
        assert!(!has_plugin(dir.path()));
        std::fs::create_dir_all(dir.path().join("WakaTime.vscode-wakatime-25.0.0")).unwrap();
        assert!(has_plugin(dir.path()));
    }
}
