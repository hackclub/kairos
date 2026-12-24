//! Desktop apps. The lab clicks and types in the app's own window through the Chrome DevTools protocol, which hands the
//! page the same mouse and key events a person's hands do, or with the system's own key events when the app keeps its
//! debugging port closed.

use std::env::consts::{ARCH, OS};
use std::fs::{self, OpenOptions};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use crate::harness::{self, newest_release, output};
use crate::model::Model;
use crate::person::Person;
use crate::remote::{self, Client, Sent, Thread};
use crate::scenario::{self, Scenario, Sender};
use crate::term::Term;
use crate::{credit, Args, STRAY_ENV};

const PORT: u16 = 9333;
// The Antigravity app's own folders, where Electron puts them. Windows runs use the real home.
#[cfg(windows)]
const ANTIGRAVITY_STATE: &[&str] = &[".gemini", "AppData/Roaming/Antigravity"];
#[cfg(target_os = "macos")]
const ANTIGRAVITY_STATE: &[&str] = &[".gemini", "Library/Application Support/Antigravity", "Library/Logs/Antigravity"];
#[cfg(not(any(windows, target_os = "macos")))]
const ANTIGRAVITY_STATE: &[&str] = &[".gemini", ".config/Antigravity"];
const RUNE: &str = if cfg!(windows) {
    "AppData/Roaming/rune-opencode.stable"
} else if cfg!(target_os = "macos") {
    "Library/Application Support/rune-opencode.stable"
} else {
    ".local/share/rune-opencode.stable"
};

pub struct App {
    pub id: &'static str,
    source: Source,
    /// The harness it runs, which Kairos names in its events.
    harness: &'static str,
    /// What it keeps in the home folder, removed before a run in a real home.
    state: &'static [&'static str],
    stores: &'static [&'static str],
    /// The program's file name, where it isn't the one inside a macOS .app.
    exe: fn(&str) -> bool,
    drive: Drive,
    /// The agent to pick in an app that runs several, where it isn't the app's first.
    pick: Option<Pick>,
}

struct Pick {
    /// The name the app shows for the agent.
    name: &'static str,
    /// The app's id for it.
    id: &'static str,
    /// The lab's model by name, where the agent also offers models of its own.
    model: Option<&'static str>,
    /// Off until turned on, on the welcome page.
    off: bool,
}

enum Source {
    /// A repo's GitHub releases, with the file for this system from the version.
    GitHub(&'static str, fn(&str) -> String),
    /// Google's updater, which hands out only the newest build.
    Antigravity,
    AntigravityApp,
    /// OpenAI's feed for the Mac and the Windows package, newest only.
    Codex,
    /// Anthropic's apt repo, the Mac's feed and the Windows package list.
    Claude,
    /// Microsoft's update service, newest only.
    VsCode,
}

enum Drive {
    /// Over the app's debugging port.
    Page,
    /// Over the debugging port, in the agent's panel beside the editor.
    Panel,
    /// The app opens the project from the link this makes and its message box takes the keys.
    Keys(fn(&Path) -> String),
    /// Over the debugging port, in VS Code's own chat beside the editor.
    Chat,
}

fn t3_asset(v: &str) -> String {
    match (OS, ARCH) {
        ("linux", _) => format!("T3-Code-{v}-amd64.deb"),
        ("macos", "aarch64") => format!("T3-Code-{v}-arm64.zip"),
        ("macos", _) => format!("T3-Code-{v}-x64.zip"),
        _ => format!("T3-Code-{v}-x64.exe"),
    }
}

fn t3_exe(name: &str) -> bool {
    if OS == "linux" {
        name == "t3code"
    } else {
        name.starts_with("T3 Code") && name.ends_with(".exe")
    }
}

pub const ALL: &[App] = &[
    App {
        id: "t3code",
        source: Source::GitHub("pingdotgg/t3code", t3_asset),
        harness: "claude-code",
        state: &[".t3", ".claude", ".claude.json"],
        stores: &[".claude/projects", ".t3/userdata/statev2.sqlite", ".t3/userdata/statev2.sqlite-wal", ".t3/userdata/logs"],
        exe: t3_exe,
        drive: Drive::Page,
        pick: None,
    },
    // T3 starts `codex app-server` itself, on the same ~/.codex.
    App {
        id: "t3code-codex",
        source: Source::GitHub("pingdotgg/t3code", t3_asset),
        harness: "codex",
        state: &[".t3", ".codex"],
        stores: &[".codex/sessions", ".t3/userdata/statev2.sqlite", ".t3/userdata/statev2.sqlite-wal", ".t3/userdata/logs"],
        exe: t3_exe,
        drive: Drive::Page,
        pick: Some(Pick { name: "Codex", id: "codex", model: None, off: false }),
    },
    // T3 starts `opencode serve` itself, on the same config and database.
    App {
        id: "t3code-opencode",
        source: Source::GitHub("pingdotgg/t3code", t3_asset),
        harness: "opencode",
        state: &[".t3", ".config/opencode", ".local/share/opencode", ".local/state/opencode"],
        stores: &[".local/share/opencode/opencode.db", ".local/share/opencode/opencode.db-wal", ".t3/userdata/statev2.sqlite", ".t3/userdata/statev2.sqlite-wal", ".t3/userdata/logs"],
        exe: t3_exe,
        drive: Drive::Page,
        pick: Some(Pick { name: "OpenCode", id: "opencode", model: Some("test-model"), off: true }),
    },
    // T3 starts `agy acp` itself (the one on PATH) with a folder of its own under ~/.t3. agy's gateway settings reach it
    // through the app's environment.
    App {
        id: "t3code-antigravity",
        source: Source::GitHub("pingdotgg/t3code", t3_asset),
        harness: "antigravity",
        state: &[".t3", ".gemini"],
        stores: &[".t3/userdata/providers/antigravity", ".t3/userdata/statev2.sqlite", ".t3/userdata/statev2.sqlite-wal", ".t3/userdata/logs"],
        exe: t3_exe,
        drive: Drive::Page,
        pick: Some(Pick { name: "Antigravity", id: "antigravity", model: None, off: true }),
    },
    // Stable builds drop --remote-debugging-port. Its own state is in the system's app data folder, which on Windows
    // isn't under the run's home.
    App {
        id: "opencode-desktop",
        source: Source::GitHub("anomalyco/opencode", |_| match (OS, ARCH) {
            ("linux", _) => "opencode-desktop-linux-amd64.deb".to_string(),
            ("macos", "aarch64") => "opencode-desktop-mac-arm64.zip".to_string(),
            ("macos", _) => "opencode-desktop-mac-x64.zip".to_string(),
            _ => "opencode-desktop-win-x64.exe".to_string(),
        }),
        harness: "opencode",
        state: &[".config/opencode", ".config/ai.opencode.desktop", ".local/share/opencode", ".local/state/opencode", RUNE],
        stores: &[
            ".local/share/opencode/opencode.db", ".local/share/opencode/opencode.db-wal",
            ".config/ai.opencode.desktop/drafts.sqlite", ".config/ai.opencode.desktop/opencode.settings",
        ],
        exe: |name| if OS == "linux" { matches!(name, "ai.opencode" | "opencode") } else { matches!(name, "OpenCode.exe" | "opencode-desktop.exe") },
        drive: Drive::Keys(|p| format!("opencode://open-project?directory={}", p.display())),
        pick: None,
    },
    // OpenAI's Codex app, now called ChatGPT. It runs the codex inside it, on the same ~/.codex.
    App {
        id: "codex-app",
        source: Source::Codex,
        harness: "codex",
        state: &[".codex"],
        stores: &[".codex/sessions", ".codex/log"],
        exe: |name| name == "ChatGPT.exe",
        drive: Drive::Page,
        pick: None,
    },
    // Claude desktop's Code tab, which runs a Claude Code of its own. With no sign-in it takes the lab model as an
    // organization's gateway from machine policy.
    App {
        id: "claude-desktop",
        source: Source::Claude,
        harness: "claude-code",
        state: &[".claude", ".claude.json", ".config/Claude-3p", "AppData/Local/Claude-3p"],
        stores: &[".claude/projects"],
        exe: |name| name == "claude-desktop" || name.eq_ignore_ascii_case("claude.exe"),
        drive: Drive::Keys(|p| format!("claude://code/new?folder={}", p.display())),
        pick: None,
    },
    App {
        id: "antigravity-app",
        source: Source::AntigravityApp,
        harness: "antigravity",
        state: ANTIGRAVITY_STATE,
        stores: &[".gemini/antigravity/brain", ".gemini/antigravity/conversation_summaries.db", ".gemini/config/projects"],
        exe: |name| name == "antigravity-app" || name.eq_ignore_ascii_case("antigravity.exe"),
        drive: Drive::Page,
        pick: None,
    },
    // The editor with Google's agent in a side panel, which runs agy from ~/.gemini/bin.
    App {
        id: "antigravity-ide",
        source: Source::Antigravity,
        harness: "antigravity",
        state: &[".gemini", ".antigravity-ide", ".config/Antigravity IDE"],
        stores: &[".gemini/antigravity/brain", ".gemini/antigravity/conversation_summaries.db", ".gemini/antigravity/cli.log", ".gemini/antigravity/log", ".gemini/config"],
        exe: |name| name == "antigravity-ide" || name == "Antigravity IDE.exe",
        drive: Drive::Panel,
        pick: None,
    },
    // VS Code's own chat, with a model of the person's own (no GitHub sign-in since 1.122). It runs the chat on the Copilot
    // CLI's runtime and keeps it where the CLI does.
    App {
        id: "vscode",
        source: Source::VsCode,
        harness: "copilot",
        state: &[".copilot", ".vscode", ".config/Code"],
        stores: &[".copilot/session-state", ".config/Code/User/workspaceStorage", ".config/Code/agentSessionData"],
        exe: |name| name == "code" || name == "Code.exe",
        drive: Drive::Chat,
        pick: None,
    },
];

pub fn find(id: &str) -> Option<&'static App> {
    ALL.iter().find(|a| a.id == id)
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn desktop_packages_pick_the_program() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("lab-apps-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let file = |path: &str, mode| {
        let p = dir.join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, "").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
        p
    };
    let claude = find("claude-desktop").unwrap().exe;
    file("usr/share/lintian/overrides/claude-desktop", 0o644);
    assert_eq!(program(&dir, claude), None);
    let bin = file("opt/Claude/claude-desktop", 0o755);
    assert_eq!(program(&dir, claude), Some(bin));
    let desktop = find("opencode-desktop").unwrap().exe;
    file("opt/OpenCode/resources/opencode-cli", 0o755);
    let old = file("opt/OpenCode/ai.opencode", 0o755);
    assert_eq!(program(&dir, desktop), Some(old.clone()));
    fs::remove_file(&old).unwrap();
    let bin = file("usr/bin/opencode", 0o755);
    std::os::unix::fs::symlink("../../usr/bin/opencode", old).unwrap();
    assert_eq!(program(&dir, desktop), Some(bin));
    fs::remove_dir_all(dir).unwrap();
}

/// The app's program in what its package unpacked to.
fn program(dir: &Path, fits: fn(&str) -> bool) -> Option<PathBuf> {
    if OS == "macos" {
        let app = fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == "app"))?;
        return fs::read_dir(app.join("Contents").join("MacOS")).ok()?.flatten().map(|e| e.path()).next();
    }
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        let Ok(entries) = fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            let Ok(kind) = e.file_type() else { continue };
            if kind.is_dir() {
                todo.push(e.path());
            } else if kind.is_file() && e.file_name().to_str().is_some_and(fits) {
                // Debian also ships a non-executable lintian override named claude-desktop.
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if !e.metadata().is_ok_and(|m| m.permissions().mode() & 0o111 != 0) {
                        continue;
                    }
                }
                return Some(e.path());
            }
        }
    }
    None
}

impl App {
    fn install(&self, want: &str, tools: &Path, work: Option<&Path>) -> Result<(PathBuf, String)> {
        let (version, url) = match self.source {
            Source::GitHub(repo, asset) => {
                let version = if want == "latest" { newest_release(repo, None)? } else { want.to_string() };
                let url = format!("https://github.com/{repo}/releases/download/v{version}/{}", asset(&version));
                (version, url)
            }
            Source::Antigravity => antigravity_ide(want)?,
            Source::AntigravityApp => antigravity_app(want)?,
            Source::Codex => codex_app(want)?,
            Source::Claude => claude_desktop(want)?,
            Source::VsCode => vs_code(want)?,
        };
        let pkg = if self.id.starts_with("t3code") { "t3code" } else { self.id };
        let dir = tools.join(format!("{pkg}-{version}"));
        if let Some(exe) = program(&dir, self.exe) {
            return Ok((exe, version));
        }
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        let file = dir.join(url.rsplit('/').next().unwrap_or_default().replace("%20", "-"));
        output(Command::new("curl").args(["-fsSL", "--retry", "3", "-o"]).arg(&file).arg(&url)).with_context(|| url.clone())?;
        let name = file.to_string_lossy().to_string();
        let into = dir.join("app");
        match OS {
            _ if name.ends_with(".tar.gz") => output(Command::new("tar").arg("-xzf").arg(&file).arg("-C").arg(&dir))?,
            // Installed the way the Store does it, so the app runs with its package's name like on a person's PC.
            _ if name.ends_with(".msix") => {
                let add = format!("Add-AppxPackage -Path '{}'; (Get-AppxPackage -Name OpenAI.Codex).InstallLocation", file.display());
                let at = output(Command::new("powershell").args(["-NoProfile", "-Command", &add]))?;
                let look = "$p = Get-AppxPackage -Name OpenAI.Codex; $p.PackageFamilyName; (Get-AppxPackageManifest $p).OuterXml";
                if let Ok(manifest) = output(Command::new("powershell").args(["-NoProfile", "-Command", look])) {
                    let _ = fs::write(work.unwrap_or(tools).join("codex-manifest.txt"), manifest);
                }
                fs::remove_file(&file)?;
                let exe = PathBuf::from(at.trim()).join("app").join("ChatGPT.exe");
                if !exe.is_file() {
                    bail!("installed the Codex app but there is no {}", exe.display());
                }
                // Started from its install folder it would run without its package, which the Start menu and the alias
                // give it. The alias also keeps the lab's environment.
                let alias = PathBuf::from(std::env::var_os("LOCALAPPDATA").context("no LOCALAPPDATA")?)
                    .join("Microsoft")
                    .join("WindowsApps")
                    .join("chatgpt-desktop.exe");
                fs::symlink_metadata(&alias).with_context(|| format!("installed the Codex app but there is no {}", alias.display()))?;
                return Ok((alias, version));
            }
            // A zip, or one by another name. Windows' own tar reads zips, Git's doesn't.
            _ if cfg!(windows) && (name.ends_with(".nupkg") || name.ends_with(".zip")) => {
                let tar = PathBuf::from(std::env::var_os("SystemRoot").context("no SystemRoot")?).join("System32").join("tar.exe");
                output(Command::new(tar).arg("-xf").arg(&file).arg("-C").arg(&dir))?
            }
            // The app is copied out of its disk image with ditto, which keeps the links inside its frameworks.
            _ if name.ends_with(".dmg") => {
                let mnt = dir.join("dmg");
                output(Command::new("hdiutil").args(["attach", "-nobrowse", "-readonly", "-noautoopen", "-mountpoint"]).arg(&mnt).arg(&file))?;
                let app = fs::read_dir(&mnt)?.flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == "app"));
                let copied = match &app {
                    Some(app) => output(Command::new("ditto").arg(app).arg(dir.join(app.file_name().unwrap_or_default()))),
                    None => Err(anyhow::anyhow!("no app in {}", file.display())),
                };
                let _ = output(Command::new("hdiutil").args(["detach", "-force"]).arg(&mnt));
                copied?
            }
            "linux" => output(Command::new("dpkg-deb").arg("-x").arg(&file).arg(&dir))?,
            // ditto keeps the links inside the app's frameworks.
            "macos" => output(Command::new("ditto").args(["-x", "-k"]).arg(&file).arg(&dir))?,
            // VS Code's Inno Setup installer, which would start the editor when done unless told not to.
            _ if matches!(self.source, Source::Antigravity) => output(
                Command::new(&file).args(["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/MERGETASKS=!runcode"]).arg(format!("/DIR={}", into.display())),
            )?,
            // The installer, silent and into the folder named last.
            _ => output(Command::new(&file).arg("/S").arg(format!("/D={}", into.display())))?,
        };
        fs::remove_file(&file)?;
        let exe = program(&dir, self.exe).with_context(|| format!("installed {} {version} but found no program in {}", self.id, dir.display()))?;
        Ok((exe, version))
    }
}

