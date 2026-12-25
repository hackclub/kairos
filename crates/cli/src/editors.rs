use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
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
/// A JetBrains launcher starts the whole IDE without a window to download the plugin, slow on an old laptop.
const INSTALL_PLUGINS_WAIT: Duration = Duration::from_secs(300);
const BACKFILL: &str = "editor-plugins-backfill.json";
const BACKFILL_TRIES: u32 = 3;
const ADDING: &str = "editor-plugins.lock";

struct Code {
    name: &'static str,
    cli: &'static str,
    mac_app: &'static str,
    win_folder: &'static str,
    // Where its extensions.json lives under the home folder, when that's known for sure.
    ext_dir: Option<&'static str>,
}

const CODE: [Code; 9] = [
    Code { name: "VS Code", cli: "code", mac_app: "Visual Studio Code", win_folder: "Microsoft VS Code", ext_dir: Some(".vscode") },
    Code { name: "Cursor", cli: "cursor", mac_app: "Cursor", win_folder: "cursor", ext_dir: Some(".cursor") },
    Code { name: "Windsurf", cli: "windsurf", mac_app: "Windsurf", win_folder: "Windsurf", ext_dir: Some(".windsurf") },
    Code { name: "Antigravity", cli: "antigravity", mac_app: "Antigravity", win_folder: "Antigravity", ext_dir: Some(".antigravity") },
    Code { name: "Antigravity IDE", cli: "antigravity-ide", mac_app: "Antigravity IDE", win_folder: "Antigravity IDE", ext_dir: None },
    Code { name: "VSCodium", cli: "codium", mac_app: "VSCodium", win_folder: "VSCodium", ext_dir: Some(".vscode-oss") },
    Code { name: "Trae", cli: "trae", mac_app: "Trae", win_folder: "Trae", ext_dir: Some(".trae") },
    // A Flatpak's launcher takes the editor's own arguments, and its extensions are its own.
    Code { name: "VS Code (Flatpak)", cli: "com.visualstudio.code", mac_app: "", win_folder: "", ext_dir: Some(".var/app/com.visualstudio.code/data/vscode") },
    Code { name: "VSCodium (Flatpak)", cli: "com.vscodium.codium", mac_app: "", win_folder: "", ext_dir: Some(".var/app/com.vscodium.codium/data/codium") },
];

struct JetBrains {
    name: &'static str,
    /// The start of the IDE's config folder names, `IntelliJIdea2025.1` and the like.
    codes: &'static [&'static str],
    cli: &'static str,
    /// The folder its config folders are in (`%APPDATA%\JetBrains`), and the one in Program Files its installer uses.
    vendor: &'static str,
    program_files: &'static str,
    /// The folder its Linux download unpacks to, which people put in home or /usr/local.
    unpacks_to: Option<&'static str>,
    snaps: &'static [&'static str],
}

const fn jb(name: &'static str, codes: &'static [&'static str], cli: &'static str, snaps: &'static [&'static str]) -> JetBrains {
    JetBrains { name, codes, cli, vendor: "JetBrains", program_files: "JetBrains", unpacks_to: None, snaps }
}

const JETBRAINS: [JetBrains; 11] = [
    jb("IntelliJ IDEA", &["IntelliJIdea", "IdeaIC"], "idea", &["intellij-idea", "intellij-idea-ultimate", "intellij-idea-community"]),
    jb("PyCharm", &["PyCharm", "PyCharmCE"], "pycharm", &["pycharm", "pycharm-professional", "pycharm-community"]),
    jb("WebStorm", &["WebStorm"], "webstorm", &["webstorm"]),
    jb("GoLand", &["GoLand"], "goland", &["goland"]),
    jb("RustRover", &["RustRover"], "rustrover", &["rustrover"]),
    jb("RubyMine", &["RubyMine"], "rubymine", &["rubymine"]),
    jb("PhpStorm", &["PhpStorm"], "phpstorm", &["phpstorm"]),
    jb("CLion", &["CLion"], "clion", &["clion"]),
    jb("DataGrip", &["DataGrip"], "datagrip", &["datagrip"]),
    jb("Rider", &["Rider"], "rider", &["rider"]),
    // Google's build of IntelliJ, laid out like JetBrains' own (developer.android.com/studio/troubleshoot).
    JetBrains {
        name: "Android Studio",
        codes: &["AndroidStudio", "AndroidStudioPreview"],
        cli: "studio",
        vendor: "Google",
        program_files: "Android",
        unpacks_to: Some("android-studio"),
        snaps: &["android-studio"],
    },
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
    /// Where this copy of a JetBrains IDE keeps its plugins, when its launcher says so.
    plugins: Option<PathBuf>,
    /// The plugins folder that was looked in, also for Toolbox's script.
    folder: Option<PathBuf>,
    /// This copy's settings folder, when its launcher says which.
    config: Option<PathBuf>,
}

