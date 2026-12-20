use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use kairos_core::paths;
use serde::{Deserialize, Serialize};

/// Hackatime's plugin for VS Code and the editors built on it, the one Hackatime's installer adds.
const EXTENSION: &str = "hackatime.hackatime-time-tracker";
const EXTENSIONS_WITH_HEARTBEATS: [&str; 2] = ["wakatime.vscode-wakatime", EXTENSION];
const JETBRAINS_PLUGIN: &str = "com.wakatime.intellij.plugin";
const ADDED: &str = "editor-plugins.json";
/// How long a JetBrains launcher that hands off and returns early gets to finish putting the plugin in.
const JETBRAINS_WAIT: Duration = Duration::from_secs(30);
/// An editor's command line prints its extensions in a second or two.
const LIST_WAIT: Duration = Duration::from_secs(20);
const CHANGE_WAIT: Duration = Duration::from_secs(120);

struct Code {
    name: &'static str,
    cli: &'static str,
    mac_app: &'static str,
    win_folder: &'static str,
    // Where its extensions.json lives under the home folder, when that's known for sure.
    ext_dir: Option<&'static str>,
}

const CODE: [Code; 7] = [
    Code { name: "VS Code", cli: "code", mac_app: "Visual Studio Code", win_folder: "Microsoft VS Code", ext_dir: Some(".vscode") },
    Code { name: "Cursor", cli: "cursor", mac_app: "Cursor", win_folder: "cursor", ext_dir: Some(".cursor") },
    Code { name: "Windsurf", cli: "windsurf", mac_app: "Windsurf", win_folder: "Windsurf", ext_dir: Some(".windsurf") },
    Code { name: "Antigravity", cli: "antigravity", mac_app: "Antigravity", win_folder: "Antigravity", ext_dir: Some(".antigravity") },
    Code { name: "Antigravity IDE", cli: "antigravity-ide", mac_app: "Antigravity IDE", win_folder: "Antigravity IDE", ext_dir: None },
    Code { name: "VSCodium", cli: "codium", mac_app: "VSCodium", win_folder: "VSCodium", ext_dir: Some(".vscode-oss") },
    Code { name: "Trae", cli: "trae", mac_app: "Trae", win_folder: "Trae", ext_dir: Some(".trae") },
];

struct JetBrains {
    name: &'static str,
    /// The start of the IDE's config folder names, `IntelliJIdea2025.1` and the like.
    codes: &'static [&'static str],
    cli: &'static str,
}

const JETBRAINS: [JetBrains; 10] = [
    JetBrains { name: "IntelliJ IDEA", codes: &["IntelliJIdea", "IdeaIC"], cli: "idea" },
    JetBrains { name: "PyCharm", codes: &["PyCharm", "PyCharmCE"], cli: "pycharm" },
    JetBrains { name: "WebStorm", codes: &["WebStorm"], cli: "webstorm" },
    JetBrains { name: "GoLand", codes: &["GoLand"], cli: "goland" },
    JetBrains { name: "RustRover", codes: &["RustRover"], cli: "rustrover" },
    JetBrains { name: "RubyMine", codes: &["RubyMine"], cli: "rubymine" },
    JetBrains { name: "PhpStorm", codes: &["PhpStorm"], cli: "phpstorm" },
    JetBrains { name: "CLion", codes: &["CLion"], cli: "clion" },
    JetBrains { name: "DataGrip", codes: &["DataGrip"], cli: "datagrip" },
    JetBrains { name: "Rider", codes: &["Rider"], cli: "rider" },
];

/// A plugin Kairos added, so uninstall can take out exactly that.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Added {
    Extension { editor: String, cli: PathBuf, id: String },
    Folder { editor: String, path: PathBuf },
}

/// An editor found without a plugin that sends heartbeats.
struct Missing {
    name: &'static str,
    cli: PathBuf,
    jetbrains: Option<&'static JetBrains>,
}