/// The newest Antigravity IDE and where to get it. The updater names no version, its download folder does.
fn antigravity_ide(want: &str) -> Result<(String, String)> {
    let system = match (OS, ARCH) {
        ("linux", _) => "linux-x64",
        ("macos", "aarch64") => "darwin-arm64",
        ("macos", _) => "darwin",
        _ => "win32-x64-user",
    };
    let api = format!("https://antigravity-ide-auto-updater-974169037036.us-central1.run.app/api/update/{system}/stable/latest");
    let latest: Value = serde_json::from_str(&output(Command::new("curl").args(["-fsSL", "--retry", "3", &api]))?).context("the updater's answer")?;
    let url = latest["url"].as_str().context("the updater gave no url")?.replace(' ', "%20");
    let version = url.split("/stable/").nth(1).and_then(|r| r.split(['-', '/']).next()).context("no version in the download's url")?.to_string();
    if want != "latest" && want != version {
        bail!("Google only hands out the newest Antigravity IDE, {version}, not {want}");
    }
    Ok((version, url))
}

fn antigravity_app(want: &str) -> Result<(String, String)> {
    let page = output(Command::new("curl").args(["-fsSL", "--retry", "3", "https://antigravity.google/download/"]))?;
    let base = "https://storage.googleapis.com/antigravity-public/antigravity-hub/";
    let file = match (OS, ARCH) {
        ("linux", "aarch64") => "linux-arm/Antigravity.tar.gz",
        ("linux", _) => "linux-x64/Antigravity.tar.gz",
        ("macos", "aarch64") => "darwin-arm/Antigravity.dmg",
        ("macos", _) => "darwin-x64/Antigravity.dmg",
        (_, "aarch64") => "windows-arm/Antigravity-arm64.exe",
        _ => "windows-x64/Antigravity-x64.exe",
    };
    let (version, build) = page.split(base).skip(1).find_map(|part| {
        let (id, path) = part.split_once('/')?;
        let (version, build) = id.split_once('-')?;
        (path.starts_with(file) && version.split('.').all(|n| n.parse::<u32>().is_ok()) && build.parse::<u64>().is_ok()).then_some((version, build))
    }).context("no Antigravity app on the download page")?;
    if want != "latest" && want != version {
        bail!("Google offers Antigravity {version}, not {want}");
    }
    Ok((version.to_owned(), format!("{base}{version}-{build}/{file}")))
}

/// The newest VS Code and where to get it.
fn vs_code(want: &str) -> Result<(String, String)> {
    let system = match OS {
        "linux" => "linux-x64",
        "macos" => "darwin-universal",
        _ => "win32-x64-archive",
    };
    // The `vscode latest` line takes the pin too: 1.150's chat never offers the lab's model (TODO "Lab on VS Code 1.150").
    let pinned = std::env::var("VSCODE").ok().filter(|v| !v.is_empty());
    let want = if want == "latest" { pinned.as_deref().unwrap_or(want) } else { want };
    if want != "latest" {
        // The fragment only names the download, curl never sends it.
        let ext = if OS == "linux" { "tar.gz" } else { "zip" };
        return Ok((want.to_string(), format!("https://update.code.visualstudio.com/{want}/{system}/stable#VSCode-{system}.{ext}")));
    }
    let api = format!("https://update.code.visualstudio.com/api/update/{system}/stable/latest");
    let latest: Value = serde_json::from_str(&output(Command::new("curl").args(["-fsSL", "--retry", "3", &api]))?).context("VS Code's update service")?;
    let version = latest["productVersion"].as_str().context("VS Code's update service named no version")?.to_string();
    let url = latest["url"].as_str().context("VS Code's update service gave no url")?.to_string();
    Ok((version, url))
}

/// Where VS Code keeps its settings and chats, and whether the lab has to name it. Windows keeps it in the runner's own
/// AppData, which is where kairosd looks too.
fn vscode_data(home: &Path) -> Result<(PathBuf, bool)> {
    Ok(match OS {
        "linux" => (home.join(".config").join("Code"), false),
        // A macOS app finds Application Support from the account, not $HOME, and the folder's socket can't take a path
        // longer than 103 characters, so a short one, linked to where kairosd looks in the run's home.
        "macos" => {
            let short = PathBuf::from(format!("/tmp/lab-code-{}", std::process::id()));
            let _ = fs::remove_dir_all(&short);
            let support = home.join("Library").join("Application Support");
            fs::create_dir_all(&support)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(&short, support.join("Code"))?;
            (short, true)
        }
        _ => (PathBuf::from(std::env::var_os("APPDATA").context("no APPDATA")?).join("Code"), false),
    })
}

/// Install gives the person Hackatime's plugin and points WakaTime at kairosd, so the editor's own heartbeats are in the
/// run like on a real machine.
fn hackatime(exe: &Path, kairosd: &Path, p: &crate::Place) -> Result<()> {
    // From the home folder: a terminal in front running `code` in the lab's own checkout would be a project to Kairos.
    let home = |cmd: &mut Command| {
        cmd.current_dir(&p.home).env("HOME", &p.home).env("USERPROFILE", &p.home).env("KAIROS_DIR", &p.kd);
        for k in crate::STRAY_ENV {
            cmd.env_remove(k);
        }
    };
    let mut on = Command::new(kairosd.with_file_name(if cfg!(windows) { "kairos.exe" } else { "kairos" }));
    home(on.args(["wakatime", "on"]));
    output(&mut on)?;
    let dir = exe.parent().context("VS Code has no folder")?;
    let cli = match OS {
        "macos" => dir.parent().context("VS Code is in no bundle")?.join("Resources").join("app").join("bin").join("code"),
        "windows" => dir.join("bin").join("code.cmd"),
        _ => dir.join("bin").join("code"),
    };
    let mut add = Command::new(cli);
    home(add.args(["--install-extension", "WakaTime.vscode-wakatime"]));
    output(&mut add)?;
    Ok(())
}

/// A person who brings their own model adds it in the Language Models editor, which writes chatLanguageModels.json,
/// and lets the agent run its tools without asking each time.
fn vscode_setup(data: &Path, model_url: &str) -> Result<()> {
    let user = data.join("User");
    fs::create_dir_all(&user)?;
    let models = json!([{
        "name": "Lab", "vendor": "customendpoint", "apiKey": "lab", "apiType": "chat-completions",
        "models": [{ "id": "test-model", "name": "Lab Model", "url": format!("{model_url}/v1/chat/completions"),
                     "toolCalling": true, "vision": false, "maxInputTokens": 100000, "maxOutputTokens": 8000 }],
    }]);
    fs::write(user.join("chatLanguageModels.json"), serde_json::to_string_pretty(&models)?)?;
    let settings = json!({
        "telemetry.telemetryLevel": "off",
        "update.mode": "none",
        "extensions.autoUpdate": false,
        "workbench.startupEditor": "none",
        "security.workspace.trust.enabled": false,
        "chat.agentHost.byokModels.enabled": true,
        "chat.agentHost.byokModels.directEndpoints.enabled": true,
        "chat.tools.global.autoApprove": true,
        "chat.tools.global.autoApprove.optIn": true,
    });
    fs::write(user.join("settings.json"), serde_json::to_string_pretty(&settings)?)?;
    Ok(())
}

/// VS Code's first run: its welcome asks for a sign-in, then a theme, and the chat beside the editor picks up the model.
fn vscode_start(port: u16) -> Result<Page> {
    let mut page = Page::open(port, Duration::from_secs(90))?;
    // The chat beside the editor draws before the welcome does.
    page.wait_for(&["Continue without Signing In"], Duration::from_secs(90))?;
    page.press("Continue without Signing In", "Get Started")?;
    page.click("Get Started")?;
    // The welcome is still fading out.
    sleep(Duration::from_secs(2));
    page.widen_chat()?;
    let picked = |page: &mut Page| -> Result<bool> { Ok(page.ax()?.iter().any(|(_, n, _)| n == "Models, Lab Model")) };
    let until = Instant::now() + Duration::from_secs(90);
    let mut looked: Option<Instant> = None;
    while !picked(&mut page)? {
        if Instant::now() > until {
            // Indented, so the CI's result.txt keeps the lines.
            let width = page.eval("document.querySelector('.interactive-input-part')?.getBoundingClientRect().width ?? 0").unwrap_or_default();
            let ax = page.ax()?;
            let buttons: Vec<String> = ax.iter().filter(|(r, _, _)| r == "button").map(|(_, n, _)| n.clone()).collect();
            let names: Vec<String> = ax.into_iter().map(|(r, n, _)| format!("{r}: {n}")).take(80).collect();
            let indent = |s: &str| s.lines().map(|l| format!("  {l}")).collect::<Vec<_>>().join("\n");
            bail!("the chat never offered the lab's model (input width {width}). Page:\n{}\nButtons:\n{}\nAccessibility names:\n{}", indent(&page.text()?), indent(&buttons.join("\n")), indent(&names.join("\n")));
        }
        // Until the person opens the list of models once, the chat shows a note about adding one. Opened before its own
        // extension is up, the list has nothing in it and VS Code doesn't look again by itself.
        if looked.is_none_or(|t| t.elapsed() > Duration::from_secs(10)) && page.text()?.contains("Add Models") {
            if looked.is_some() {
                eprintln!("lab: in VS Code the list of models was empty, opening it again");
            }
            page.click("Add Models")?;
            sleep(Duration::from_secs(2));
            page.key("Escape")?;
            looked = Some(Instant::now());
        }
        sleep(Duration::from_millis(500));
    }
    Ok(page)
}

/// VS Code open on the project, for an agent in its own terminal: each new terminal runs the lab's pane, which connects
/// back on `port`.
pub struct Editor {
    child: std::process::Child,
    folder: PathBuf,
    /// Once past the welcome.
    page: Option<Page>,
}