impl Missing {
    fn key(&self) -> String {
        self.folder.as_ref().map_or_else(|| self.name.to_string(), |f| f.display().to_string())
    }
}

/// How far `kairos add-plugins` got.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Backfill {
    done: bool,
    /// Also for Flatpaks, which came after 0.1.64.
    #[serde(default)]
    flatpaks: bool,
    /// Failed runs per editor (its plugins folder, or its name). An open IDE uses none.
    tries: BTreeMap<String, u32>,
}

#[derive(Debug)]
enum Went {
    Added,
    Open,
    Failed,
}

/// Adds Hackatime's plugin to the editors that have no WakaTime or Hackatime plugin yet. Hack Club's hours come from
/// Hackatime, so this isn't a question, and each one is said and recorded so uninstall takes out exactly these.
pub fn add_missing() {
    let Some(home) = dirs::home_dir() else { return };
    add_missing_in(&paths::data_dir(), &home, missing);
}

fn add_missing_in(data: &Path, home: &Path, find: impl FnOnce(&Path) -> Vec<Missing>) {
    let _one = one_at_a_time(data);
    add(find(home), home, data, &|name, res| match res {
        Ok(()) => println!("Added Hackatime's plugin to {name}. It starts the next time you open it."),
        Err(e) => println!("Could not add Hackatime's plugin to {name}: {e:#}"),
    });
}

/// Install, `kairos hackatime` and the backfill are separate processes. One looks for editors and adds to them at a
/// time, so nothing goes in twice and no record is lost.
fn one_at_a_time(data: &Path) -> Option<fs::File> {
    fs::create_dir_all(data).ok()?;
    let file = fs::File::options().create(true).truncate(false).write(true).open(data.join(ADDING)).ok()?;
    file.lock().ok()?;
    Some(file)
}

/// `kairos add-plugins`, which kairosd runs after it starts until it's done once: editors a Kairos before 0.1.58 didn't
/// know (Android Studio) get Hackatime's plugin without running install again. Never one Kairos added before, so taking
/// it out sticks. Each editor that fails gets three tries, and an IDE that's open is waited for. False when it should run
/// again later.
pub fn backfill() -> bool {
    dirs::home_dir().is_none_or(|home| backfill_in(&paths::data_dir(), &home, missing))
}

fn backfill_in(data: &Path, home: &Path, find: impl FnOnce(&Path) -> Vec<Missing>) -> bool {
    let file = data.join(BACKFILL);
    let mut state: Backfill = fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    // `kairos wakatime off`: no plugins wanted.
    if (state.done && state.flatpaks) || kairos_core::wakatime::state(data).is_none() {
        return true;
    }
    let _one = one_at_a_time(data);
    let before = load(data);
    let missing: Vec<Missing> = find(home)
        .into_iter()
        .filter(|m| !state.done || m.name.ends_with("(Flatpak)"))
        .filter(|m| !added_before(m, &before) && state.tries.get(&m.key()).is_none_or(|&n| n < BACKFILL_TRIES))
        .collect();
    let keys: Vec<String> = missing.iter().map(Missing::key).collect();
    // This goes to kairosd.log, where `kairos doctor` looks for warnings, so an open IDE, tried every hour, says nothing.
    let results = add(missing, home, data, &|name, res| {
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        match res {
            Ok(()) => println!("{now} kairos add-plugins: added Hackatime's plugin to {name}"),
            Err(e) if e.is::<Open>() => {}
            Err(e) => println!("{now} kairos add-plugins: could not add Hackatime's plugin to {name}: {e:#}"),
        }
    });
    let went = results.iter().map(|r| match r {
        Ok(()) => Went::Added,
        Err(e) if e.is::<Open>() => Went::Open,
        Err(_) => Went::Failed,
    });
    let settled = settle(&mut state.tries, keys.into_iter().zip(went));
    state.done |= settled;
    state.flatpaks = settled;
    if let Ok(json) = serde_json::to_string(&state) {
        let _ = fs::write(&file, json);
    }
    settled
}