/// Adds Hackatime's plugin to the editors that have no WakaTime or Hackatime plugin yet. Hack Club's hours come from
/// Hackatime, so this isn't a question, and each one is said and recorded so uninstall takes out exactly these.
pub fn add_missing() {
    let Some(home) = dirs::home_dir() else { return };
    let missing = missing(&home);
    if missing.is_empty() {
        return;
    }
    let data = paths::data_dir();
    let rec_lock = std::sync::Mutex::new(());
    thread::scope(|s| {
        for m in missing {
            let home = &home;
            let data = &data;
            let rec_lock = &rec_lock;
            s.spawn(move || {
                let added = match m.jetbrains {
                    None => add_extension(m.name, &m.cli),
                    Some(ide) => add_jetbrains(ide, &m.cli, home),
                };
                let res = added.and_then(|a| {
                    let _g = rec_lock.lock().unwrap_or_else(|e| e.into_inner());
                    record(data, a)
                });
                match res {
                    Ok(()) => println!("Added Hackatime's plugin to {}. It starts the next time you open it.", m.name),
                    Err(e) => println!("Could not add Hackatime's plugin to {}: {e:#}", m.name),
                }
            });
        }
    });
}

/// Asks before taking out the plugins Kairos added, and never touches others. Enter (or no terminal) keeps them when the
/// editors send to Hackatime, so leaving Kairos doesn't stop someone's Hackatime hours, and takes them out when they don't,
/// since the plugin would then ask for a key at every start.
pub fn remove_added(on_hackatime: bool) {
    let data = paths::data_dir();
    let added = load(&data);
    let has_godot = !kairos_core::godot::load(&data).is_empty();
    if added.is_empty() && !has_godot {
        return;
    }
    let remove = if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        print!("{}", question(&added, has_godot, on_hackatime));
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        let read = std::io::stdin().lock().read_line(&mut line).unwrap_or(0);
        answer(if read == 0 { "" } else { &line }, !on_hackatime)
    } else {
        !on_hackatime
    };
    for line in forget_added(&data, remove) {
        println!("{line}");
    }
}

fn editor(added: &Added) -> &str {
    match added {
        Added::Extension { editor, .. } | Added::Folder { editor, .. } => editor,
    }
}

fn question(added: &[Added], has_godot: bool, on_hackatime: bool) -> String {
    let mut names: Vec<&str> = Vec::new();
    for a in added {
        if !names.contains(&editor(a)) {
            names.push(editor(a));
        }
    }
    if has_godot && !names.contains(&"Godot") {
        names.push("Godot");
    }
    let names = match names.split_last() {
        Some((last, [])) => last.to_string(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
        None => String::new(),
    };
    format!("Kairos added Hackatime's plugin to {names}. Remove it? {} ", if on_hackatime { "[y/N]" } else { "[Y/n]" })
}

fn answer(line: &str, default: bool) -> bool {
    match line.trim().to_lowercase().chars().next() {
        Some('y') => true,
        Some('n') => false,
        _ => default,
    }
}

fn forget_added(data: &Path, remove: bool) -> Vec<String> {
    let mut out = Vec::new();
    let has_godot = !kairos_core::godot::load(data).is_empty();
    if remove {
        for a in load(data) {
            let editor = editor(&a);
            out.push(if take_out(&a) {
                format!("Took Hackatime's plugin out of {editor}.")
            } else {
                format!("Could not take Hackatime's plugin out of {editor}. Remove it in the editor's plugin settings if you don't want it.")
            });
        }
        if has_godot {
            out.push(if kairos_core::godot::remove_all(data) {
                "Took Hackatime's plugin out of Godot.".into()
            } else {
                "Could not take Hackatime's plugin out of Godot. Remove it in the editor's plugin settings if you don't want it.".into()
            });
        }
    } else if has_godot {
        kairos_core::godot::forget(data);
    }
    let _ = fs::remove_file(data.join(ADDED));
    out
}

fn take_out(added: &Added) -> bool {
    match added {
        Added::Extension { cli, id, .. } => !cli.exists() || code(cli, &["--uninstall-extension", id], CHANGE_WAIT).is_some(),
        Added::Folder { path, .. } => !path.exists() || if path.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) }.is_ok(),
    }
}