impl Editor {
    /// The newest VS Code, before kairosd starts: downloading and unpacking it in the lab's terminal would show there.
    pub fn install(tools: &Path) -> Result<PathBuf> {
        let want = std::env::var("VSCODE").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "latest".into());
        let (exe, version) = find("vscode").context("the lab has no VS Code")?.install(&want, tools, None)?;
        eprintln!("lab: in VS Code {version}");
        Ok(exe)
    }

    pub fn open(exe: &Path, args: &Args, p: &crate::Place, model_url: &str, port: u16) -> Result<Editor> {
        let (data, named) = vscode_data(&p.home)?;
        if !named && args.real_home && OS == "windows" {
            // The runner's own, left by the run before: VS Code's welcome comes only on a first start.
            crate::clear(&data)?;
        }
        vscode_setup(&data, model_url)?;
        let file = data.join("User").join("settings.json");
        let mut settings: Value = serde_json::from_str(&fs::read_to_string(&file)?)?;
        let os = match OS {
            "macos" => "osx",
            "windows" => "windows",
            _ => "linux",
        };
        let pane = json!({ "path": std::env::current_exe()?, "args": ["pane", port.to_string(), p.project, "editor"] });
        settings[format!("terminal.integrated.profiles.{os}")] = json!({ "lab": pane });
        settings[format!("terminal.integrated.defaultProfile.{os}")] = json!("lab");
        settings["terminal.integrated.enablePersistentSessions"] = json!(false);
        settings["terminal.integrated.confirmOnKill"] = json!("never");
        fs::write(&file, serde_json::to_string_pretty(&settings)?)?;
        hackatime(exe, &args.kairosd, p)?;
        let mut cmd = Command::new(exe);
        if named {
            cmd.arg(format!("--user-data-dir={}", data.display()));
        }
        cmd.arg(format!("--remote-debugging-port={PORT}")).args(["--disable-workspace-trust", "--password-store=basic"]).arg(&p.project);
        let notes = p.project.join("notes.md");
        if notes.exists() {
            cmd.arg(notes);
        }
        if OS == "linux" {
            cmd.args(["--no-sandbox", "--disable-gpu"]);
        }
        if OS == "macos" {
            cmd.arg("--use-mock-keychain");
        }
        let log = || OpenOptions::new().create(true).append(true).open(p.run.join("app.log"));
        cmd.current_dir(&p.project).env("HOME", &p.home).env("USERPROFILE", &p.home).stdin(Stdio::null()).stdout(log()?).stderr(log()?);
        for k in STRAY_ENV {
            cmd.env_remove(k);
        }
        let child = cmd.spawn().with_context(|| format!("starting {}", exe.display()))?;
        let folder = exe.parent().context("VS Code has no folder")?.to_path_buf();
        let mut editor = Editor { child, folder, page: None };
        let page = match vscode_start(PORT) {
            Ok(page) => page,
            Err(e) => {
                drop(editor);
                keep_logs(&data.join("logs"), &p.run);
                return Err(e);
            }
        };
        editor.page = Some(page);
        Ok(editor)
    }

    /// A new terminal, from the command palette, and the lab process VS Code starts in it.
    pub fn terminal(&mut self, panes: &crate::pane::Panes) -> Result<crate::pane::Pane> {
        const COMMAND: &str = "Terminal: Create New Terminal";
        let page = self.page.as_mut().context("VS Code never got past its welcome")?;
        // What the palette holds while it is open and has the keys.
        let palette = "(() => { const i = document.querySelector('.quick-input-widget .quick-input-box input'); \
                       return i && i.offsetParent !== null && document.activeElement === i ? i.value : null; })()";
        for _ in 0..3 {
            // The last terminal may still be closing, and the palette closes when the focus moves.
            sleep(Duration::from_secs(2));
            page.key("F1")?;
            let until = Instant::now() + Duration::from_secs(5);
            while page.eval(palette)?.is_null() && Instant::now() < until {
                sleep(Duration::from_millis(200));
            }
            page.type_text(COMMAND)?;
            sleep(Duration::from_millis(800));
            let held = page.eval(palette)?;
            if held.as_str().is_some_and(|v| v.trim_start_matches('>').trim() == COMMAND) {
                page.key("Enter")?;
                if let Ok(pane) = panes.next_within(Duration::from_secs(20)) {
                    return Ok(pane);
                }
            }
            page.key("Escape")?;
            eprintln!("lab: no terminal came up in VS Code (the palette held {held}), trying again");
        }
        bail!("VS Code never started a terminal. It shows:\n{}", page.text()?)
    }

    pub fn text(&mut self) -> String {
        self.page.as_mut().and_then(|p| p.text().ok()).unwrap_or_default()
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        // Electron's helpers all run from the app's own folder.
        if cfg!(windows) {
            let _ = Command::new("taskkill").args(["/T", "/F", "/PID", &self.child.id().to_string()]).output();
            // Those that outlived it hold files in the run folder.
            stop_under(&[format!("{}\\", self.folder.display())]);
        } else {
            let _ = Command::new("pkill").arg("-f").arg(&self.folder).status();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The newest Codex app. Only the Mac's feed names versions.
fn codex_app(want: &str) -> Result<(String, String)> {
    let (version, url) = if OS == "macos" {
        let feed = output(Command::new("curl").args(["-fsSL", "--retry", "3", "https://persistent.oaistatic.com/codex-app-prod/appcast.xml"]))?;
        let url = feed.split("<enclosure url=\"").nth(1).and_then(|r| r.split('"').next()).context("no download in the Codex app's feed")?;
        let version = url.rsplit('-').next().and_then(|v| v.strip_suffix(".zip")).context("no version in the Codex app's download")?;
        (version.to_string(), url.to_string())
    } else {
        ("latest".to_string(), format!("https://persistent.oaistatic.com/codex-app-prod/ChatGPT-{}.msix", if ARCH == "aarch64" { "arm64" } else { "x64" }))
    };
    if want != "latest" && want != version {
        bail!("OpenAI only hands out the newest Codex app, {version}, not {want}");
    }
    Ok((version, url))
}

/// The newest Claude desktop. Linux builds are numbered apart from the Mac's and Windows'.
fn claude_desktop(want: &str) -> Result<(String, String)> {
    let get = |url: &str| output(Command::new("curl").args(["-fsSL", "--retry", "3", url]));
    let (version, url) = match OS {
        "linux" => {
            let apt = "https://downloads.claude.ai/claude-desktop/apt/stable";
            let packages = get(&format!("{apt}/dists/stable/main/binary-amd64/Packages"))?;
            let mut builds: Vec<(Vec<u64>, String, String)> = packages
                .split("\n\n")
                .filter(|p| p.lines().any(|l| l == "Package: claude-desktop"))
                .filter_map(|p| {
                    let field = |k: &str| p.lines().find_map(|l| l.strip_prefix(k)).map(str::trim);
                    let v = field("Version:")?;
                    Some((v.split('.').map(|n| n.parse().unwrap_or(0)).collect(), v.to_string(), format!("{apt}/{}", field("Filename:")?)))
                })
                .collect();
            builds.sort();
            let (_, version, url) = builds.pop().context("no claude-desktop in Anthropic's apt repo")?;
            (version, url)
        }
        "macos" => {
            let feed: Value = serde_json::from_str(&get("https://downloads.claude.ai/releases/darwin/universal/RELEASES.json")?).context("the Mac feed")?;
            let version = feed["currentRelease"].as_str().context("the Mac feed names no release")?;
            let url = feed["releases"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|r| r["version"] == version)
                .and_then(|r| r["updateTo"]["url"].as_str())
                .context("no download for the Mac's current release")?;
            (version.to_string(), url.to_string())
        }
        _ => {
            let base = "https://downloads.claude.ai/releases/win32/x64";
            // The list names only the newest, older packages stay up.
            if want != "latest" {
                return Ok((want.to_string(), format!("{base}/AnthropicClaude-{want}-full.nupkg")));
            }
            let list = get(&format!("{base}/RELEASES"))?;
            let name = list.lines().filter_map(|l| l.split_whitespace().nth(1)).filter(|n| n.ends_with("-full.nupkg")).last().context("no full package in the Windows list")?;
            let version = name.strip_prefix("AnthropicClaude-").and_then(|n| n.strip_suffix("-full.nupkg")).context("no version in the Windows package's name")?;
            (version.to_string(), format!("{base}/{name}"))
        }
    };
    if want != "latest" && want != version {
        bail!("the lab only finds the newest Claude desktop, {version}, not {want}");
    }
    Ok((version, url))
}

const CLAUDE_FILE: &str = "/etc/claude-desktop/managed-settings.json";
const CLAUDE_PLIST: &str = "/Library/Managed Preferences/com.anthropic.claudefordesktop.plist";
const CLAUDE_KEY: &str = r"HKLM:\SOFTWARE\Policies\Claude";

/// Claude desktop on the lab model the way an organization sets it up, the only way it runs with no sign-in. Auto mode
/// stays off: it asks the model about each command, which the lab model doesn't answer.
fn claude_policy(url: &str, run: &Path) -> Result<()> {
    let policy = json!({
        "inferenceProvider": "gateway",
        "inferenceGatewayBaseUrl": url,
        "inferenceGatewayApiKey": "lab",
        "inferenceModels": ["claude-sonnet-5"],
        "deploymentMode": "3p",
        "disableAutoUpdates": true,
        "autoModeEnabled": false,
    });
    match OS {
        "linux" => {
            let file = run.join("managed-settings.json");
            fs::write(&file, policy.to_string())?;
            // Root's file in root's folder, or none of it applies.
            output(Command::new("sudo").args(["install", "-D", "-m", "644", "-o", "root", "-g", "root"]).arg(&file).arg(CLAUDE_FILE))?;
        }
        "macos" => {
            let (from, plist) = (run.join("policy.json"), run.join("policy.plist"));
            fs::write(&from, policy.to_string())?;
            output(Command::new("plutil").args(["-convert", "xml1", "-o"]).arg(&plist).arg(&from))?;
            output(Command::new("sudo").args(["mkdir", "-p", "/Library/Managed Preferences"]))?;
            output(Command::new("sudo").args(["install", "-m", "644", "-o", "root", "-g", "wheel"]).arg(&plist).arg(CLAUDE_PLIST))?;
        }
        _ => {
            // It reads text and numbers only: a list as its JSON text, a switch as 0 or 1.
            let mut ps = format!("New-Item -Path '{CLAUDE_KEY}' -Force | Out-Null; ");
            for (k, v) in policy.as_object().into_iter().flatten() {
                let (value, kind) = match v {
                    Value::Bool(b) => (u8::from(*b).to_string(), "DWord"),
                    Value::String(s) => (format!("'{s}'"), "String"),
                    other => (format!("'{other}'"), "String"),
                };
                ps += &format!("New-ItemProperty -Path '{CLAUDE_KEY}' -Name {k} -Value {value} -PropertyType {kind} -Force | Out-Null; ");
            }
            output(Command::new("powershell").args(["-NoProfile", "-Command", &ps]))?;
        }
    }
    Ok(())
}

fn claude_policy_off() {
    let _ = match OS {
        "linux" => Command::new("sudo").args(["rm", "-f", CLAUDE_FILE]).output(),
        "macos" => Command::new("sudo").args(["rm", "-f", CLAUDE_PLIST]).output(),
        _ => Command::new("powershell").args(["-NoProfile", "-Command", &format!("Remove-Item -Path '{CLAUDE_KEY}' -Recurse -Force")]).output(),
    };
}

/// Claude desktop's first run: a welcome saying the organization set it up, then the link again (the first one came
/// before it was ready) and its question whether to trust the folder. Each time the button wanted is the second one.
/// From 20 it asks what kind of work the person does after the welcome, and takes no link until that's answered.
fn claude_start(person: &Person, exe: &Path, version: &str, link: &str, home: &Path, run: &Path) -> Result<()> {
    // The keys go in blind, so what each one landed on is kept.
    mac_allow(run);
    screenshot(&run.join("start0.png"));
    person.tab()?;
    person.enter()?;
    sleep(Duration::from_secs(5));
    screenshot(&run.join("start1.png"));
    if !crate::older(version, "20") {
        mac_allow(run);
        person.tab()?;
        person.enter()?;
        sleep(Duration::from_secs(1));
        for _ in 0..2 {
            person.down()?;
            sleep(Duration::from_millis(300));
        }
        screenshot(&run.join("role0.png"));
        person.enter()?;
        sleep(Duration::from_secs(1));
        screenshot(&run.join("role1.png"));
        person.tab()?;
        person.enter()?;
        sleep(Duration::from_secs(5));
        screenshot(&run.join("role2.png"));
    }
    open_link(exe, link, home, run)?;
    sleep(Duration::from_secs(6));
    mac_allow(run);
    screenshot(&run.join("start2.png"));
    person.tab()?;
    person.enter()?;
    sleep(Duration::from_secs(3));
    screenshot(&run.join("start3.png"));
    mac_allow(run);
    Ok(())
}

fn open_link(exe: &Path, link: &str, home: &Path, run: &Path) -> Result<()> {
    if OS == "macos" {
        // A Mac app takes links from the system, not from a second copy of itself.
        let bundle = exe.ancestors().nth(3).context("the app is in no bundle")?;
        output(Command::new("open").arg("-a").arg(bundle).arg(link))?;
    } else {
        // A second copy hands its link to the first and quits.
        let log = OpenOptions::new().create(true).append(true).open(run.join("app.log"))?;
        let mut again = Command::new(exe);
        again.arg(link).env("HOME", home).env("USERPROFILE", home).stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
        // With the runner's XDG_CONFIG_HOME it would look for the first copy in another settings folder and start anew.
        for k in crate::STRAY_ENV {
            again.env_remove(k);
        }
        if OS == "linux" {
            again.args(["--no-sandbox", "--disable-gpu"]);
        }
        again.spawn()?;
    }
    Ok(())
}

/// What the Mac shows besides the app's page: every process with a window, the windows and what a screen reader finds in
/// them, the system's own dialogs among them. `electron` is an app whose page gets its screen reader switched on first.
fn mac_ax(to: &Path, electron: &str) {
    if OS != "macos" {
        return;
    }
    let script = r#"
tell application "System Events"
  if "APP" is not "" then
    try
      set value of attribute "AXManualAccessibility" of process "APP" to true
    end try
    delay 3
  end if
  set out to ""
  repeat with p in (every process)
    try
      set pn to name of p
      set ws to (every window of p)
      if (count of ws) > 0 then
        set out to out & "== " & pn & " pid " & (unix id of p) & " frontmost " & (frontmost of p) & linefeed
        repeat with w in ws
          try
            set out to out & "  window: " & (name of w) & linefeed
          end try
          if pn is not "Terminal" then
            set n to 0
            try
              repeat with e in (entire contents of w)
                set n to n + 1
                if n > 250 then exit repeat
                set r to ""
                set t to ""
                set v to ""
                try
                  set r to (role of e) as text
                end try
                try
                  set t to (name of e) as text
                end try
                try
                  set v to (value of e) as text
                end try
                set out to out & "    " & r & ": " & t & " | " & v & linefeed
              end repeat
            end try
          end if
        end repeat
      end if
    end try
  end repeat
end tell
return out
"#
    .replace("APP", electron);
    let out = Command::new("perl").args(["-e", "alarm 90; exec @ARGV", "osascript", "-e", &script]).output();
    let text = match out {
        Ok(o) => format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)),
        Err(e) => e.to_string(),
    };
    let _ = fs::write(to, text);
    if let Ok(o) = Command::new("lsappinfo").arg("front").output() {
        let _ = fs::write(to.with_extension("front.txt"), o.stdout);
    }
}

/// The Mac's own permission dialogs ("X would like to access ..."), which sit over the app and take the keys. A person
/// allows them. What each one said, and who asked, is kept in the run folder.
fn mac_allow(run: &Path) {
    if OS != "macos" {
        return;
    }
    let script = r#"
tell application "System Events"
  if not (exists process "UserNotificationCenter") then return ""
  tell process "UserNotificationCenter"
    if (count of windows) is 0 then return ""
    set w to window 1
    set out to ""
    repeat with i from 1 to count of static texts of w
      try
        set out to out & ((value of static text i of w) as text) & linefeed
      end try
      try
        set out to out & ((name of static text i of w) as text) & linefeed
      end try
    end repeat
    set allow to 0
    repeat with i from 1 to count of buttons of w
      set b to ""
      try
        set b to (name of button i of w) as text
      end try
      if b is "" or b is "missing value" then
        try
          set b to (title of button i of w) as text
        end try
      end if
      set out to out & "[" & b & "] "
      if b is "Allow" or b is "OK" then set allow to i
    end repeat
    if allow is 0 then return out & linefeed & "clicked nothing"
    click button allow of w
    return out & linefeed & "clicked"
  end tell
end tell
"#;
    let mut said = String::new();
    for _ in 0..5 {
        let Ok(o) = Command::new("perl").args(["-e", "alarm 20; exec @ARGV", "osascript", "-e", script]).output() else { break };
        let one = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        if one.trim().is_empty() {
            break;
        }
        said += &format!("{one}\n");
        sleep(Duration::from_secs(1));
    }
    if said.is_empty() {
        return;
    }
    eprintln!("lab: a system dialog was up: {}", said.trim().replace('\n', " / "));
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(run.join("dialogs.txt")) {
        let _ = std::io::Write::write_all(&mut f, format!("{said}\n").as_bytes());
    }
}

/// What the page's screen reader names, one line each, kept in the run folder.
fn ax_lines(page: &mut Page, to: &Path) {
    if let Ok(ax) = page.ax() {
        let lines: Vec<String> = ax.iter().map(|(r, n, _)| format!("{r}: {}", n.chars().take(120).collect::<String>())).collect();
        let _ = fs::write(to, lines.join("\n"));
    }
}

#[cfg(windows)]
fn front_title() -> String {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowTextW};
    let mut buf = [0u16; 256];
    let n = unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return String::new();
        }
        GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32)
    };
    if n <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..n as usize])
}

#[cfg(not(windows))]
fn front_title() -> String {
    String::new()
}