/// A JetBrains IDE that's open turns its launcher away. It takes the plugin once it's closed.
#[derive(Debug)]
struct Open {
    cli: PathBuf,
    ide: &'static str,
}

impl std::fmt::Display for Open {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} installPlugins {JETBRAINS_PLUGIN} did not finish (close {} first)", self.cli.display(), self.ide)
    }
}

impl std::error::Error for Open {}

/// Counts each failure against its editor. Done once no IDE was open and every editor that failed is out of tries.
fn settle(tries: &mut BTreeMap<String, u32>, went: impl Iterator<Item = (String, Went)>) -> bool {
    let mut done = true;
    for (key, w) in went {
        match w {
            Went::Added => {}
            Went::Open => done = false,
            Went::Failed => {
                let n = tries.entry(key).or_default();
                *n += 1;
                done &= *n >= BACKFILL_TRIES;
            }
        }
    }
    done
}

fn added_before(m: &Missing, added: &[Added]) -> bool {
    added.iter().any(|a| match a {
        Added::Extension { editor, .. } => m.jetbrains.is_none() && editor == m.name,
        Added::Folder { editor, path } => editor == m.name && path.parent().is_some_and(|p| m.folder.as_deref() == Some(p)),
    })
}

/// How it went for each one, said as each finishes.
fn add(missing: Vec<Missing>, home: &Path, data: &Path, say: &(dyn Fn(&str, &Result<()>) + Sync)) -> Vec<Result<()>> {
    let rec_lock = std::sync::Mutex::new(());
    thread::scope(|s| {
        let handles: Vec<_> = missing
            .into_iter()
            .map(|m| {
                let rec_lock = &rec_lock;
                s.spawn(move || {
                    let added = match m.jetbrains {
                        None => add_extension(m.name, &m.cli),
                        Some(ide) => add_jetbrains(ide, &m.cli, m.plugins.as_deref(), m.config.as_deref(), home),
                    };
                    let res = added.and_then(|a| {
                        let _g = rec_lock.lock().unwrap_or_else(|e| e.into_inner());
                        record(data, a)
                    });
                    say(m.name, &res);
                    res
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap_or_else(|_| Err(anyhow::anyhow!("adding it stopped")))).collect()
    })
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
            out.push(if kairos_core::godot::remove_all(data, |_| false) == kairos_core::godot::Removed::All {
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
                        (code_has_heartbeats(&cli) == Some(false)).then_some(Missing { name: c.name, cli, jetbrains: None, plugins: None, folder: None, config: None })
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().ok().flatten()).collect()
        });
        out.extend(checked.into_iter().flatten());
    }
    for ide in &JETBRAINS {
        let (config, plugins) = jetbrains_layout(ide, home);
        for (cli, dir) in jetbrains_installs(ide, home) {
            // Only a copy that has been opened has its settings folder.
            let folder = match &dir {
                Some(d) => config.join(d).is_dir().then(|| plugins(d)),
                None => jetbrains_dirs(ide, home).pop(),
            };
            if folder.as_ref().is_some_and(|f| wakatime_plugins(f).is_empty()) {
                let config = dir.as_ref().map(|d| config.join(d));
                out.push(Missing { name: ide.name, cli, jetbrains: Some(ide), plugins: folder.clone().filter(|_| dir.is_some()), folder, config });
            }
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

fn add_jetbrains(ide: &JetBrains, cli: &Path, plugins: Option<&Path>, config: Option<&Path>, home: &Path) -> Result<Added> {
    let watched = || plugins.map_or_else(|| jetbrains_dirs(ide, home), |p| vec![p.to_path_buf()]);
    let before: Vec<PathBuf> = watched().iter().flat_map(|d| wakatime_plugins(d)).collect();
    let ended = run(cli, &["installPlugins", JETBRAINS_PLUGIN], INSTALL_PLUGINS_WAIT);
    let ran = ended.is_some_and(|s| s.success());
    let deadline = Instant::now() + if ran { JETBRAINS_WAIT } else { Duration::ZERO };
    let mut waiting = false;
    let new = loop {
        let new = watched().iter().flat_map(|d| wakatime_plugins(d)).find(|p| !before.contains(p));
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
        // A running IDE keeps its process id in `.lock` in its settings folder and hands the launcher's command to itself
        // (IntelliJ's DirectoryLock). Without one, the launcher itself failed.
        None if ended.is_some() && config.is_some_and(|c| c.join(".lock").is_file()) => Err(Open { cli: cli.into(), ide: ide.name }.into()),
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
fn jetbrains_layout(ide: &JetBrains, home: &Path) -> (PathBuf, impl Fn(&str) -> PathBuf) {
    let (config, plugins) = if cfg!(windows) {
        let appdata = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| home.join("AppData").join("Roaming"));
        (appdata.join(ide.vendor), None)
    } else if cfg!(target_os = "macos") {
        (home.join("Library/Application Support").join(ide.vendor), None)
    } else {
        (home.join(".config").join(ide.vendor), Some(home.join(".local/share").join(ide.vendor)))
    };
    let base = config.clone();
    (config, move |name: &str| match &plugins {
        Some(dir) => dir.join(name),
        None => base.join(name).join("plugins"),
    })
}

/// The plugins folder of each installed version of the IDE, oldest first.
fn jetbrains_dirs(ide: &JetBrains, home: &Path) -> Vec<PathBuf> {
    let (config, plugins) = jetbrains_layout(ide, home);
    let Ok(dir) = fs::read_dir(&config) else { return Vec::new() };
    let mut found: Vec<(Vec<u32>, String)> = dir
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter_map(|name| {
            let version = ide.codes.iter().find_map(|c| name.strip_prefix(c).filter(|v| v.starts_with(|ch: char| ch.is_ascii_digit())))?;
            let version = version.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse().ok()).collect();
            Some((version, name))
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
        ["/snap/bin".into(), home.join(".local/bin"), "/var/lib/flatpak/exports/bin".into(), home.join(".local/share/flatpak/exports/bin")]
            .into_iter()
            .map(|d: PathBuf| d.join(c.cli))
            .collect()
    }
}

/// Each copy of the IDE that can be given the plugin, with the settings folder it uses, so a stable and a preview build
/// both get it. The IDE's own launchers come first; Toolbox's script, which can hand off to the app and return before the
/// plugin is in and doesn't say which copy it starts, only when there is none.
fn jetbrains_installs(ide: &JetBrains, home: &Path) -> Vec<(PathBuf, Option<String>)> {
    let (launchers, scripts) = jetbrains_fallbacks(ide, home);
    let path = std::env::var_os("PATH").and_then(|p| on_path(ide.cli, p));
    installs_of(ide, launchers.into_iter().chain(path), scripts)
}

fn installs_of(ide: &JetBrains, launchers: impl IntoIterator<Item = PathBuf>, scripts: Vec<PathBuf>) -> Vec<(PathBuf, Option<String>)> {
    let mut out: Vec<(PathBuf, Option<String>)> = Vec::new();
    for cli in launchers.into_iter().filter(|p| p.is_file()) {
        let Some(dir) = product_root(&cli).and_then(|r| data_directory(&r)).filter(|d| is_code_of(ide, d)) else { continue };
        if !out.iter().any(|(_, d)| d.as_deref() == Some(dir.as_str())) {
            out.push((cli, Some(dir)));
        }
    }
    if out.is_empty() {
        out.extend(scripts.into_iter().find(|p| p.is_file()).map(|s| (s, None)));
    }
    out
}

/// Where the IDE a launcher starts is installed. A snap's command is a link to snap itself, and the IDE is the snap.
fn product_root(launcher: &Path) -> Option<PathBuf> {
    if launcher.parent() == Some(Path::new("/snap/bin")) {
        return Some(Path::new("/snap").join(launcher.file_name()?).join("current"));
    }
    let real = fs::canonicalize(launcher).unwrap_or_else(|_| launcher.to_path_buf());
    real.parent()?.parent().map(Path::to_path_buf)
}

/// The settings folder an install uses (`AndroidStudio2026.2`), from the product-info.json every IntelliJ-based IDE has
/// in its root. Another program with the launcher's name (WordPress's Studio.app, its `studio` command) has none.
fn data_directory(root: &Path) -> Option<String> {
    let file = if cfg!(target_os = "macos") { root.join("Resources/product-info.json") } else { root.join("product-info.json") };
    let info: serde_json::Value = serde_json::from_str(&fs::read_to_string(file).ok()?).ok()?;
    info.get("dataDirectoryName")?.as_str().map(str::to_string)
}

fn is_code_of(ide: &JetBrains, dir: &str) -> bool {
    ide.codes.iter().any(|c| dir.strip_prefix(c).is_some_and(|v| v.starts_with(|ch: char| ch.is_ascii_digit())))
}

/// Launchers inside the folders IDEs are installed in (newest name first), and Toolbox's script.
fn jetbrains_fallbacks(ide: &JetBrains, home: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (parents, inside, script) = if cfg!(windows) {
        let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| home.join("AppData").join("Local"));
        let mut parents = vec![local.join("Programs")];
        parents.extend(std::env::var_os("ProgramFiles").map(|d| PathBuf::from(d).join(ide.program_files)));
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
    if let Some(f) = ide.unpacks_to.filter(|_| cfg!(target_os = "linux")) {
        folders.extend([home.join(f), Path::new("/usr/local").join(f)]);
    }
    let mut launchers: Vec<PathBuf> = folders.iter().flat_map(|f| inside.iter().map(move |i| f.join(i))).collect();
    if cfg!(target_os = "linux") {
        launchers.extend(ide.snaps.iter().map(|s| Path::new("/snap/bin").join(s)));
    }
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

/// How it ended, or None when it couldn't start or was stopped at the end of `wait`.
fn run(cli: &Path, args: &[&str], wait: Duration) -> Option<ExitStatus> {
    command(cli, args).spawn().ok().and_then(|mut child| finish(&mut child, wait))
}

/// How the program ended, or None when it was still going at the end of `wait` and was stopped.
fn finish(child: &mut Child, wait: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + wait;
    let mut pause_ms = 10u64;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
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
    }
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
    let status = finish(&mut child, wait)?;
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
        // Written by another process: a test thread's fork would inherit this one's write handle, and Linux won't run a
        // file while anything has it open for writing.
        let mut sh = Command::new("sh").args(["-c", "cat > \"$0\" && chmod 755 \"$0\""]).arg(cli).stdin(Stdio::piped()).spawn().unwrap();
        sh.stdin.take().unwrap().write_all(format!("#!/bin/sh\n{body}\n").as_bytes()).unwrap();
        assert!(sh.wait().unwrap().success());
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
    fn a_flatpak_editor_is_found_by_its_launcher() {
        let t = Temp::new("flatpak");
        let bin = t.0.join(".local/share/flatpak/exports/bin");
        fs::create_dir_all(&bin).unwrap();
        script(&bin.join("com.vscodium.codium"), "echo rust-lang.rust-analyzer");
        let flatpak = |home: &Path| missing(home).into_iter().find(|m| m.name == "VSCodium (Flatpak)").map(|m| m.cli);
        assert_eq!(flatpak(&t.0), Some(bin.join("com.vscodium.codium")));
        let own = t.0.join(".var/app/com.vscodium.codium/data/codium/extensions");
        fs::create_dir_all(&own).unwrap();
        fs::write(own.join("extensions.json"), format!(r#"[{{"identifier":{{"id":"{EXTENSION}"}}}}]"#)).unwrap();
        assert_eq!(flatpak(&t.0), None);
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
        let (config, plugins) = jetbrains_layout(idea, home);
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

    #[cfg(not(windows))]
    #[test]
    fn android_studio_keeps_its_settings_under_google() {
        let t = Temp::new("as");
        let home = &t.0;
        let studio = JETBRAINS.iter().find(|i| i.name == "Android Studio").unwrap();
        let (config, plugins) = jetbrains_layout(studio, home);
        for name in ["AndroidStudio2025.1.1", "AndroidStudioPreview2026.1.1", "AndroidStudio4.2", "AndroidStudioX", "IntelliJIdea2025.1"] {
            fs::create_dir_all(config.join(name)).unwrap();
        }
        fs::create_dir_all(home.join(if cfg!(target_os = "macos") { "Library/Application Support/JetBrains/IdeaIC2025.1" } else { ".config/JetBrains/IdeaIC2025.1" })).unwrap();
        let dirs = jetbrains_dirs(studio, home);
        assert_eq!(dirs, vec![plugins("AndroidStudio4.2"), plugins("AndroidStudio2025.1.1"), plugins("AndroidStudioPreview2026.1.1")]);
        let linux = home.join(".local/share/Google/AndroidStudio4.2");
        let mac = home.join("Library/Application Support/Google/AndroidStudio4.2/plugins");
        assert_eq!(dirs[0], if cfg!(target_os = "macos") { mac } else { linux });
        assert!(jetbrains_dirs(&JETBRAINS[0], home).iter().all(|d| d.to_string_lossy().contains("JetBrains")), "IntelliJ stays under JetBrains");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn android_studio_is_found_where_its_download_is_unpacked() {
        let t = Temp::new("as-launcher");
        let home = &t.0;
        let studio = JETBRAINS.iter().find(|i| i.name == "Android Studio").unwrap();
        let (launchers, _) = jetbrains_fallbacks(studio, home);
        assert!(launchers.contains(&PathBuf::from("/usr/local/android-studio/bin/studio.sh")));
        assert!(launchers.contains(&PathBuf::from("/snap/bin/android-studio")));
        fs::create_dir_all(home.join("android-studio/bin")).unwrap();
        fs::write(home.join("android-studio/bin/studio.sh"), "").unwrap();
        let (launchers, _) = jetbrains_fallbacks(studio, home);
        assert_eq!(launchers.into_iter().find(|p| p.is_file()), Some(home.join("android-studio/bin/studio.sh")));
        fs::create_dir_all(home.join("idea/bin")).unwrap();
        fs::write(home.join("idea/bin/idea.sh"), "").unwrap();
        let (launchers, _) = jetbrains_fallbacks(&JETBRAINS[0], home);
        assert!(!launchers.iter().any(|p| p.starts_with(home)), "only Android Studio is looked for in home");
    }

    #[test]
    fn a_launcher_counts_only_when_its_product_info_names_the_ide() {
        let t = Temp::new("product-info");
        let studio = JETBRAINS.iter().find(|i| i.name == "Android Studio").unwrap();
        let install = |folder: &str, data: Option<&str>| {
            let root = t.0.join(folder);
            let (launcher, info) = if cfg!(target_os = "macos") {
                (root.join("Contents/MacOS/studio"), root.join("Contents/Resources/product-info.json"))
            } else if cfg!(windows) {
                (root.join("bin/studio64.exe"), root.join("product-info.json"))
            } else {
                (root.join("bin/studio.sh"), root.join("product-info.json"))
            };
            fs::create_dir_all(launcher.parent().unwrap()).unwrap();
            fs::write(&launcher, "").unwrap();
            if let Some(d) = data {
                fs::create_dir_all(info.parent().unwrap()).unwrap();
                fs::write(&info, format!(r#"{{"name":"x","dataDirectoryName":"{d}"}}"#)).unwrap();
            }
            launcher
        };
        // Newest name first, the way install folders are read: WordPress's Studio.app comes before Android Studio.
        let wordpress = install("Studio.app", None);
        let platform = install("Android Studio for Platform.app", Some("AndroidStudioForPlatform2025.1"));
        let preview = install("Android Studio Preview.app", Some("AndroidStudioPreview2026.3"));
        let stable = install("Android Studio.app", Some("AndroidStudio2026.2"));
        let found = installs_of(studio, [wordpress.clone(), platform, preview.clone(), stable.clone(), stable.clone()], vec![]);
        assert_eq!(found, vec![(preview, Some("AndroidStudioPreview2026.3".into())), (stable, Some("AndroidStudio2026.2".into()))]);
        let script = t.0.join("scripts/studio");
        fs::create_dir_all(script.parent().unwrap()).unwrap();
        fs::write(&script, "").unwrap();
        assert_eq!(installs_of(studio, [wordpress], vec![script.clone()]), vec![(script, None)], "only Toolbox's script is left");
    }

    #[test]
    fn a_snap_command_leads_to_the_ide_in_the_snap() {
        assert_eq!(product_root(Path::new("/snap/bin/android-studio")), Some(PathBuf::from("/snap/android-studio/current")));
        let t = Temp::new("roots");
        let launcher = t.0.join("WebStorm/bin/webstorm.sh");
        fs::create_dir_all(launcher.parent().unwrap()).unwrap();
        fs::write(&launcher, "").unwrap();
        assert_eq!(product_root(&launcher), Some(fs::canonicalize(t.0.join("WebStorm")).unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn a_launcher_that_never_ends_is_stopped() {
        let t = Temp::new("hang");
        let cli = t.0.join("idea");
        script(&cli, "sleep 30");
        let start = Instant::now();
        assert!(run(&cli, &["installPlugins", JETBRAINS_PLUGIN], Duration::from_secs(1)).is_none());
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn an_open_ide_is_waited_for_and_each_failing_editor_gets_three_tries() {
        let mut tries = BTreeMap::new();
        let run = |tries: &mut BTreeMap<String, u32>, went: Vec<(&str, Went)>| settle(tries, went.into_iter().map(|(k, w)| (k.to_string(), w)));
        assert!(run(&mut tries, vec![("VS Code", Went::Added)]));
        assert!(!run(&mut tries, vec![("studio", Went::Open), ("idea", Went::Failed)]), "an open IDE uses no try");
        assert!(!run(&mut tries, vec![("studio", Went::Open), ("idea", Went::Failed)]));
        assert!(!run(&mut tries, vec![("studio", Went::Open), ("idea", Went::Failed)]));
        assert_eq!(tries.get("idea"), Some(&3));
        assert_eq!(tries.get("studio"), None);
        // Out of tries, idea isn't run again: only the open one is left, and it's added once it's closed.
        assert!(!run(&mut tries, vec![("studio", Went::Open)]));
        assert!(run(&mut tries, vec![("studio", Went::Added)]));
        let mut tries = BTreeMap::new();
        assert!(!run(&mut tries, vec![("cursor", Went::Failed)]));
        assert!(!run(&mut tries, vec![("cursor", Went::Failed)]));
        assert!(run(&mut tries, vec![("cursor", Went::Failed)]), "three failures and it's done");
    }

    #[cfg(unix)]
    #[test]
    fn a_launcher_turned_away_means_the_ide_is_open() {
        let t = Temp::new("open-ide");
        let cli = t.0.join("studio.sh");
        script(&cli, "exit 1");
        let plugins = t.0.join("plugins");
        fs::create_dir_all(&plugins).unwrap();
        let config = t.0.join("AndroidStudio2026.2");
        fs::create_dir_all(&config).unwrap();
        let studio = JETBRAINS.iter().find(|i| i.name == "Android Studio").unwrap();
        let e = add_jetbrains(studio, &cli, Some(&plugins), Some(&config), &t.0).unwrap_err();
        assert!(!e.is::<Open>(), "with the IDE closed the launcher itself failed (offline, say): {e:#}");
        fs::write(config.join(".lock"), "4242").unwrap();
        let e = add_jetbrains(studio, &cli, Some(&plugins), Some(&config), &t.0).unwrap_err();
        assert!(e.is::<Open>(), "{e:#}");
        let e = add_jetbrains(studio, &t.0.join("gone.sh"), Some(&plugins), Some(&config), &t.0).unwrap_err();
        assert!(!e.is::<Open>(), "a launcher that isn't there is no open IDE");
    }

    #[cfg(unix)]
    #[test]
    fn two_processes_adding_at_once_put_a_plugin_in_once() {
        let t = Temp::new("at-once");
        let (data, log, done, cli) = (t.0.join("data"), t.0.join("log"), t.0.join("done"), t.0.join("code"));
        script(&cli, &format!("case $1 in --list-extensions) echo {EXTENSION} ;; *) sleep 1; echo \"$@\" >> '{}'; : > '{}' ;; esac", log.display(), done.display()));
        let find = |_: &Path| {
            let gone = Missing { name: "VS Code", cli: cli.clone(), jetbrains: None, plugins: None, folder: None, config: None };
            if done.exists() { vec![] } else { vec![gone] }
        };
        thread::scope(|s| {
            s.spawn(|| add_missing_in(&data, &t.0, find));
            s.spawn(|| add_missing_in(&data, &t.0, find));
        });
        assert_eq!(fs::read_to_string(&log).unwrap(), format!("--install-extension {EXTENSION}\n"));
        assert_eq!(load(&data).len(), 1);
    }

    #[test]
    fn the_backfill_adds_nothing_after_wakatime_off() {
        let t = Temp::new("off");
        let (data, config) = (t.0.join("data"), t.0.join(".wakatime.cfg"));
        let mut looked = false;
        assert!(backfill_in(&data, &t.0, |_| {
            looked = true;
            vec![]
        }));
        kairos_core::wakatime::take(&data, &config).unwrap();
        kairos_core::wakatime::release(&data).unwrap();
        assert!(backfill_in(&data, &t.0, |_| {
            looked = true;
            vec![]
        }));
        assert!(!looked && !data.join(BACKFILL).exists());
        kairos_core::wakatime::take(&data, &config).unwrap();
        assert!(backfill_in(&data, &t.0, |_| {
            looked = true;
            vec![]
        }));
        assert!(looked, "with it on, editors are looked for");
    }

    #[test]
    fn a_plugin_kairos_added_before_is_not_put_back() {
        let studio = JETBRAINS.iter().find(|i| i.name == "Android Studio").unwrap();
        let folder = PathBuf::from("/home/someone/.local/share/Google/AndroidStudio2026.2");
        let ide = |folder: &Path| Missing { name: studio.name, cli: "studio.sh".into(), jetbrains: Some(studio), plugins: None, folder: Some(folder.into()), config: None };
        let code = Missing { name: "VS Code", cli: "code".into(), jetbrains: None, plugins: None, folder: None, config: None };
        let added = vec![
            Added::Extension { editor: "VS Code".into(), cli: "/usr/bin/code".into(), id: EXTENSION.into() },
            Added::Folder { editor: "Android Studio".into(), path: folder.join("WakaTime") },
        ];
        assert!(added_before(&code, &added));
        assert!(added_before(&ide(&folder), &added));
        assert!(!added_before(&ide(&folder.with_file_name("AndroidStudio2026.3")), &added), "a new version's folder gets it");
        assert!(!added_before(&Missing { name: "Cursor", ..code }, &added));
        assert!(!added_before(&ide(&folder), &[]));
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
        let cfg = "config_version=5\n\n[application]\n\nconfig/name=\"Game\"\nconfig/features=PackedStringArray(\"4.5\")\n";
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