fn missing(home: &Path) -> Vec<Missing> {
    let mut out = Vec::new();
    let found_code: Vec<(&Code, PathBuf)> = CODE
        .iter()
        .filter_map(|c| find(c.cli, &code_fallbacks(c, home)).map(|cli| (c, cli)))
        .collect();
    if !found_code.is_empty() {
        let checked: Vec<Option<Missing>> = thread::scope(|s| {
            let handles: Vec<_> = found_code
                .into_iter()
                .map(|(c, cli)| {
                    s.spawn(move || {
                        if c.ext_dir.is_some_and(|d| ext_json_has_heartbeats(&home.join(d).join("extensions/extensions.json"))) {
                            return None;
                        }
                        (code_has_heartbeats(&cli) == Some(false)).then_some(Missing { name: c.name, cli, jetbrains: None })
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().ok().flatten()).collect()
        });
        out.extend(checked.into_iter().flatten());
    }
    for ide in &JETBRAINS {
        let Some(cli) = jetbrains_cli(ide, home) else { continue };
        if jetbrains_dirs(ide, home).last().is_some_and(|newest| wakatime_plugins(newest).is_empty()) {
            out.push(Missing { name: ide.name, cli, jetbrains: Some(ide) });
        }
    }
    out
}

fn add_extension(editor: &str, cli: &Path) -> Result<Added> {
    let added = code(cli, &["--install-extension", EXTENSION], CHANGE_WAIT).is_some() && code_has_heartbeats(cli) == Some(true);
    if !added {
        anyhow::bail!("{} --install-extension {EXTENSION} did not finish", cli.display());
    }
    Ok(Added::Extension { editor: editor.into(), cli: cli.into(), id: EXTENSION.into() })
}

fn add_jetbrains(ide: &JetBrains, cli: &Path, home: &Path) -> Result<Added> {
    let before: Vec<PathBuf> = jetbrains_dirs(ide, home).iter().flat_map(|d| wakatime_plugins(d)).collect();
    let ran = run(cli, &["installPlugins", JETBRAINS_PLUGIN]);
    let deadline = Instant::now() + if ran { JETBRAINS_WAIT } else { Duration::ZERO };
    let mut waiting = false;
    let new = loop {
        let new = jetbrains_dirs(ide, home).iter().flat_map(|d| wakatime_plugins(d)).find(|p| !before.contains(p));
        if new.is_some() || Instant::now() >= deadline {
            break new;
        }
        if !waiting {
            println!("Waiting for {} to finish adding it...", ide.name);
            waiting = true;
        }
        thread::sleep(Duration::from_secs(1));
    };
    match new {
        Some(path) => Ok(Added::Folder { editor: ide.name.into(), path }),
        None if ran => anyhow::bail!("close {} and run kairos install again", ide.name),
        None => anyhow::bail!("{} installPlugins {JETBRAINS_PLUGIN} did not finish (close {} first)", cli.display(), ide.name),
    }
}

fn sends_heartbeats(id: &str) -> bool {
    EXTENSIONS_WITH_HEARTBEATS.iter().any(|w| id.trim().eq_ignore_ascii_case(w))
}

/// Fast path: reads the editor's `extensions.json` on disk (0.1 ms) instead of booting Electron via `--list-extensions`
/// (1-3 s). Only trusts a positive hit; falls back to the CLI when absent or unreadable.
fn ext_json_has_heartbeats(path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(path) else { return false };
    let Ok(serde_json::Value::Array(entries)) = serde_json::from_str::<serde_json::Value>(&text) else { return false };
    entries.iter().any(|e| {
        e.get("identifier")
            .and_then(|i| i.get("id"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(sends_heartbeats)
    })
}

/// None when the program doesn't print a list of extensions. Then it isn't an editor's command line, and nothing
/// else is run on it.
fn code_has_heartbeats(cli: &Path) -> Option<bool> {
    code(cli, &["--list-extensions"], LIST_WAIT).map(|list| list.lines().any(sends_heartbeats))
}

/// Where JetBrains IDEs keep each version's settings, and the plugins folder for a version's folder name.
fn jetbrains_layout(home: &Path) -> (PathBuf, impl Fn(&str) -> PathBuf) {
    let (config, plugins) = if cfg!(windows) {
        let appdata = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| home.join("AppData").join("Roaming"));
        (appdata.join("JetBrains"), None)
    } else if cfg!(target_os = "macos") {
        (home.join("Library/Application Support/JetBrains"), None)
    } else {
        (home.join(".config/JetBrains"), Some(home.join(".local/share/JetBrains")))
    };
    let base = config.clone();
    (config, move |name: &str| match &plugins {
        Some(dir) => dir.join(name),
        None => base.join(name).join("plugins"),
    })
}

/// The plugins folder of each installed version of the IDE, oldest first.
fn jetbrains_dirs(ide: &JetBrains, home: &Path) -> Vec<PathBuf> {
    let (config, plugins) = jetbrains_layout(home);
    let Ok(dir) = fs::read_dir(&config) else { return Vec::new() };
    let mut found: Vec<(String, String)> = dir
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter_map(|name| {
            let version = ide.codes.iter().find_map(|c| name.strip_prefix(c).filter(|v| v.starts_with(|ch: char| ch.is_ascii_digit())))?;
            Some((version.to_string(), name))
        })
        .collect();
    found.sort();
    found.into_iter().map(|(_, name)| plugins(&name)).collect()
}

/// A plugin is a folder or, like WakaTime from the marketplace, a single jar.
fn wakatime_plugins(plugins: &Path) -> Vec<PathBuf> {
    let Ok(dir) = fs::read_dir(plugins) else { return Vec::new() };
    let wakatime = |p: &Path| p.file_name().is_some_and(|n| n.to_string_lossy().to_lowercase().contains("wakatime"));
    let plugin = |p: &Path| p.is_dir() || p.extension().is_some_and(|e| e.eq_ignore_ascii_case("jar"));
    dir.flatten().map(|e| e.path()).filter(|p| wakatime(p) && plugin(p)).collect()
}

fn code_fallbacks(c: &Code, home: &Path) -> Vec<PathBuf> {
    if cfg!(windows) {
        let file = format!("{}.cmd", c.cli);
        [std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Programs")), std::env::var_os("ProgramFiles").map(PathBuf::from)]
            .into_iter()
            .flatten()
            .flat_map(|d| [d.join(c.win_folder).join("bin").join(&file), d.join(c.win_folder).join("resources/app/bin").join(&file)])
            .collect()
    } else if cfg!(target_os = "macos") {
        let app = format!("Applications/{}.app/Contents/Resources/app/bin/{}", c.mac_app, c.cli);
        vec![Path::new("/").join(&app), home.join(&app)]
    } else {
        vec![PathBuf::from("/snap/bin").join(c.cli), home.join(".local/bin").join(c.cli)]
    }
}

/// The IDE's own launcher comes before the PATH and Toolbox's scripts, which can hand off to the app and return before
/// the plugin is in.
fn jetbrains_cli(ide: &JetBrains, home: &Path) -> Option<PathBuf> {
    let (launchers, scripts) = jetbrains_fallbacks(ide, home);
    launchers
        .into_iter()
        .find(|p| p.is_file())
        .or_else(|| on_path(ide.cli, std::env::var_os("PATH")?))
        .or_else(|| scripts.into_iter().find(|p| p.is_file()))
}

/// Launchers inside the folders IDEs are installed in (newest name first), and Toolbox's script.
fn jetbrains_fallbacks(ide: &JetBrains, home: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (parents, inside, script) = if cfg!(windows) {
        let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| home.join("AppData").join("Local"));
        let mut parents = vec![local.join("Programs")];
        parents.extend(std::env::var_os("ProgramFiles").map(|d| PathBuf::from(d).join("JetBrains")));
        (parents, vec![format!("bin/{}64.exe", ide.cli)], local.join("JetBrains/Toolbox/scripts").join(format!("{}.cmd", ide.cli)))
    } else if cfg!(target_os = "macos") {
        let script = home.join("Library/Application Support/JetBrains/Toolbox/scripts").join(ide.cli);
        (vec![PathBuf::from("/Applications"), home.join("Applications")], vec![format!("Contents/MacOS/{}", ide.cli)], script)
    } else {
        let toolbox = home.join(".local/share/JetBrains/Toolbox");
        let inside = vec![format!("bin/{}", ide.cli), format!("bin/{}.sh", ide.cli)];
        (vec![toolbox.join("apps"), PathBuf::from("/opt")], inside, toolbox.join("scripts").join(ide.cli))
    };
    let mut folders: Vec<PathBuf> = parents.iter().filter_map(|p| fs::read_dir(p).ok()).flatten().flatten().map(|e| e.path()).collect();
    folders.sort_by(|a, b| b.cmp(a));
    let launchers = folders.iter().flat_map(|f| inside.iter().map(move |i| f.join(i))).collect();
    (launchers, vec![script])
}

fn find(name: &str, fallbacks: &[PathBuf]) -> Option<PathBuf> {
    on_path(name, std::env::var_os("PATH")?).or_else(|| fallbacks.iter().find(|p| p.is_file()).cloned())
}

fn on_path(name: &str, path: OsString) -> Option<PathBuf> {
    let names: Vec<String> = if cfg!(windows) { [".cmd", ".exe", ".bat"].iter().map(|x| format!("{name}{x}")).collect() } else { vec![name.into()] };
    std::env::split_paths(&path).flat_map(|d| names.iter().map(move |n| d.join(n))).find(|p| p.is_file())
}

fn command(cli: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(cli);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

fn run(cli: &Path, args: &[&str]) -> bool {
    command(cli, args).status().is_ok_and(|s| s.success())
}

/// What an editor's command line printed, when it ended well within `wait`. A program with an editor's name can be
/// the app itself (Antigravity 2), which opens a window for any argument and stays open. ELECTRON_RUN_AS_NODE makes
/// such an app quit at once instead, and one that opens anyway is stopped when the wait is over.
fn code(cli: &Path, args: &[&str], wait: Duration) -> Option<String> {
    let mut child = command(cli, args).env("ELECTRON_RUN_AS_NODE", "1").stdout(Stdio::piped()).spawn().ok()?;
    let mut out = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = out.read_to_end(&mut bytes);
        let _ = tx.send(bytes);
    });
    let deadline = Instant::now() + wait;
    let mut pause_ms = 10u64;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(pause_ms));
                pause_ms = (pause_ms * 2).min(50);
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let bytes = rx.recv_timeout(Duration::from_secs(2)).ok().filter(|_| status.success())?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn load(data: &Path) -> Vec<Added> {
    fs::read_to_string(data.join(ADDED)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn record(data: &Path, added: Added) -> Result<()> {
    let mut all = load(data);
    if !all.contains(&added) {
        all.push(added);
    }
    fs::create_dir_all(data).with_context(|| format!("creating {}", data.display()))?;
    let target = data.join(ADDED);
    let tmp = target.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_string_pretty(&all)?).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, &target).with_context(|| format!("writing {}", target.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);

    impl Temp {
        fn new(tag: &str) -> Temp {
            let dir = std::env::temp_dir().join(format!("kairos-editors-{tag}-{}", std::process::id()));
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

    #[cfg(unix)]
    fn script(cli: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(cli, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(cli, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn an_editor_is_asked_for_its_own_list() {
        let t = Temp::new("list");
        let cli = t.0.join("code");
        script(&cli, "echo rust-lang.rust-analyzer");
        assert_eq!(code_has_heartbeats(&cli), Some(false));
        script(&cli, "printf 'rust-lang.rust-analyzer\\nWakaTime.vscode-wakatime\\n'");
        assert_eq!(code_has_heartbeats(&cli), Some(true));
        script(&cli, "exit 1");
        assert_eq!(code_has_heartbeats(&cli), None, "no list, so not an editor's command line");
        script(&cli, "echo $ELECTRON_RUN_AS_NODE");
        assert_eq!(code(&cli, &[], LIST_WAIT).as_deref(), Some("1\n"));
    }

    #[cfg(unix)]
    #[test]
    fn a_program_that_stays_open_is_stopped_and_gets_no_plugin() {
        let t = Temp::new("open");
        let cli = t.0.join("antigravity");
        script(&cli, "exec sleep 30");
        let started = Instant::now();
        assert_eq!(code(&cli, &["--list-extensions"], Duration::from_millis(300)), None);
        assert!(started.elapsed() < Duration::from_secs(10));
        script(&cli, "exit 0");
        assert!(add_extension("Antigravity", &cli).is_err(), "it ended well and added nothing");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_jetbrains_ides_own_launcher_comes_before_toolboxs_script() {
        let t = Temp::new("launcher");
        let home = &t.0;
        let idea = &JETBRAINS[0];
        let toolbox = home.join(".local/share/JetBrains/Toolbox");
        fs::create_dir_all(toolbox.join("scripts")).unwrap();
        fs::write(toolbox.join("scripts/idea"), "").unwrap();
        let (launchers, scripts) = jetbrains_fallbacks(idea, home);
        assert_eq!(launchers.iter().find(|p| p.is_file()), None);
        assert_eq!(scripts, vec![toolbox.join("scripts/idea")]);
        for app in ["intellij-idea-community-edition", "intellij-idea-ultimate", "pycharm-community"] {
            fs::create_dir_all(toolbox.join("apps").join(app).join("bin")).unwrap();
        }
        fs::write(toolbox.join("apps/intellij-idea-community-edition/bin/idea.sh"), "").unwrap();
        fs::write(toolbox.join("apps/intellij-idea-ultimate/bin/idea"), "").unwrap();
        fs::write(toolbox.join("apps/pycharm-community/bin/pycharm.sh"), "").unwrap();
        let (launchers, _) = jetbrains_fallbacks(idea, home);
        assert_eq!(launchers.into_iter().find(|p| p.is_file()), Some(toolbox.join("apps/intellij-idea-ultimate/bin/idea")));
    }

    #[cfg(not(windows))]
    #[test]
    fn jetbrains_versions_and_their_wakatime_plugins() {
        let t = Temp::new("jb");
        let home = &t.0;
        let idea = &JETBRAINS[0];
        assert!(jetbrains_dirs(idea, home).is_empty());
        let (config, plugins) = jetbrains_layout(home);
        for name in ["IntelliJIdea2023.2", "IdeaIC2024.3", "IntelliJIdeaX", "PyCharm2025.1"] {
            fs::create_dir_all(config.join(name)).unwrap();
        }
        let dirs = jetbrains_dirs(idea, home);
        assert_eq!(dirs, vec![plugins("IntelliJIdea2023.2"), plugins("IdeaIC2024.3")], "by version, other IDEs left out");
        let linux = home.join(".local/share/JetBrains/IdeaIC2024.3");
        let mac = home.join("Library/Application Support/JetBrains/IdeaIC2024.3/plugins");
        assert_eq!(dirs[1], if cfg!(target_os = "macos") { mac } else { linux });
        fs::create_dir_all(dirs[1].join("WakaTime")).unwrap();
        fs::create_dir_all(dirs[1].join("rust")).unwrap();
        assert_eq!(wakatime_plugins(&dirs[1]), vec![dirs[1].join("WakaTime")]);
        assert!(wakatime_plugins(&dirs[0]).is_empty());
        fs::create_dir_all(&dirs[0]).unwrap();
        fs::write(dirs[0].join("WakaTime.jar"), "").unwrap();
        fs::write(dirs[0].join("rust.jar"), "").unwrap();
        fs::write(dirs[0].join("WakaTime.jar.bak"), "").unwrap();
        fs::write(dirs[0].join("wakatime.log"), "").unwrap();
        assert_eq!(wakatime_plugins(&dirs[0]), vec![dirs[0].join("WakaTime.jar")]);
    }

    #[test]
    fn the_antigravity_ide_is_looked_for_under_its_own_name() {
        let ide = CODE.iter().find(|c| c.name == "Antigravity IDE").expect("the IDE has an entry");
        let home = Path::new("/home/someone");
        let want = if cfg!(windows) {
            "Antigravity IDE/bin/antigravity-ide.cmd"
        } else if cfg!(target_os = "macos") {
            "Antigravity IDE.app/Contents/Resources/app/bin/antigravity-ide"
        } else {
            ".local/bin/antigravity-ide"
        };
        assert!(code_fallbacks(ide, home).iter().any(|p| p.ends_with(want)), "{:?}", code_fallbacks(ide, home));
    }

    #[test]
    fn programs_are_found_on_the_path_before_the_usual_places() {
        let t = Temp::new("path");
        let (a, b) = (t.0.join("a"), t.0.join("b"));
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let file = if cfg!(windows) { "code.cmd" } else { "code" };
        fs::write(b.join(file), "").unwrap();
        let path = std::env::join_paths([&a, &b]).unwrap();
        assert_eq!(on_path("code", path.clone()), Some(b.join(file)));
        assert_eq!(on_path("cursor", path), None);
    }

    #[cfg(unix)]
    #[test]
    fn added_plugins_are_recorded_once_and_taken_out_again() {
        let t = Temp::new("added");
        let data = t.0.join("data");
        let log = t.0.join("log");
        let cli = t.0.join("code");
        script(&cli, &format!("case $1 in --list-extensions) echo {EXTENSION} ;; *) echo \"$@\" >> '{}' ;; esac", log.display()));

        let a = add_extension("VS Code", &cli).unwrap();
        record(&data, a.clone()).unwrap();
        record(&data, a.clone()).unwrap();
        let folder = t.0.join("plugins").join("WakaTime");
        fs::create_dir_all(&folder).unwrap();
        record(&data, Added::Folder { editor: "PyCharm".into(), path: folder.clone() }).unwrap();
        let jar = t.0.join("plugins").join("WakaTime.jar");
        fs::write(&jar, "").unwrap();
        record(&data, Added::Folder { editor: "WebStorm".into(), path: jar.clone() }).unwrap();
        assert_eq!(
            load(&data),
            vec![a, Added::Folder { editor: "PyCharm".into(), path: folder.clone() }, Added::Folder { editor: "WebStorm".into(), path: jar.clone() }]
        );

        assert!(load(&data).iter().all(take_out));
        assert_eq!(fs::read_to_string(&log).unwrap(), format!("--install-extension {EXTENSION}\n--uninstall-extension {EXTENSION}\n"));
        assert!(!folder.exists());
        assert!(!jar.exists());
    }

    #[cfg(unix)]
    #[test]
    fn added_plugins_stay_unless_the_person_says_remove() {
        let t = Temp::new("kept");
        let data = t.0.join("data");
        let log = t.0.join("log");
        let cli = t.0.join("code");
        script(&cli, &format!("case $1 in --list-extensions) echo {EXTENSION} ;; *) echo \"$@\" >> '{}' ;; esac", log.display()));
        record(&data, add_extension("VS Code", &cli).unwrap()).unwrap();
        let folder = t.0.join("plugins").join("WakaTime");
        fs::create_dir_all(&folder).unwrap();
        record(&data, Added::Folder { editor: "PyCharm".into(), path: folder.clone() }).unwrap();

        assert_eq!(question(&load(&data), false, true), "Kairos added Hackatime's plugin to VS Code and PyCharm. Remove it? [y/N] ");
        assert_eq!(question(&load(&data), false, false), "Kairos added Hackatime's plugin to VS Code and PyCharm. Remove it? [Y/n] ");
        assert_eq!(question(&load(&data), true, true), "Kairos added Hackatime's plugin to VS Code, PyCharm and Godot. Remove it? [y/N] ");
        assert!(forget_added(&data, false).is_empty());
        assert_eq!(fs::read_to_string(&log).unwrap(), format!("--install-extension {EXTENSION}\n"));
        assert!(folder.exists());
        assert!(load(&data).is_empty());
    }

    #[test]
    fn uninstall_removes_or_keeps_godot_addons_kairos_added() {
        let t = Temp::new("godot");
        let data = t.0.join("data");
        let proj = t.0.join("game");
        fs::create_dir_all(&proj).unwrap();
        let cfg = "config_version=5\n\n[application]\n\nconfig/name=\"Game\"\n";
        fs::write(proj.join("project.godot"), cfg).unwrap();

        assert_eq!(kairos_core::godot::ensure_addon(&data, &proj).unwrap(), kairos_core::godot::Outcome::Added);
        assert_eq!(question(&[], true, false), "Kairos added Hackatime's plugin to Godot. Remove it? [Y/n] ");
        let lines = forget_added(&data, true);
        assert_eq!(lines, vec!["Took Hackatime's plugin out of Godot."]);
        assert!(!proj.join("addons").exists());
        assert_eq!(fs::read_to_string(proj.join("project.godot")).unwrap(), cfg);
        assert!(kairos_core::godot::load(&data).is_empty());

        // Re-add and verify keep leaves the addon intact and forgets the record.
        assert_eq!(kairos_core::godot::ensure_addon(&data, &proj).unwrap(), kairos_core::godot::Outcome::Added);
        assert!(forget_added(&data, false).is_empty());
        assert!(proj.join("addons").join(kairos_core::godot::ADDON_DIR).is_dir());
        assert!(kairos_core::godot::load(&data).is_empty());
    }

    #[test]
    fn enter_takes_the_default() {
        for (line, default, remove) in [("\n", false, false), ("", true, true), ("y\n", false, true), (" Yes\n", false, true), ("n\n", true, false), ("maybe\n", false, false)] {
            assert_eq!(answer(line, default), remove, "{line:?} {default}");
        }
    }
}