/// A person adds a project to the Codex app's empty list: "Choose project" opens a dialog that asks for a name and a folder
/// on this computer, which the system's folder panel picks (there "/" opens the field for a path).
fn codex_add_project(page: &mut Page, run: &Path, project: &str, person: &Person, folder: &Path) -> Result<String> {
    let has = |page: &mut Page, role: &str, name: &str| -> Result<bool> { Ok(page.ax()?.iter().any(|(r, n, _)| r == role && n == name)) };
    let wait = |page: &mut Page, role: &str, name: &str, secs: u64| -> Result<bool> {
        let until = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < until {
            if has(&mut *page, role, name)? {
                return Ok(true);
            }
            sleep(Duration::from_millis(500));
        }
        Ok(false)
    };
    let mut log = String::new();
    let clicked = page.ax_click(&["button"], "Choose project")?;
    let opened = clicked && wait(page, "textbox", "Project name", 10)?;
    log += &format!("Choose project clicked {clicked}, the dialog is open: {opened}\n");
    if !opened || !matches!(OS, "macos" | "windows") {
        return Ok(log);
    }
    page.ax_click(&["textbox"], "Project name")?;
    page.type_text(project)?;
    sleep(Duration::from_secs(1));
    ax_lines(page, &run.join("ax-dialog.txt"));
    let added = format!("Remove {project}");
    let mut ok = false;
    for attempt in 1..=3 {
        let add = page.ax_click(&["button"], "Add")?;
        if OS == "windows" {
            // The folder picker is the system's: a path in its name field and Enter go into the folder, a second Enter picks it.
            let until = Instant::now() + Duration::from_secs(15);
            while Instant::now() < until && front_title() != "Select Project Root" {
                sleep(Duration::from_millis(250));
            }
            sleep(Duration::from_millis(500));
            screenshot(&run.join("picker0.png"));
            person.type_text(&folder.to_string_lossy())?;
            sleep(Duration::from_secs(1));
            screenshot(&run.join("picker1.png"));
            person.enter()?;
            sleep(Duration::from_secs(3));
            screenshot(&run.join("picker2.png"));
            person.enter()?;
            sleep(Duration::from_secs(3));
            screenshot(&run.join("picker3.png"));
        } else {
            sleep(Duration::from_secs(4));
            if let Some(list) = std::env::var_os("WINDOWS") {
                if let Ok(o) = Command::new(list).output() {
                    let _ = fs::write(run.join("windows-add.txt"), o.stdout);
                }
            }
            screenshot(&run.join("picker0.png"));
            mac_allow(run);
            screenshot(&run.join("picker1.png"));
            person.go_to_folder()?;
            sleep(Duration::from_secs(2));
            screenshot(&run.join("picker-goto.png"));
            person.type_text(&folder.to_string_lossy())?;
            sleep(Duration::from_secs(1));
            screenshot(&run.join("picker2.png"));
            person.enter()?;
            sleep(Duration::from_secs(2));
            screenshot(&run.join("picker3.png"));
            person.enter()?;
            sleep(Duration::from_secs(3));
            screenshot(&run.join("picker4.png"));
        }
        ax_lines(page, &run.join("ax-folder.txt"));
        ok = wait(page, "button", &added, 5)?;
        log += &format!("try {attempt}: Add clicked {add}, folder added: {ok}\n");
        if ok || !has(page, "button", "Add")? {
            break;
        }
        sleep(Duration::from_secs(1));
    }
    if !ok {
        bail!("the Codex app never added {}:\n{log}", folder.display());
    }
    let create = page.ax_click(&["button"], "Create project")?;
    log += &format!("Create project clicked {create}\n");
    sleep(Duration::from_secs(3));
    ax_lines(page, &run.join("ax-after-add.txt"));
    if let Some((_, shown, _)) = page.ax()?.into_iter().find(|(r, n, _)| r == "StaticText" && n.contains("ChatGPT") && (n.starts_with('/') || n.contains(":\\"))) {
        bail!("the Codex app used {shown} instead of {}:\n{log}", folder.display());
    }
    // It asks whether to trust the folder.
    let trusted = page.ax_click(&["button"], "Trust folder")?;
    log += &format!("Trust folder clicked {trusted}\n");
    sleep(Duration::from_secs(3));
    Ok(log)
}

/// The whole screen. On macOS the lab's Terminal may not record it, and asking puts up a dialog that takes the next keys, so
/// the CI step, which may, takes it (lab.yml).
fn screenshot(to: &Path) {
    let _ = match OS {
        "macos" => {
            let Some(temp) = std::env::var_os("RUNNER_TEMP") else { return };
            let ask = Path::new(&temp).join("shoot");
            let _ = fs::write(&ask, to.to_string_lossy().as_bytes());
            let until = Instant::now() + Duration::from_secs(5);
            while ask.exists() && Instant::now() < until {
                sleep(Duration::from_millis(100));
            }
            return;
        }
        "linux" => Command::new("import").args(["-window", "root"]).arg(to).status(),
        "windows" => {
            let grab = format!("Add-Type -AssemblyName System.Windows.Forms,System.Drawing; $b = [System.Windows.Forms.SystemInformation]::VirtualScreen; \
                $bmp = New-Object System.Drawing.Bitmap $b.Width, $b.Height; $g = [System.Drawing.Graphics]::FromImage($bmp); \
                $g.CopyFromScreen($b.Location, [System.Drawing.Point]::Empty, $b.Size); $bmp.Save('{}')", to.display());
            Command::new("powershell").args(["-NoProfile", "-Command", &grab]).status()
        }
        _ => return,
    };
}

/// The Codex app's first run: what kind of work and a setup to skip. `--open-project` lists the project, and a new chat
/// starts in it from its button there. Each screen it shows and what the lab clicked there are kept in the run folder.
fn codex_start(page: &mut Page, run: &Path, project: &str, person: &Person, folder: &Path) -> Result<()> {
    let ways = ["Go to ChatGPT", "Skip", "Continue", "Continue without administrator access"];
    let mut log = String::new();
    for step in 0..10 {
        // Run as its package, it first makes its Windows sandbox, which takes minutes. Between two screens the page is blank.
        let (mut blank, began, mut seen) = (Instant::now(), Instant::now(), false);
        while blank.elapsed() < Duration::from_secs(60) && began.elapsed() < Duration::from_secs(300) {
            let ax = page.ax()?;
            if ax.iter().any(|(_, n, _)| n == "Finishing Windows setup") {
                blank = Instant::now();
                seen = false;
                sleep(Duration::from_secs(1));
                continue;
            }
            let shows = ax.iter().any(|(r, n, _)| r == "textbox" || n == "Engineering" || ways.contains(&n.as_str()));
            if shows && seen {
                break;
            }
            // Still there two seconds later, or it was only passing by.
            seen = shows;
            sleep(Duration::from_millis(if shows { 2000 } else { 500 }));
        }
        if let Ok(shot) = page.call("Page.captureScreenshot", json!({ "format": "png" })) {
            fs::write(run.join(format!("shot{step}.b64")), shot["data"].as_str().unwrap_or_default())?;
        }
        let ax = page.ax()?;
        let lines: Vec<String> = ax.iter().map(|(r, n, _)| format!("{r}: {}", n.chars().take(120).collect::<String>())).collect();
        fs::write(run.join(format!("ax{step}.txt")), lines.join("\n"))?;
        let has = |roles: &[&str], name: &str| ax.iter().any(|(r, n, _)| roles.contains(&r.as_str()) && n == name);
        let mut did = Vec::new();
        // Its setup asks what kind of work, then thinks, and lets you skip to the app.
        if has(&["radio"], "Engineering") && has(&["button"], "Continue") && page.ax_click(&["radio"], "Engineering")? {
            did.push("Engineering");
            sleep(Duration::from_secs(1));
        }
        let ways = ["Go to ChatGPT", "Skip", "Continue", "Continue without administrator access"];
        let roles = ["button", "link", "tab", "menuitem", "menuitemradio", "option", "radio"];
        if let Some(name) = ways.into_iter().find(|n| has(&roles, n)) {
            page.ax_click(&roles, name)?;
            did.push(name);
        }
        log += &format!("step {step}: clicked {did:?}\n");
        if did.is_empty() {
            fs::write(run.join("steps.txt"), &log)?;
            if !ax.iter().any(|(r, _, _)| r == "textbox") {
                bail!("the Codex app shows no message box:\n{log}");
            }
            let new = format!("Start new chat in {project}");
            if !page.ax_click(&["button"], &new)? {
                // 26.1209 on macOS opens on an empty project list whatever --open-project said.
                log += &codex_add_project(page, run, project, person, folder)?;
                fs::write(run.join("steps.txt"), &log)?;
                let until = Instant::now() + Duration::from_secs(15);
                let mut started = false;
                while Instant::now() < until {
                    if page.ax_click(&["button"], &new)? {
                        started = true;
                        break;
                    }
                    sleep(Duration::from_millis(500));
                }
                if !started {
                    bail!("the Codex app lists no {project}:\n{log}");
                }
            }
            sleep(Duration::from_secs(3));
            let unset = |page: &mut Page| -> Result<bool> { Ok(page.ax()?.iter().any(|(r, n, _)| r == "button" && n == "Choose project")) };
            // The sidebar button can leave the message box without a project; its own picker sets one.
            if unset(&mut *page)? && page.ax_click(&["button"], "Choose project")? {
                sleep(Duration::from_secs(1));
                let picked = page.ax_click(&["menuitem", "menuitemradio", "option", "listitem", "radio"], project)?;
                log += &format!("picked {project} in the message box: {picked}\n");
                sleep(Duration::from_secs(2));
            }
            // On Windows the app ignores config.toml's full access and runs commands in its own sandbox, where .git is
            // read only, so the script's commits fail.
            let full = |page: &mut Page| -> Result<bool> { Ok(page.ax()?.iter().any(|(r, n, _)| r == "StaticText" && n == "Full access")) };
            if !full(&mut *page)? && page.ax_click(&["button"], "Change permissions")? {
                sleep(Duration::from_secs(1));
                let ax = page.ax()?;
                let lines: Vec<String> = ax.iter().map(|(r, n, _)| format!("{r}: {}", n.chars().take(120).collect::<String>())).collect();
                fs::write(run.join("ax-perms.txt"), lines.join("\n"))?;
                let items = ["menuitem", "menuitemradio", "menuitemcheckbox", "option", "radio", "button"];
                let name = ax.iter().find(|(r, n, _)| items.contains(&r.as_str()) && n.starts_with("Full access")).map(|x| x.1.clone());
                let picked = match name {
                    Some(name) => page.ax_click(&items, &name)?,
                    None => false,
                };
                sleep(Duration::from_secs(2));
                let ax = page.ax()?;
                let lines: Vec<String> = ax.iter().map(|(r, n, _)| format!("{r}: {}", n.chars().take(120).collect::<String>())).collect();
                fs::write(run.join("ax-perms2.txt"), lines.join("\n"))?;
                if ax.iter().any(|(r, _, _)| r == "dialog" || r == "alertdialog") {
                    for ok in ["Continue", "Enable", "Turn on", "Confirm", "Allow", "Yes"] {
                        if page.ax_click(&["button"], ok)? {
                            log += &format!("confirmed full access with {ok:?}\n");
                            sleep(Duration::from_secs(2));
                            break;
                        }
                    }
                }
                log += &format!("picked full access: {picked}, now full: {}\n", full(&mut *page)?);
            }
            let ax = page.ax()?;
            let lines: Vec<String> = ax.iter().map(|(r, n, _)| format!("{r}: {}", n.chars().take(120).collect::<String>())).collect();
            fs::write(run.join("ax-chat.txt"), lines.join("\n"))?;
            fs::write(run.join("steps.txt"), &log)?;
            if unset(&mut *page)? {
                bail!("the new chat in the Codex app is in no project");
            }
            return Ok(());
        }
        sleep(Duration::from_secs(5));
    }
    fs::write(run.join("steps.txt"), &log)?;
    bail!("the Codex app kept asking:\n{log}")
}

struct Page {
    ws: WebSocket<MaybeTlsStream<TcpStream>>,
    next: u64,
}

impl Page {
    fn open(port: u16, within: Duration) -> Result<Page> {
        Page::open_where(port, within, |t| t["type"] == "page")
    }

    /// The first of the app's pages and frames that `fits`.
    fn open_where(port: u16, within: Duration, fits: impl Fn(&Value) -> bool) -> Result<Page> {
        let until = Instant::now() + within;
        loop {
            let list = Command::new("curl").args(["-fsS", "-m", "5", &format!("http://127.0.0.1:{port}/json")]).output();
            let page = list.ok().and_then(|o| serde_json::from_slice::<Value>(&o.stdout).ok()).and_then(|v| {
                v.as_array()?.iter().find(|t| fits(t))?["webSocketDebuggerUrl"].as_str().map(str::to_string)
            });
            if let Some(url) = page {
                let (ws, _) = tungstenite::connect(url.as_str()).context("the app's debugging port")?;
                // A page that stops answering fails the run instead of holding the machine.
                if let MaybeTlsStream::Plain(s) = ws.get_ref() {
                    s.set_read_timeout(Some(Duration::from_secs(60)))?;
                }
                return Ok(Page { ws, next: 0 });
            }
            if Instant::now() > until {
                bail!("the app never opened a page on port {port}");
            }
            sleep(Duration::from_millis(500));
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next += 1;
        let id = self.next;
        self.ws.send(Message::Text(json!({ "id": id, "method": method, "params": params }).to_string()))?;
        loop {
            if let Message::Text(t) = self.ws.read().with_context(|| format!("the app never answered {method}"))? {
                let v: Value = serde_json::from_str(&t)?;
                if v["id"] == id {
                    if let Some(e) = v.get("error") {
                        bail!("{method}: {e}");
                    }
                    return Ok(v["result"].clone());
                }
            }
        }
    }

    fn eval(&mut self, expr: &str) -> Result<Value> {
        let r = self.call("Runtime.evaluate", json!({ "expression": expr, "returnByValue": true, "awaitPromise": true }))?;
        Ok(r["result"]["value"].clone())
    }

    fn text(&mut self) -> Result<String> {
        Ok(self.eval("document.body ? document.body.innerText : ''")?.as_str().unwrap_or_default().to_string())
    }

    /// Waits for any of the texts on the page and gives back the page.
    fn wait_for(&mut self, any: &[&str], within: Duration) -> Result<String> {
        let until = Instant::now() + within;
        loop {
            let text = self.text()?;
            if any.iter().any(|w| text.contains(w)) {
                return Ok(text);
            }
            if Instant::now() > until {
                bail!("the app never showed {any:?}. Page:\n{text}");
            }
            sleep(Duration::from_millis(300));
        }
    }

    /// A left click in the middle of an element, found by a script that gives back its box.
    fn click_at(&mut self, find: &str, what: &str) -> Result<()> {
        let at = self.eval(&format!("(() => {{ const e = {find}; if (!e) return null; e.scrollIntoView({{ block: 'center' }}); const r = e.getBoundingClientRect(); return [r.x + r.width / 2, r.y + r.height / 2]; }})()"))?;
        let (Some(x), Some(y)) = (at[0].as_f64(), at[1].as_f64()) else { bail!("nothing to click for {what:?}. Page:\n{}", self.text()?) };
        self.call("Input.dispatchMouseEvent", json!({ "type": "mouseMoved", "x": x, "y": y }))?;
        self.call("Input.dispatchMouseEvent", json!({ "type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1 }))?;
        sleep(Duration::from_millis(60));
        self.call("Input.dispatchMouseEvent", json!({ "type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1 }))?;
        Ok(())
    }

    /// Clicks the smallest visible element whose own text is `label`.
    fn click(&mut self, label: &str) -> Result<()> {
        let find = format!(
            "[...document.querySelectorAll('button, a, [role=button], [role=menuitem], [role=option], div, span')]
               .filter(e => {{ const r = e.getBoundingClientRect(); return r.width > 0 && r.height > 0 && (e.innerText || '').trim() === {label:?}; }})
               .sort((a, b) => a.getBoundingClientRect().width * a.getBoundingClientRect().height - b.getBoundingClientRect().width * b.getBoundingClientRect().height)[0]"
        );
        self.click_at(&find, label)
    }

    /// Clicks `label` until `next` shows, the way a person clicks again when the app was still busy.
    fn press(&mut self, label: &str, next: &str) -> Result<()> {
        for _ in 0..6 {
            self.click(label)?;
            if self.wait_for(&[next], Duration::from_secs(10)).is_ok() {
                return Ok(());
            }
        }
        bail!("clicking {label:?} never brought up {next:?}. Page:\n{}", self.text()?)
    }

    /// VS Code folds the chat's model picker into a menu once the chat is narrow, which a small window makes it (1.150
    /// at a window 800 pixels wide, 1.149 at 640). Drags the sash beside the chat to the left to give it room back.
    fn widen_chat(&mut self) -> Result<()> {
        let at = self.eval(
            "(() => { const i = document.querySelector('.interactive-input-part'), a = document.querySelector('.part.auxiliarybar'); \
               if (!i || !a) return null; \
               const w = i.getBoundingClientRect().width; \
               if (w >= 380) return null; \
               const l = a.getBoundingClientRect().left; \
               const s = [...document.querySelectorAll('.monaco-sash.vertical')].map(e => e.getBoundingClientRect()).filter(r => r.height > 100) \
                 .sort((p, q) => Math.abs(p.x + p.width / 2 - l) - Math.abs(q.x + q.width / 2 - l))[0]; \
               return s ? [s.x + s.width / 2, s.y + s.height / 2, Math.min(260, Math.ceil(420 - w))] : null; })()",
        )?;
        let (Some(x), Some(y), Some(drag)) = (at[0].as_f64(), at[1].as_f64(), at[2].as_f64()) else { return Ok(()) };
        self.call("Input.dispatchMouseEvent", json!({ "type": "mouseMoved", "x": x, "y": y }))?;
        self.call("Input.dispatchMouseEvent", json!({ "type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1 }))?;
        let steps = (drag / 10.0).ceil() as i32;
        for i in 1..=steps {
            let dx = (f64::from(i) * 10.0).min(drag);
            self.call("Input.dispatchMouseEvent", json!({ "type": "mouseMoved", "x": x - dx, "y": y, "buttons": 1 }))?;
        }
        self.call("Input.dispatchMouseEvent", json!({ "type": "mouseReleased", "x": x - drag, "y": y, "button": "left", "clickCount": 1 }))?;
        Ok(())
    }

    /// What the page shows a screen reader: role and name of each named node, with its node for clicking.
    fn ax(&mut self) -> Result<Vec<(String, String, Option<u64>)>> {
        let tree = self.call("Accessibility.getFullAXTree", json!({}))?;
        let nodes = tree["nodes"].as_array().cloned().unwrap_or_default();
        Ok(nodes
            .iter()
            .filter(|n| n["ignored"] != json!(true))
            .filter_map(|n| {
                let name = n["name"]["value"].as_str().unwrap_or_default().trim().to_string();
                (!name.is_empty()).then(|| (n["role"]["value"].as_str().unwrap_or_default().to_string(), name, n["backendDOMNodeId"].as_u64()))
            })
            .collect())
    }

    /// A left click in the middle of the first node a screen reader names `name`, of one of `roles`.
    fn ax_click(&mut self, roles: &[&str], name: &str) -> Result<bool> {
        let Some(id) = self.ax()?.into_iter().find(|(r, n, id)| roles.contains(&r.as_str()) && n == name && id.is_some()).and_then(|x| x.2) else {
            return Ok(false);
        };
        let quad = self.call("DOM.getBoxModel", json!({ "backendNodeId": id }))?["model"]["content"].clone();
        let q: Vec<f64> = quad.as_array().context("no box")?.iter().filter_map(Value::as_f64).collect();
        let (x, y) = ((q[0] + q[2] + q[4] + q[6]) / 4.0, (q[1] + q[3] + q[5] + q[7]) / 4.0);
        self.call("Input.dispatchMouseEvent", json!({ "type": "mouseMoved", "x": x, "y": y }))?;
        self.call("Input.dispatchMouseEvent", json!({ "type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1 }))?;
        sleep(Duration::from_millis(60));
        self.call("Input.dispatchMouseEvent", json!({ "type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1 }))?;
        Ok(true)
    }

    fn type_text(&mut self, text: &str) -> Result<()> {
        for c in text.chars() {
            let s = c.to_string();
            self.call("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": s, "text": s, "unmodifiedText": s }))?;
            self.call("Input.dispatchKeyEvent", json!({ "type": "keyUp", "key": s }))?;
            sleep(Duration::from_millis(25));
        }
        Ok(())
    }

    /// Pastes the image and waits until the page shows it.
    fn paste_image(&mut self, person: &Person, image: &Path) -> Result<()> {
        const SHOWN: &str = "document.querySelectorAll('img').length";
        let before = self.eval(SHOWN)?.as_u64();
        let run = image.parent().context("the image is in no folder")?;
        // A Mac's first paste often does nothing.
        for _ in 0..3 {
            // The app's other keys come through the page, this one from the system, whose dialogs would take it.
            mac_allow(run);
            person.paste_image(image)?;
            let until = Instant::now() + Duration::from_secs(8);
            while Instant::now() < until {
                if self.eval(SHOWN)?.as_u64() > before {
                    // It may still be on its way to the app's server.
                    sleep(Duration::from_secs(2));
                    return Ok(());
                }
                sleep(Duration::from_millis(300));
            }
        }
        screenshot(&run.join("paste.png"));
        bail!("the pasted image never showed. Page:\n{}", self.text()?)
    }

    fn key(&mut self, key: &str) -> Result<()> {
        let code = match key {
            "Enter" => 13,
            "Backspace" => 8,
            "Escape" => 27,
            "F1" => 112,
            _ => bail!("the lab has no key {key}"),
        };
        let mut down = json!({ "type": "keyDown", "key": key, "code": key, "windowsVirtualKeyCode": code });
        if key == "Enter" {
            down["text"] = json!("\r");
        }
        self.call("Input.dispatchKeyEvent", down)?;
        self.call("Input.dispatchKeyEvent", json!({ "type": "keyUp", "key": key, "code": key, "windowsVirtualKeyCode": code }))?;
        Ok(())
    }
}

/// T3 Code's first run: a welcome page, then a project from a folder on disk, then a thread's message box.
fn t3_start(page: &mut Page, project: &Path, pick: Option<&Pick>) -> Result<()> {
    // Each run starts from a fresh home, so the welcome page always comes, sometimes a moment after the app's frame.
    // 0.1.15 dropped the welcome title, its page starts with the agents.
    page.wait_for(&["Welcome to T3 Code", "Add more agents", "Skip for now"], Duration::from_secs(90))?;
    // 0.1.16 asks to sign in before the agents.
    if page.text()?.contains("Skip for now") {
        page.press("Skip for now", "Start")?;
    }
    if let Some(p) = pick.filter(|p| p.off) {
        // The list of agents comes once the app has looked for them, the ones it didn't find folded away below.
        let find = format!("document.querySelector('[aria-label=\"Turn on: {}\"]')", p.name);
        let until = Instant::now() + Duration::from_secs(60);
        let mut unfolded = false;
        while page.eval(&format!("!!{find}"))? != json!(true) && Instant::now() < until {
            let text = page.text()?;
            if !unfolded && !text.contains("Checking") {
                if let Some(more) = ["Add more agents", "Set up an agent"].into_iter().find(|m| text.contains(m)) {
                    page.click(more)?;
                    unfolded = true;
                }
            }
            sleep(Duration::from_millis(500));
        }
        // Clicked again while the list is still unfolding, until the button gives way to the agent's state.
        for _ in 0..6 {
            page.click_at(&find, &format!("Turn on {}", p.name))?;
            let until = Instant::now() + Duration::from_secs(10);
            while page.eval(&format!("!!{find}"))? == json!(true) && Instant::now() < until {
                sleep(Duration::from_millis(500));
            }
            if page.eval(&format!("!!{find}"))? != json!(true) {
                break;
            }
        }
    }
    // Start stays greyed out until an agent is ready, which takes the agent's own server a moment.
    page.press("Start", "Add project")?;
    page.press("Add project", "Local folder")?;
    page.press("Local folder", "Directories")?;
    sleep(Duration::from_secs(1));
    // The folder box starts at ~/.
    page.key("Backspace")?;
    page.key("Backspace")?;
    page.type_text(&project.to_string_lossy())?;
    sleep(Duration::from_secs(1));
    page.key("Enter")?;
    page.wait_for(&["Ask anything"], Duration::from_secs(30))?;
    sleep(Duration::from_secs(2));
    if let Some(p) = pick {
        // The model button under the message box, the agent on the picker's side, then the model by name.
        page.click_at("document.querySelector('[data-chat-provider-model-picker=\"true\"]')", "the model picker")?;
        sleep(Duration::from_secs(1));
        page.click_at(&format!("document.querySelector('[data-model-picker-provider=\"{}\"]')", p.id), p.name)?;
        sleep(Duration::from_secs(1));
        // Codex sends every model it lists to the lab's provider. OpenCode also offers its own hosted models, which
        // must never get the lab's prompts.
        if let Some(model) = p.model {
            page.type_text(model)?;
            sleep(Duration::from_secs(1));
        }
        page.click_at("document.querySelector('[data-model-picker-content] [role=option]:not([aria-expanded])')", &format!("a {} model", p.name))?;
        sleep(Duration::from_secs(1));
        let shown = page.eval("(document.querySelector('[data-chat-provider-model-picker=\"true\"]') || {}).innerText || ''")?;
        if let Some(model) = p.model.filter(|m| !shown.as_str().is_some_and(|s| s.contains(m))) {
            bail!("picked {model} but the model button says {shown}. Page:\n{}", page.text()?);
        }
        // Picking a model moves on to its reasoning levels, the default is fine.
        page.key("Escape")?;
        sleep(Duration::from_secs(1));
    }
    Ok(())
}

/// One turn as a person takes it: reading what came before and typing, hands off while the agent works.
struct Turns<'a> {
    model: &'a Model,
    person: &'a Person,
    restart: &'a mut dyn FnMut() -> Result<()>,
    image: &'a Path,
}

impl Turns<'_> {
    fn take(&mut self, i: usize, turn: &scenario::Turn, mut send: impl FnMut(&str) -> Result<()>, page: impl Fn() -> String) -> Result<()> {
        if turn.restart {
            self.person.busy(false);
            sleep(Duration::from_secs(6));
            (self.restart)()?;
            sleep(Duration::from_secs(4));
        }
        self.person.busy(true);
        self.model.arm(i);
        send(turn.prompt)?;
        self.person.busy(false);
        let until = Instant::now() + Duration::from_secs(90);
        while !self.model.said(i) {
            if Instant::now() > until {
                bail!("turn {} never finished. Page:\n{}", i + 1, page());
            }
            sleep(Duration::from_millis(200));
        }
        self.person.busy(true);
        sleep(Duration::from_secs(if turn.image && turn.prompt.is_empty() { 20 } else { 4 }));
        Ok(())
    }
}

/// Says in OpenCode's settings that the lab's model reads images, in the words of 1.x and of 2.x.
fn opencode_sees(home: &Path) -> Result<()> {
    let path = home.join(".config").join("opencode").join("opencode.json");
    let mut config: Value = serde_json::from_str(&fs::read_to_string(&path)?)?;
    let media = json!({ "input": ["text", "image"], "output": ["text"] });
    config["provider"]["lab"]["models"]["test-model"] = json!({ "attachment": true, "tool_call": true, "modalities": media });
    if config["providers"].is_object() {
        let mut can = media;
        can["tools"] = json!(true);
        config["providers"]["lab"]["models"]["test-model"] = json!({ "capabilities": can });
    }
    fs::write(&path, serde_json::to_string_pretty(&config)?)?;
    Ok(())
}

/// The Antigravity IDE's first run: a welcome over the editor and the agent's terms in its panel, then its message box.
fn antigravity_start(port: u16) -> Result<Page> {
    let mut editor = Page::open(port, Duration::from_secs(90))?;
    let welcome = "document.querySelector('.antigravity-ide-welcome-button')";
    let until = Instant::now() + Duration::from_secs(60);
    while editor.eval(&format!("!!{welcome}"))? != json!(true) {
        if Instant::now() > until {
            bail!("the editor never welcomed. Page:\n{}", editor.text()?);
        }
        sleep(Duration::from_millis(500));
    }
    editor.click_at(welcome, "Get Started")?;
    // The panel is a page of agy's own, framed in the editor. Its settings come up in a frame like it.
    let mut panel = Page::open_where(port, Duration::from_secs(90), |t| {
        t["url"].as_str().is_some_and(|u| u.contains("/?extensionView=true"))
    })?;
    if panel.wait_for(&["Get started", "Ask anything"], Duration::from_secs(90))?.contains("Get started") {
        panel.press("Get started", "Ask anything")?;
    }
    sleep(Duration::from_secs(2));
    Ok(panel)
}

/// A person who lets the agent run commands on its own picks Always Proceed. Its default runs them in a sandbox,
/// which needs a kernel the lab's machines don't all have. agy itself comes with the editor's first run.
fn antigravity_setup(home: &Path) -> Result<()> {
    let config = home.join(".gemini").join("config");
    fs::create_dir_all(&config)?;
    let settings = json!({ "userSettings": {
        "enableTerminalSandbox": false,
        "permissionPreset": "AGENT_PERMISSION_PRESET_TURBO",
        "autoExecutionPolicy": "CASCADE_COMMANDS_AUTO_EXECUTION_EAGER",
    } });
    fs::write(config.join("config.json"), serde_json::to_string_pretty(&settings)?)?;
    Ok(())
}

/// The lab drives the system's folder picker on Linux only. Elsewhere the project is saved before the app starts,
/// the way the app saves one a person picked.
fn antigravity_seed(home: &Path, project: &Path) -> Result<()> {
    let dir = home.join(".gemini").join("config").join("projects");
    fs::create_dir_all(&dir)?;
    let path = project.to_string_lossy().replace('\\', "/").replace(' ', "%20");
    let uri = if path.starts_with('/') { format!("file://{path}") } else { format!("file:///{path}") };
    let id = "1ab0c0de-0000-4000-8000-000000000001";
    let saved = json!({
        "id": id,
        "name": project.file_name().context("the project has no name")?.to_string_lossy(),
        "projectResources": { "resources": [{ "gitFolder": { "folderUri": uri, "defaultBranch": "main" } }] },
        "permissionGrants": { "v2Migrated": true },
        "settings": {},
        "isWorkspaceOnly": false,
    });
    fs::write(dir.join(format!("{id}.json")), serde_json::to_string_pretty(&saved)?)?;
    Ok(())
}

fn antigravity_project(page: &mut Page, person: &Person, project: &Path) -> Result<()> {
    const PICKED: &str = "!!document.querySelector('button[aria-label=\"Select project, current: proj\"]')";
    if OS != "linux" {
        let until = Instant::now() + Duration::from_secs(90);
        while page.eval(PICKED)? != json!(true) {
            if Instant::now() > until {
                bail!("Antigravity never opened proj. Page:\n{}", page.text()?);
            }
            if page.text()?.contains("No Project") {
                page.click_at("document.querySelector('button[aria-label=\"Select project, current: No Project\"]')", "No Project")?;
                page.wait_for(&["New Project"], Duration::from_secs(15))?;
                sleep(Duration::from_millis(500));
                page.click("proj")?;
                sleep(Duration::from_secs(1));
            }
            sleep(Duration::from_millis(300));
        }
        page.wait_for(&["lab-model"], Duration::from_secs(30))?;
        return Ok(());
    }
    page.wait_for(&["No Project"], Duration::from_secs(90))?;
    page.click_at("document.querySelector('button[aria-label=\"Select project, current: No Project\"]')", "No Project")?;
    page.wait_for(&["New Project"], Duration::from_secs(15))?;
    sleep(Duration::from_millis(500));
    page.click("New Project")?;
    let until = Instant::now() + Duration::from_secs(20);
    while output(Command::new("xdotool").args(["getactivewindow", "getwindowname"]))?.trim() != "Open workspace" {
        if Instant::now() > until {
            bail!("Antigravity never opened its folder picker");
        }
        sleep(Duration::from_millis(200));
    }
    output(Command::new("xdotool").args(["key", "ctrl+l"]))?;
    sleep(Duration::from_millis(300));
    output(Command::new("xdotool").args(["key", "ctrl+a"]))?;
    person.type_text(&project.to_string_lossy())?;
    sleep(Duration::from_millis(500));
    // Use GTK's Open button. Return in the location field can close the picker with no selection.
    output(Command::new("xdotool").args(["key", "alt+o"]))?;
    let until = Instant::now() + Duration::from_secs(30);
    while page.eval("!!document.querySelector('button[aria-label=\"Select project, current: proj\"]')")? != json!(true) {
        if Instant::now() > until {
            bail!("Antigravity didn't select proj. Page:\n{}", page.text()?);
        }
        sleep(Duration::from_millis(300));
    }
    page.wait_for(&["lab-model"], Duration::from_secs(30))?;
    Ok(())
}

const COMPOSER: &str = "(() => { const shown = q => [...document.querySelectorAll(q)].find(e => e.getBoundingClientRect().width > 0); \
                        return shown('[contenteditable=true]') ?? shown('textarea'); })()";

/// The `remote` scenario: the person types the first turn, leaves the computer, sends the next ones from elsewhere and
/// comes back for the last. Gives when each prompt was sent and answered, and from when to when nobody was there.
fn drive_remote(page: &mut Page, scenario: &Scenario, turns: &mut Turns, exe: &Path, home: &Path) -> Result<(Vec<Sent>, Sent)> {
    let page = std::cell::RefCell::new(page);
    let (mut sent, mut left, mut away): (Vec<Sent>, Option<f64>, Sent) = (Vec::new(), None, (0.0, 0.0));
    let mut phone: Option<(Client, Thread)> = None;
    for (i, turn) in scenario.turns.iter().enumerate() {
        if turn.from == Sender::Here {
            let at = std::cell::Cell::new(0.0);
            let send = |prompt: &str| -> Result<()> {
                let mut page = page.borrow_mut();
                page.click_at(COMPOSER, "the message box")?;
                page.type_text(prompt)?;
                sleep(Duration::from_millis(400));
                at.set(crate::now());
                page.key("Enter")
            };
            // The rule takes a shorter absence, with the app left in front, for thinking (BRIDGE_MAX_SECS).
            if let Some(left) = left {
                sleep(Duration::from_secs_f64((left + 330.0 - crate::now()).max(0.0)));
            }
            away.1 = crate::now();
            turns.take(i, turn, send, || page.borrow_mut().text().unwrap_or_default())?;
            sent.push((at.get(), crate::now()));
            continue;
        }
        if left.is_none() {
            turns.person.busy(false);
            let now = crate::now();
            (left, away.0) = (Some(now), now + 60.0);
            let client = Client::pair(exe, home, remote::Kind::Phone)?;
            let thread = client.thread()?;
            turns.model.send_to(&thread.id);
            phone = Some((client, thread));
            sleep(Duration::from_secs(120));
        }
        let (client, thread) = phone.as_mut().context("no phone")?;
        // Long enough for the words and the reply before them to count whole.
        if turn.from == Sender::Phone && i > 1 {
            sleep(Duration::from_secs(40));
        }
        let mut at = crate::now();
        match turn.from {
            Sender::Phone => client.send(thread, turn.prompt)?,
            Sender::PhoneThread => client.start(thread, turn.prompt)?,
            Sender::Web => Client::pair(exe, home, remote::Kind::Web)?.send(thread, turn.prompt)?,
            Sender::Schedule => {
                let when = page.borrow_mut().eval("new Date(Date.now() + 8000).toISOString()")?;
                client.schedule(thread, turn.prompt, when.as_str().context("the page has no clock")?)?;
            }
            // Already on its way.
            Sender::Agent => at = sent.last().map_or(at, |s| s.1),
            Sender::Here => {}
        }
        let until = Instant::now() + Duration::from_secs(150);
        while !turns.model.said(i) {
            if Instant::now() > until {
                bail!("turn {} ({:?}) never finished. Page:\n{}", i + 1, turn.prompt, page.borrow_mut().text().unwrap_or_default());
            }
            sleep(Duration::from_millis(200));
        }
        sent.push((at, crate::now()));
        sleep(Duration::from_secs(8));
    }
    Ok((sent, away))
}

/// Sessions the second account had before T3 Code knew it, made with the agent's own CLI in a terminal while kairosd runs.
fn before_account(h: &harness::Harness, cli: &Path, p: &crate::Place, env: &[(String, String)], url: &str, own: &Path) -> Result<()> {
    let project = p.run.join("oldproj");
    let scenario = Arc::new(scenario::before_account());
    let model = Model::start(scenario.clone(), project.clone())?;
    let old_url = format!("http://127.0.0.1:{}", model.port);
    fs::create_dir_all(own)?;
    let mut env = env.to_vec();
    let config = own.join("config.toml");
    if h.id == "codex" {
        let trust = format!("\n[projects.'{}']\ntrust_level = \"trusted\"\n", project.display());
        fs::write(&config, fs::read_to_string(p.home.join(".codex").join("config.toml"))?.replace(url, &old_url) + &trust)?;
        env.push(("CODEX_HOME".into(), own.to_string_lossy().into()));
    } else {
        fs::copy(p.home.join(".claude").join("settings.json"), own.join("settings.json"))?;
        env.iter_mut().filter(|(k, _)| k == "ANTHROPIC_BASE_URL").for_each(|(_, v)| *v = old_url.clone());
        env.push(("CLAUDE_CONFIG_DIR".into(), own.to_string_lossy().into()));
    }
    let mut term = Term::spawn(crate::command(cli, &[], &project, &p.home, &env), &p.run.join("pty-old.raw"))?;
    let nobody = Person::new(false)?;
    let stage = crate::Stage { restart: &mut || Ok(()), reopen: &mut || bail!("nothing to open again") };
    let drove = crate::drive(h, &mut term, &model, &scenario, &nobody, stage);
    term.kill();
    drove.map(|_| ()).context("the second account's old sessions")?;
    if h.id == "codex" {
        fs::write(&config, fs::read_to_string(&config)?.replace(&old_url, url))?;
    }
    Ok(())
}

/// The `account` scenario: adds the account at `own` once its turn comes, and starts a thread on it. Gives from when to when
/// the window showed a thread with no prompt yet, which names no project.
fn drive_account(page: &mut Page, scenario: &Scenario, turns: &mut Turns, exe: &Path, home: &Path, driver: &str, own: &Path) -> Result<Sent> {
    let page = std::cell::RefCell::new(page);
    let mut blank = (0.0, 0.0);
    for (i, turn) in scenario.turns.iter().enumerate() {
        if turn.account {
            let id = "work";
            Client::pair(exe, home, remote::Kind::Web)?.add_account(id, driver, own)?;
            let mut page = page.borrow_mut();
            sleep(Duration::from_secs(5));
            blank.0 = crate::now();
            page.click_at("document.querySelector('[aria-label=\"New thread in proj\"]')", "New thread in proj")?;
            sleep(Duration::from_secs(2));
            let find = format!("document.querySelector('[data-model-picker-provider=\"{id}\"]')");
            let until = Instant::now() + Duration::from_secs(60);
            // It shows up once T3 has looked at the account.
            loop {
                page.click_at("document.querySelector('[data-chat-provider-model-picker=\"true\"]')", "the model picker")?;
                sleep(Duration::from_secs(2));
                if page.eval(&format!("!!{find}"))? == json!(true) {
                    break;
                }
                if Instant::now() > until {
                    bail!("the model picker never showed the second account. Page:\n{}", page.text()?);
                }
                page.key("Escape")?;
                sleep(Duration::from_secs(3));
            }
            page.click_at(&find, "the second account")?;
            sleep(Duration::from_secs(2));
            page.click_at("document.querySelector('[data-model-picker-content] [role=option]:not([aria-expanded])')", "a model of the second account")?;
            sleep(Duration::from_secs(1));
            page.key("Escape")?;
            sleep(Duration::from_secs(1));
        }
        let send = |prompt: &str| -> Result<()> {
            let mut page = page.borrow_mut();
            page.click_at(COMPOSER, "the message box")?;
            page.type_text(prompt)?;
            sleep(Duration::from_millis(400));
            if turn.account {
                blank.1 = crate::now();
            }
            page.key("Enter")
        };
        turns.take(i, turn, send, || page.borrow_mut().text().unwrap_or_default())?;
    }
    Ok(blank)
}

/// The prompts of the turns on the second account are in its own logs, and none of the others are.
fn account_used(own: &Path, scenario: &Scenario) -> Vec<String> {
    let (mut todo, mut logs) = (vec![own.to_path_buf()], String::new());
    while let Some(d) = todo.pop() {
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            let path = e.path();
            if path.is_dir() {
                todo.push(path);
            } else if path.extension().is_some_and(|x| x == "jsonl") {
                logs += &fs::read_to_string(&path).unwrap_or_default();
            }
        }
    }
    let from = scenario.turns.iter().position(|t| t.account).unwrap_or(0);
    let mut problems = Vec::new();
    for (i, t) in scenario.turns.iter().enumerate() {
        if logs.contains(t.prompt) != (i >= from) {
            problems.push(format!("turn {}: its prompt is {} the second account's logs", i + 1, if i >= from { "not in" } else { "in" }));
        }
    }
    problems.extend(scenario::before_account().turns.iter().filter(|t| !logs.contains(t.prompt)).map(|t| format!("the second account has no old session with {:?}", t.prompt)));
    problems
}

/// VS Code's message box is an editor whose own text area is a sliver at the cursor.
const VSCODE_COMPOSER: &str = "[...document.querySelectorAll('.interactive-input-editor')].find(e => e.getBoundingClientRect().width > 0)";

fn log_rollout_prompts(path: &Path) {
    let text = fs::read_to_string(path).unwrap_or_default();
    for (idx, line) in text.lines().enumerate() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let ty = v["type"].as_str().unwrap_or("");
        let pt = v["payload"]["type"].as_str().unwrap_or("");
        if ty == "event_msg" && pt == "user_message" {
            let ts = v["timestamp"].as_str().unwrap_or("");
            let id = &v["payload"]["client_id"];
            let len = v["payload"]["message"].as_str().map_or(0, str::len);
            println!("lab: rollout line {idx} user_message ts={ts} client_id={id} len={len}");
        } else if ty == "event_msg" && pt == "item_completed" && v["payload"]["item"]["type"] == "UserMessage" {
            let ts = v["timestamp"].as_str().unwrap_or("");
            let id = &v["payload"]["item"]["client_id"];
            let len = v["payload"]["item"]["content"].as_array().into_iter().flatten().filter_map(|c| c["text"].as_str()).map(str::len).sum::<usize>();
            println!("lab: rollout line {idx} UserMessage ts={ts} client_id={id} len={len}");
        }
    }
}

#[cfg(unix)]
fn stop_matching(needles: &[String]) {
    let me = std::process::id();
    let list = |needles: &[String]| -> Vec<u32> {
        let Ok(out) = Command::new("ps").args(["-A", "-o", "pid=,args="]).output() else { return Vec::new() };
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| {
                let line = line.trim_start();
                let (pid, args) = line.split_once(char::is_whitespace)?;
                let pid: u32 = pid.parse().ok()?;
                (pid != me && needles.iter().any(|n| args.contains(n.as_str()))).then_some(pid)
            })
            .collect()
    };
    let pids = list(needles);
    if !pids.is_empty() {
        let _ = Command::new("kill").args(pids.iter().map(u32::to_string)).status();
        sleep(Duration::from_secs(1));
    }
    let left = list(needles);
    if !left.is_empty() {
        let _ = Command::new("kill").arg("-9").args(left.iter().map(u32::to_string)).status();
    }
}

fn stop_app_tree(exe: &Path, app_id: &str, child_pid: u32, cli: &Path, tools: &Path, bin_dir: &Path, home: &Path) {
    let Some(folder) = exe.parent() else { return };
    let harness = cli.ancestors().find(|a| a.parent() == Some(tools)).unwrap_or(bin_dir);
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill").args(["/T", "/F", "/PID", &child_pid.to_string()]).output();
        if app_id == "codex-app" {
            // Started by its alias, so the app may not be the lab's own child.
            let _ = Command::new("taskkill").args(["/T", "/F", "/IM", "ChatGPT.exe"]).output();
        }
        // What the tree missed, like a helper whose parent quit first. A codex left running holds files in ~/.codex,
        // the real home's on Windows, and the next run there can't clear it.
        stop_under(&[format!("{}\\", folder.display()), format!("{}\\", harness.display()), codex_package()]);
    }
    #[cfg(unix)]
    {
        let _ = app_id;
        let _ = Command::new("kill").arg(child_pid.to_string()).status();
        stop_matching(&[
            folder.to_string_lossy().into_owned(),
            harness.to_string_lossy().into_owned(),
            home.join(".codex").to_string_lossy().into_owned(),
            home.join(".gemini").join("bin").to_string_lossy().into_owned(),
            "Claude-3p/claude-code".to_string(),
        ]);
    }
}

#[allow(clippy::too_many_arguments)]
fn drive_t3_resume(
    page: &mut Page,
    scenario: &Scenario,
    turns: &mut Turns,
    h: &harness::Harness,
    exe: &Path,
    app_id: &str,
    child_pid: u32,
    cli: &Path,
    tools: &Path,
    bin_dir: &Path,
    p: &crate::Place,
    env: &[(String, String)],
) -> Result<(String, PathBuf)> {
    let page = std::cell::RefCell::new(page);
    let send = |prompt: &str| -> Result<()> {
        let mut page = page.borrow_mut();
        page.click_at(COMPOSER, "the message box")?;
        page.type_text(prompt)?;
        sleep(Duration::from_millis(400));
        page.key("Enter")
    };
    turns.take(0, &scenario.turns[0], send, || page.borrow_mut().text().unwrap_or_default())?;
    sleep(Duration::from_secs(6));
    let codex_home = p.home.join(".codex");
    if let Ok(settings) = fs::read_to_string(p.home.join(".t3").join("userdata").join("settings.json")) {
        println!("lab: t3 settings.json bytes={}", settings.len());
    }
    let rollouts = crate::killed::find_rollouts(&p.home);
    let rollout = rollouts.into_iter().max_by_key(|r| fs::metadata(r).and_then(|m| m.modified()).ok()).context("T3 Code left no Codex rollout")?;
    let session_id = crate::killed::rollout_session_id(&rollout).context("T3 Code rollout had no session id")?;
    println!("lab: t3-resume session_id={session_id} codex_home={} rollout={}", codex_home.display(), rollout.display());
    log_rollout_prompts(&rollout);

    turns.person.busy(false);
    stop_app_tree(exe, app_id, child_pid, cli, tools, bin_dir, &p.home);
    sleep(Duration::from_secs(3));
    #[cfg(unix)]
    if let Ok(o) = Command::new("pgrep").args(["-lf"]).arg(p.home.join(".codex")).output() {
        let left = String::from_utf8_lossy(&o.stdout);
        if !left.trim().is_empty() {
            println!("lab: t3-resume codex still running after stop: {}", left.trim());
            let _ = Command::new("pkill").args(["-9", "-f"]).arg(p.home.join(".codex")).status();
            sleep(Duration::from_secs(1));
        }
    }

    let mut resume_env = env.to_vec();
    resume_env.push(("CODEX_HOME".to_string(), codex_home.to_string_lossy().into_owned()));
    let args = vec!["resume".to_string(), session_id.clone()];
    let mut term = Term::spawn(crate::command(cli, &args, &p.project, &p.home, &resume_env), &p.run.join("pty.raw"))?;
    let mut hands = crate::Hands::new(turns.person);
    let drove = (|| -> Result<()> {
        crate::ready(h, &mut term, &mut hands)?;
        sleep(Duration::from_secs(1));
        turns.person.busy(true);
        turns.model.arm(1);
        term.type_text(scenario.turns[1].prompt)?;
        sleep(Duration::from_millis(400));
        turns.person.busy(false);
        turns.person.press();
        term.send(crate::term::ENTER)?;
        let until = Instant::now() + Duration::from_secs(300);
        while !turns.model.said(1) {
            if term.exited() {
                bail!("codex resume quit during turn 2. Screen:\n{}", term.screen());
            }
            if Instant::now() > until {
                bail!("turn 2 in codex resume never finished. Screen:\n{}", term.screen());
            }
            let (screen, still) = hands.look(&mut term, h.during)?;
            if still > Duration::from_secs(20) && !screen.contains("Waiting for startup") {
                println!("lab: turn 2: Codex didn't send it, pressed Enter again");
                turns.person.press();
                term.send(crate::term::ENTER)?;
                hands.since = Instant::now();
            }
            sleep(Duration::from_millis(200));
        }
        turns.person.busy(true);
        sleep(Duration::from_secs(4));
        Ok(())
    })();
    let _ = fs::write(p.run.join("screen.txt"), term.screen());
    term.kill();
    drove?;
    log_rollout_prompts(&rollout);
    Ok((session_id, rollout))
}

fn drive(page: &mut Page, composer: &str, scenario: &Scenario, turns: &mut Turns) -> Result<()> {
    let page = std::cell::RefCell::new(page);
    let (person, image) = (turns.person.clone(), turns.image.to_path_buf());
    for (i, turn) in scenario.turns.iter().enumerate() {
        let send = |prompt: &str| -> Result<()> {
            let mut page = page.borrow_mut();
            page.click_at(composer, "the message box")?;
            if turn.image {
                page.paste_image(&person, &image)?;
            }
            page.type_text(prompt)?;
            sleep(Duration::from_millis(400));
            page.key("Enter")
        };
        turns.take(i, turn, send, || page.borrow_mut().text().unwrap_or_default())?;
    }
    Ok(())
}

/// The app is in front once Kairos says so, and after `start` the project the link opened has its message box in focus.
fn type_in(scenario: &Scenario, kd: &Path, turns: &mut Turns, start: impl FnOnce() -> Result<()>) -> Result<()> {
    let until = Instant::now() + Duration::from_secs(90);
    while !crate::events(kd)?.iter().any(|e| e["kind"] == "focus" && e["class"] == "agent_app") {
        if Instant::now() > until {
            bail!("the app's window never came to the front");
        }
        sleep(Duration::from_millis(500));
    }
    sleep(Duration::from_secs(8));
    start()?;
    let (person, image) = (turns.person.clone(), turns.image.to_path_buf());
    for (i, turn) in scenario.turns.iter().enumerate() {
        let send = |prompt: &str| -> Result<()> {
            if turn.image {
                person.paste_image(&image)?;
                sleep(Duration::from_secs(3));
                screenshot(&image.with_file_name("pasted.png"));
            }
            person.type_text(prompt)?;
            sleep(Duration::from_millis(400));
            person.enter()
        };
        turns.take(i, turn, send, String::new)?;
    }
    Ok(())
}

/// The link opens the project in a new tab, on a slow Mac well after the window shows, and what is typed before that
/// is lost. The app saves the open tab a moment after its message box is up, and Kairos reads the window's project there.
fn opencode_tab(kd: &Path, opened: impl Fn() -> bool, confirm: impl FnOnce() -> Result<()>) -> Result<()> {
    let started = Instant::now();
    let until = started + Duration::from_secs(60);
    let mut confirm = Some(confirm);
    let mut open = None;
    loop {
        let events = crate::events(kd)?;
        let front = events.iter().rev().find(|e| e["kind"] == "focus");
        if front.is_some_and(|e| e["class"] == "agent_app" && e["project"] == "proj") {
            if open.get_or_insert_with(Instant::now).elapsed() >= Duration::from_secs(2) {
                return Ok(());
            }
        } else {
            open = None;
            if started.elapsed() > Duration::from_secs(15) {
                if let Some(accept) = confirm.take() {
                    accept()?;
                }
            }
        }
        if Instant::now() > until {
            // With the project open in the app it's Kairos that missed it, which gets no second go.
            if opened() {
                println!("FAIL opencode-desktop: the app has the project open and Kairos never saw its window there");
            }
            bail!("Kairos never saw OpenCode desktop's window in the project");
        }
        sleep(Duration::from_millis(500));
    }
}

/// Whether the app's own store names the folder.
fn rune_names(home: &Path, project: &Path) -> bool {
    let path = json!(project).to_string();
    let path = path.trim_matches('"').as_bytes();
    ["opencode.sqlite", "opencode.sqlite-wal"].iter().any(|f| fs::read(home.join(RUNE).join(f)).is_ok_and(|b| b.windows(path.len()).any(|w| w == path)))
}

/// Stops every process whose program's path starts with one of `prefixes`, and first the services among them, which
/// Windows would start again (the Codex app's sandbox is one).
pub fn stop_under(prefixes: &[String]) {
    let any = |path: &str| prefixes.iter().map(|p| format!("{path} -like '{p}*'")).collect::<Vec<_>>().join(" -or ");
    let stop = format!(
        "Get-CimInstance Win32_Service | Where-Object {{ $p = \"$($_.PathName)\".Trim('\"'); {} }} | ForEach-Object {{ Stop-Service -Name $_.Name -Force }}; \
         Get-Process | Where-Object {{ $_.Path -and ({}) }} | Stop-Process -Force",
        any("$p"),
        any("$_.Path")
    );
    if let Ok(o) = Command::new("powershell").args(["-NoProfile", "-Command", &stop]).output() {
        String::from_utf8_lossy(&o.stderr).lines().filter(|l| !l.trim().is_empty()).take(3).for_each(|l| eprintln!("lab: stopping programs: {l}"));
    }
}

/// Where Windows keeps the Codex app, and the sandbox service that comes with it.
pub fn codex_package() -> String {
    format!("{}\\WindowsApps\\OpenAI.Codex_", std::env::var("ProgramFiles").unwrap_or_default())
}

/// The app's own logs for a run that failed: every small .log file under `dir`, kept in the run folder (whose upload
/// leaves out the home).
fn keep_logs(dir: &Path, run: &Path) {
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            let path = e.path();
            match e.file_type() {
                Ok(t) if t.is_dir() => todo.push(path),
                Ok(t) if t.is_file() && path.extension().is_some_and(|x| x == "log") && e.metadata().is_ok_and(|m| m.len() < 2_000_000) => {
                    let name = path.strip_prefix(dir).unwrap_or(&path).to_string_lossy().replace(['/', '\\'], "_");
                    let _ = fs::create_dir_all(run.join("logs"));
                    let _ = fs::copy(&path, run.join("logs").join(name));
                }
                _ => {}
            }
        }
    }
}

/// A prompt the app's log says was typed in it only counts as typed there when Kairos saw that app's window in front.
fn typed_in(all: &[Value], harness: &str) -> Vec<String> {
    let focus: Vec<(f64, &Value)> = all.iter().filter(|e| e["kind"] == "focus").map(|e| (e["ts"].as_f64().unwrap_or(0.0), &e["app"])).collect();
    all.iter()
        .filter(|e| e["harness"] == harness && e["kind"] == "prompt" && !e["via"].is_null())
        .filter_map(|e| {
            let ts = e["ts"].as_f64()?;
            let front = focus.iter().rev().find(|(t, _)| *t <= ts).map_or(&Value::Null, |(_, app)| *app);
            (*front != e["via"]).then(|| format!("a prompt typed in {} came with app {front} in front", e["via"]))
        })
        .collect()
}

pub fn run(app: &App, args: &Args) -> Result<bool> {
    if matches!(app.source, Source::Codex) && OS == "linux" {
        println!("SKIP {}: no Linux build", app.id);
        return Ok(true);
    }
    let work = std::path::absolute(&args.work)?;
    let tools = crate::tools_dir(&work)?;
    let (exe, version) = app.install(&args.version, &tools, Some(&work))?;
    let h = harness::find(app.harness)?;
    // People who use the app have the harness too, and the app asks it whether it is signed in.
    let (cli, _) = if matches!(app.source, Source::VsCode | Source::AntigravityApp) { (exe.clone(), String::new()) } else { h.install("latest", &tools)? };
    let p = crate::place(args, app.id, &version, app.state)?;
    let t3 = ["t3code", "t3code-codex", "t3code-opencode"].contains(&app.id);
    let scenario = Arc::new(match args.scenario.as_str() {
        "remote" if t3 => scenario::remote(),
        "account" if t3 && app.id != "t3code-opencode" => scenario::account(),
        "t3-resume" if app.id == "t3code-codex" => scenario::t3_resume(),
        "image" if t3 || ["opencode-desktop", "antigravity-app"].contains(&app.id) => scenario::image(),
        "basic" => scenario::app(),
        other => bail!("{} has no scenario {other:?}", app.id),
    });
    let from_elsewhere = scenario.name == "remote";
    let t3_resume = scenario.name == "t3-resume";
    let model = if from_elsewhere || t3_resume { Model::by_text(scenario.clone(), p.project.clone())? } else { Model::start(scenario.clone(), p.project.clone())? };
    let url = format!("http://127.0.0.1:{}", model.port);
    eprintln!("lab: {} {version}, scenario {}, run folder {}", app.id, scenario.name, p.run.display());

    // Electron finds Application Support from the account. Rune respects the run's HOME.
    #[cfg(target_os = "macos")]
    if app.id == "opencode-desktop" {
        let support = |home: &Path| home.join("Library").join("Application Support");
        let own = PathBuf::from(std::env::var_os("HOME").context("no HOME")?);
        std::fs::create_dir_all(support(p.home.as_path()))?;
        let real = support(&own).join("ai.opencode.desktop");
        std::fs::create_dir_all(&real)?;
        std::os::unix::fs::symlink(&real, support(&p.home).join("ai.opencode.desktop"))?;
    }
    // The same for the Antigravity app, its log included, which kairosd reads under the run's home.
    #[cfg(target_os = "macos")]
    if app.id == "antigravity-app" {
        let own = PathBuf::from(std::env::var_os("HOME").context("no HOME")?);
        for dir in ["Library/Application Support/Antigravity", "Library/Logs/Antigravity"] {
            let real = own.join(dir);
            let _ = fs::remove_dir_all(&real);
            fs::create_dir_all(&real)?;
            let mine = p.home.join(dir);
            fs::create_dir_all(mine.parent().context("no Library folder")?)?;
            std::os::unix::fs::symlink(&real, &mine)?;
        }
    }
    // Claude desktop too, and a second go would open past the welcome.
    #[cfg(target_os = "macos")]
    if app.id == "claude-desktop" && std::env::var_os("CI").is_some() {
        let own = PathBuf::from(std::env::var_os("HOME").context("no HOME")?);
        let _ = fs::remove_dir_all(own.join("Library/Application Support/Claude-3p"));
    }
    if scenario.name == "account" {
        // Made while kairosd looks, its README would count as a file saved.
        crate::repo(&p.run.join("oldproj"))?;
    }
    let person = Person::new(args.window)?;
    let mut daemon = crate::daemon(args, &p)?;
    sleep(Duration::from_secs(2));
    let mut cmd = Command::new(&exe);
    let mut vscode_logs = None;
    let launch = if matches!(app.source, Source::VsCode) {
        let (data, named) = vscode_data(&p.home)?;
        if !named && args.real_home && OS == "windows" {
            crate::clear(&data)?;
        }
        vscode_setup(&data, &url)?;
        hackatime(&exe, &args.kairosd, &p)?;
        if named {
            cmd.arg(format!("--user-data-dir={}", data.display()));
        }
        vscode_logs = Some(data.join("logs"));
        harness::Launch::default()
    } else {
        (h.prepare)(&p.home, &p.project, &url, "latest")?
    };
    let image = p.run.join("red.png");
    if scenario.name == "image" {
        fs::write(&image, include_bytes!("red.png"))?;
        if h.id == "opencode" {
            opencode_sees(&p.home)?;
        }
    }
    let own = p.home.join("accounts").join("work");
    if scenario.name == "account" {
        let _ = fs::remove_dir_all(&own);
        before_account(h, &cli, &p, &launch.env, &url, &own)?;
    }
    let (mut elsewhere, mut blank, mut resumed) = (None, Vec::new(), None);
    let log = || OpenOptions::new().create(true).append(true).open(p.run.join("app.log"));
    match app.drive {
        // The Codex app opens a new thread in the folder after --open-project.
        Drive::Page if matches!(app.source, Source::Codex) => cmd.arg(format!("--remote-debugging-port={PORT}")).arg("--open-project").arg(&p.project),
        Drive::Page => cmd.arg(format!("--remote-debugging-port={PORT}")),
        // The project the way `antigravity-ide .` opens it. Basic keeps Linux from asking which keyring to use.
        Drive::Panel | Drive::Chat => cmd.arg(format!("--remote-debugging-port={PORT}")).args(["--disable-workspace-trust", "--password-store=basic"]).arg(&p.project),
        Drive::Keys(link) => cmd.arg(link(&p.project)),
    };
    if matches!(app.source, Source::Antigravity | Source::AntigravityApp) {
        antigravity_setup(&p.home)?;
    }
    if matches!(app.source, Source::AntigravityApp) && OS != "linux" {
        antigravity_seed(&p.home, &p.project)?;
    }
    if app.id == "antigravity-ide" {
        let bin = p.home.join(".gemini").join("bin");
        fs::create_dir_all(&bin)?;
        fs::copy(&cli, bin.join(cli.file_name().context("agy has no name")?))?;
        if OS == "macos" {
            // VS Code's socket in its settings folder can't take a path longer than 103 characters, and the run's home
            // is deep in the runner's work folder.
            let short = PathBuf::from(format!("/tmp/lab-ide-{}", std::process::id()));
            let _ = fs::remove_dir_all(&short);
            cmd.arg(format!("--user-data-dir={}", short.display()));
        }
    }
    if OS == "linux" {
        // An unpacked .deb has no setuid sandbox helper, and Xvfb has no GPU.
        cmd.args(["--no-sandbox", "--disable-gpu"]);
    }
    if OS == "macos" {
        // The run's own home has no keychain, and the app's main process waits on a keychain dialog nobody answers.
        cmd.arg("--use-mock-keychain");
    }
    let cwd = if matches!(app.source, Source::AntigravityApp) { &p.home } else { &p.project };
    cmd.current_dir(cwd).env("HOME", &p.home).env("USERPROFILE", &p.home).stdin(Stdio::null()).stdout(log()?).stderr(log()?);
    for k in STRAY_ENV {
        cmd.env_remove(k);
    }
    for (k, v) in &launch.env {
        cmd.env(k, v);
    }
    if app.id == "claude-desktop" {
        claude_policy(&url, &p.run)?;
    }
    if app.id == "claude-desktop" && OS == "macos" {
        // It saves a secret in the default keychain at startup. On the run's home there is none, so macOS asks to make a
        // login keychain in a dialog nobody answers and the app waits on it. An unlocked one there, like a person's
        // (security adds the -db itself).
        let kc = p.home.join("Library").join("Keychains").join("login.keychain");
        fs::create_dir_all(kc.parent().context("no keychain folder")?)?;
        let kc = kc.to_string_lossy().into_owned();
        // A new keychain starts unlocked. Unlocking it again failed on the runner's macOS 26 ("passphrase not correct"),
        // so that one may fail.
        let mut said = String::new();
        for args in [
            vec!["create-keychain", "-p", "lab", &kc],
            vec!["set-keychain-settings", &kc],
            vec!["list-keychains", "-d", "user", "-s", &kc],
            vec!["default-keychain", "-d", "user", "-s", &kc],
            vec!["unlock-keychain", "-p", "lab", &kc],
            vec!["default-keychain", "-d", "user"],
        ] {
            let out = Command::new("security").args(&args).env("HOME", &p.home).output()?;
            said += &format!("$ security {}\n{}{}", args.join(" "), String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            if !out.status.success() && args[0] != "unlock-keychain" {
                fs::write(p.run.join("keychain.txt"), &said)?;
                bail!("security {} failed:\n{said}", args[0]);
            }
        }
        fs::write(p.run.join("keychain.txt"), &said)?;
    }
    let bin = cli.parent().context("the harness has no folder")?.to_path_buf();
    let bin_dir = bin.clone();
    // On Windows an app can't run npm's claude.cmd without a shell. T3 looks for the package next to the shim, the way
    // a global npm install lays it out, so the program itself goes on PATH first.
    let native = bin.parent().map(|m| m.join("@anthropic-ai").join("claude-code").join("bin")).filter(|d| cfg!(windows) && d.join("claude.exe").is_file());
    let path = std::env::join_paths(native.into_iter().chain([bin]).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())))?;
    cmd.env("PATH", path);
    let mut child = cmd.spawn().with_context(|| format!("starting {}", exe.display()))?;

    let mut restart = || -> Result<()> {
        daemon.stop();
        daemon = crate::daemon(args, &p)?;
        Ok(())
    };
    let mut turns = Turns { model: &model, person: &person, restart: &mut restart, image: &image };
    let start = |page: &mut Page| match app.source {
        Source::Codex => codex_start(page, &p.run, &p.project.file_name().unwrap_or_default().to_string_lossy(), &person, &p.project),
        Source::AntigravityApp => antigravity_project(page, &person, &p.project),
        _ => t3_start(page, &p.project, app.pick.as_ref()),
    };
    let drove = match app.drive {
        Drive::Page => Page::open_where(PORT, Duration::from_secs(90), |t| {
            t["type"] == "page" && (!matches!(app.source, Source::AntigravityApp) || t["url"].as_str().is_some_and(|u| u.starts_with("http://127.0.0.1:")))
        }).and_then(|mut page| {
            let r = start(&mut page).and_then(|()| match scenario.name {
                "remote" => drive_remote(&mut page, &scenario, &mut turns, &exe, &p.home).map(|r| elsewhere = Some(r)),
                "account" => drive_account(&mut page, &scenario, &mut turns, &exe, &p.home, if h.id == "codex" { "codex" } else { "claudeAgent" }, &own).map(|b| blank.push(b)),
                "t3-resume" => drive_t3_resume(&mut page, &scenario, &mut turns, h, &exe, app.id, child.id(), &cli, &tools, &bin_dir, &p, &launch.env).map(|r| resumed = Some(r)),
                _ => drive(&mut page, COMPOSER, &scenario, &mut turns),
            });
            if r.is_err() {
                let _ = fs::write(p.run.join("page.txt"), page.text().unwrap_or_default());
            }
            r
        }),
        Drive::Panel => antigravity_start(PORT).and_then(|mut page| {
            let r = drive(&mut page, COMPOSER, &scenario, &mut turns);
            if r.is_err() {
                let _ = fs::write(p.run.join("page.txt"), page.text().unwrap_or_default());
            }
            r
        }),
        Drive::Chat => vscode_start(PORT).and_then(|mut page| {
            let r = drive(&mut page, VSCODE_COMPOSER, &scenario, &mut turns);
            if r.is_err() {
                let _ = fs::write(p.run.join("page.txt"), page.text().unwrap_or_default());
            }
            r
        }),
        Drive::Keys(link) => type_in(&scenario, &p.kd, &mut turns, || match app.id {
            "claude-desktop" => claude_start(&person, &exe, &version, &link(&p.project), &p.home, &p.run),
            "opencode-desktop" => opencode_tab(&p.kd, || rune_names(&p.home, &p.project), || {
                // Older releases can open their default tab over the linked project during startup.
                if crate::older(&version, "2.4.3") {
                    return open_link(&exe, &link(&p.project), &p.home, &p.run);
                }
                // From 2.4.3 the link asks "Open as a project?" with Cancel in focus. Rune (2.6.6) opens it with neither
                // button focused, so the first Tab lands on Cancel.
                eprintln!("lab: confirming opencode-desktop link {}", link(&p.project));
                mac_allow(&p.run);
                if OS == "macos" {
                    // Rune takes no link from its arguments there.
                    open_link(&exe, &link(&p.project), &p.home, &p.run)?;
                    sleep(Duration::from_secs(3));
                }
                screenshot(&p.run.join("opencode-before.png"));
                person.tab()?;
                sleep(Duration::from_millis(300));
                // On a Mac one more, two land on Cancel.
                let more = if crate::older(&version, "2.6.6") { 0 } else if OS == "macos" { 2 } else { 1 };
                for _ in 0..more {
                    person.tab()?;
                    sleep(Duration::from_millis(300));
                }
                screenshot(&p.run.join("opencode-tab.png"));
                person.enter()?;
                sleep(Duration::from_secs(2));
                screenshot(&p.run.join("opencode-after.png"));
                Ok(())
            }),
            _ => Ok(()),
        }),
    };
    let done_at = crate::now();
    // Readers look every 3 s and saves are batched for 2 s.
    sleep(Duration::from_secs(8));
    if drove.is_ok() && args.window && !t3_resume {
        // Still reading the last reply until kairosd writes down the minute.
        let until = Instant::now() + Duration::from_secs(65);
        while Instant::now() < until && !crate::events(&p.kd)?.iter().any(|e| e["kind"] == "present" && e["ts"].as_f64().is_some_and(|t| t > done_at)) {
            sleep(Duration::from_millis(250));
        }
    }
    if drove.is_err() {
        screenshot(&p.run.join("screen.png"));
    }
    if drove.is_err() && !cfg!(windows) {
        // What was on screen and what was still running when the lab gave up.
        if let Ok(ps) = Command::new("ps").args(["-A", "-o", "pid,stat,etime,args"]).output() {
            let _ = fs::write(p.run.join("ps.txt"), ps.stdout);
        }
        if OS == "macos" {
            // Where the app's main process waits.
            let _ = Command::new("sample").arg(child.id().to_string()).arg("3").arg("-file").arg(p.run.join("sample.txt")).output();
            let electron = match app.id {
                "claude-desktop" => "Claude",
                "codex-app" => "ChatGPT",
                _ => "",
            };
            mac_ax(&p.run.join("ax-end.txt"), electron);
            if let Ok(o) = Command::new("lsappinfo").arg("list").output() {
                let _ = fs::write(p.run.join("lsappinfo.txt"), o.stdout);
            }
            let own = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
            let files = format!(
                "find '{}' -maxdepth 5 | head -300; echo ---; find '{}/Library/Application Support' -maxdepth 4 -not -path '*/Cache*' | head -300",
                p.home.display(),
                own.display()
            );
            if let Ok(o) = Command::new("sh").args(["-c", &files]).output() {
                let _ = fs::write(p.run.join("files.txt"), o.stdout);
            }
            // The windows on screen, a dialog of the system's among them (the CI step builds the lister).
            if let Some(list) = std::env::var_os("WINDOWS") {
                if let Ok(o) = Command::new(list).output() {
                    let _ = fs::write(p.run.join("windows.txt"), o.stdout);
                }
            }
        }
    }
    person.busy(false);
    // Electron's helpers and the harness it started all run from the app's own folder.
    stop_app_tree(&exe, app.id, child.id(), &cli, &tools, &bin_dir, &p.home);
    if app.id == "claude-desktop" {
        claude_policy_off();
    }
    let _ = child.kill();
    let _ = child.wait();
    if !launch.after.is_empty() {
        // The app's server outlives its window, like the CLI's.
        let _ = Command::new(&cli).args(&launch.after).current_dir(&p.project).env("HOME", &p.home).env("USERPROFILE", &p.home).stdin(Stdio::null()).output();
    }
    daemon.stop();
    let requests: String = model.requests().iter().map(|r| format!("{r}\n")).collect();
    fs::write(p.run.join("requests.jsonl"), requests)?;
    crate::keep(&p, app.stores)?;
    if app.id == "opencode-desktop" {
        crate::keep(&p, &[&format!("{RUNE}/opencode.sqlite"), &format!("{RUNE}/opencode.sqlite-wal")])?;
    }
    if drove.is_err() {
        keep_logs(&p.home, &p.run);
        if let Some(logs) = &vscode_logs {
            keep_logs(logs, &p.run);
        }
        if cfg!(windows) && app.id == "opencode-desktop" {
            if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
                keep_logs(&local.join("rune-opencode.stable").join("Logs"), &p.run);
                keep_logs(&local.join("rune-opencode").join("Logs"), &p.run);
            }
        }
        // A macOS app logs under the account's own Library, not $HOME.
        if let Some(own) = std::env::var_os("HOME").filter(|_| OS == "macos") {
            keep_logs(&PathBuf::from(own).join("Library").join("Logs"), &p.run);
        }
    }
    drove?;

    let all = crate::events(&p.kd)?;
    let mine: Vec<Value> = all.iter().filter(|e| e["harness"] == h.id).cloned().collect();
    let mut problems = model.problems();
    if matches!(app.source, Source::AntigravityApp) && mine.iter().any(|e| e["kind"] == "prompt" && e["via"] != "antigravity_app") {
        problems.push("a prompt didn't name the Antigravity app it was typed in".to_string());
    }
    let seen = scenario::by_people(&scenario);
    let expected = if from_elsewhere { &seen } else { &*scenario };
    problems.extend(crate::check(h, None, &crate::kairosd_version(&args.kairosd)?, expected, &[], &all, &p.project)?);
    problems.extend(crate::hashes(&p.kd, &crate::kairosd_version(&args.kairosd)?, &mine, expected));
    let mut notes = Vec::new();
    if let Some((sent, away)) = &elsewhere {
        let (wrong, said) = remote::check(&p.kd, &mine, &scenario, sent, *away, args.window)?;
        problems.extend(wrong);
        notes = said;
    }
    if scenario.name == "account" {
        problems.extend(account_used(&own, &scenario));
    }
    if let Some(nth) = scenario.turns.iter().position(|t| t.image).filter(|_| args.window) {
        let (wrong, said) = credit::image(&p.kd, h.id, nth)?;
        problems.extend(wrong);
        notes.extend(said);
    }
    if let Some((session_id, _)) = &resumed {
        let prompts: Vec<&Value> = mine.iter().filter(|e| e["kind"] == "prompt").collect();
        for e in &mine {
            if e["session"].as_str() != Some(session_id.as_str()) {
                problems.push(format!("event {} has session {}, expected {session_id}", e["kind"], e["session"]));
            }
        }
        if let Some(p0) = prompts.first() {
            println!("lab: t3-resume turn 1 prompt: via={} sent_from={} session={}", p0["via"], p0["sent_from"], p0["session"]);
        }
        if let Some(p1) = prompts.get(1) {
            println!("lab: t3-resume turn 2 prompt: via={} sent_from={} session={}", p1["via"], p1["sent_from"], p1["session"]);
            if !p1["via"].is_null() || !p1["sent_from"].is_null() {
                problems.push(format!("turn 2 in codex resume has [via, sent_from] = [{}, {}], expected [null, null]", p1["via"], p1["sent_from"]));
            }
        }
        let mut credit_problems = Vec::new();
        let _ = credit::read(&p.kd, &mut credit_problems)?;
        problems.extend(credit_problems);
        for e in all.iter().filter(|e| e["kind"] == "focus") {
            println!("lab: focus ts={} class={} app={} project={}", e["ts"], e["class"], e["app"], e["project"]);
        }
    }
    let mut summary = None;
    if args.window && t3_resume {
        problems.extend(typed_in(&all, h.id));
    } else if args.window {
        let window = if matches!(app.drive, Drive::Chat | Drive::Panel) { "editor" } else { "agent_app" };
        // macOS gives kairosd no window titles, and the Antigravity app's title is all that names its project. Its time
        // still goes to the project through the prompts it sent, which credit::check sees.
        let shown = if OS == "macos" && matches!(app.source, Source::AntigravityApp) { None } else { Some("proj") };
        problems.extend(crate::front(&all, h.id, window, shown, &blank));
        problems.extend(typed_in(&all, h.id));
        let (mut wrong, said) = credit::check(&p.kd, h.id, "proj", &person, &[])?;
        if from_elsewhere {
            // Nobody waits on an agent here, so the last reply still counts as read for a while after the person left.
            // remote::check looks from a minute later on.
            wrong.retain(|w| !w.contains("while nobody had touched anything"));
        }
        problems.extend(wrong);
        summary = Some(said);
    }
    let passed = crate::report(app.id, &version, &scenario, &crate::kairosd_version(&args.kairosd)?, &mine, &problems);
    for said in summary.into_iter().chain(notes) {
        println!("  {said}");
    }
    if problems.is_empty() {
        crate::sample(args, app.id, h.id, &version, &p, &mine)?;
    }
    Ok(passed)
}
